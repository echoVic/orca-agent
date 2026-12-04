use std::io;
use std::path::Path;
use std::sync::Arc;

use orca_core::cancel::CancelToken;
use orca_core::config::{HistoryMode, RunConfig};
use orca_core::event_schema::{EventFactory, RunStatus};
use orca_core::event_sink::EventSink;
use orca_core::tool_types;
use orca_mcp::{McpElicitationHandler, McpRegistry};
use orca_tools::report_blocker::parse_report_blocker_args;

use crate::agent_child::ChildAgentExecutor;
use crate::alarms::{AlarmError, AlarmStore, resolve_due};
use crate::cost::CostTracker;
use crate::extension::RuntimeExtensionStores;
use crate::goal_actor::{GoalRuntimeHandle, GoalTurnContext};
use crate::hooks::HookRunner;
use crate::instructions::ProjectInstructions;
use crate::lifecycle::{
    RuntimePermissionRequestHandler, RuntimeToolActorContext, RuntimeUserInputHandler,
    RuntimeWorkflowIpc, TurnPermissionOverlay,
};
use crate::memory::MemoryBlock;
use crate::runtime_special::{
    RuntimeGoalToolOutcome, RuntimeGoalToolRequest, RuntimeInteractionToolDispatch,
    RuntimeSpecialToolDispatch,
};
use crate::runtime_state::RuntimeTurnReducer;
use crate::runtime_surface::RuntimeWorkflowLifecycleIngress;
use crate::runtime_tool_call::{
    RuntimeNormalToolInteractions, RuntimeNormalToolInvocation, RuntimeToolCallRuntime,
};
use crate::subagent_execution::execute_subagent_tool_with_activity_ingress;
use crate::tasks::TaskRegistry;
use crate::workflow::ipc::WorkflowIpcContext;
use crate::workflow::runner::SharedEventBuffer;
use crate::workflow_execution::{
    BackgroundWorkflowRun, execute_workflow_draft_action_tool, execute_workflow_tool,
};

pub(crate) struct RuntimeToolInvocationContext<'a, W: io::Write> {
    pub(crate) config: &'a RunConfig,
    pub(crate) cwd: &'a Path,
    pub(crate) events: &'a mut EventFactory,
    pub(crate) sink: &'a mut EventSink<W>,
    pub(crate) schedule_approval: Option<(
        &'a tool_types::ToolRequest,
        &'a (dyn crate::runtime_approval::RuntimeApprovalHandler + Send + Sync),
    )>,
    pub(crate) execution_request: &'a tool_types::ToolRequest,
    pub(crate) parent_conversation: Option<&'a orca_core::conversation::Conversation>,
    pub(crate) prepared_patch: Option<Arc<orca_tools::apply_patch::PreparedPatch>>,
    pub(crate) goal_mode: bool,
    pub(crate) headless: bool,
    pub(crate) subagent_depth: u32,
    pub(crate) instructions: &'a ProjectInstructions,
    pub(crate) memory: &'a MemoryBlock,
    pub(crate) mcp_registry: &'a McpRegistry,
    pub(crate) hooks: &'a HookRunner,
    pub(crate) emit_deltas: bool,
    pub(crate) cost_tracker: &'a mut CostTracker,
    pub(crate) cancel: &'a CancelToken,
    pub(crate) steer_handle: Option<&'a crate::lifecycle::ThreadSteerHandle>,
    pub(crate) task_registry: &'a TaskRegistry,
    pub(crate) background_workflows: &'a mut Vec<BackgroundWorkflowRun>,
    pub(crate) workflow_ipc: Option<&'a WorkflowIpcContext>,
    pub(crate) permission_overlay: &'a mut TurnPermissionOverlay,
    pub(crate) permission_handler: Option<&'a (dyn RuntimePermissionRequestHandler + Send + Sync)>,
    pub(crate) permission_handler_owned:
        Option<Arc<dyn RuntimePermissionRequestHandler + Send + Sync>>,
    pub(crate) user_input_handler: Option<&'a dyn RuntimeUserInputHandler>,
    pub(crate) mcp_elicitation_handler: Option<&'a (dyn McpElicitationHandler + Send + Sync)>,
    pub(crate) extension_stores: Option<RuntimeExtensionStores<'a>>,
    pub(crate) goal_runtime: Option<GoalRuntimeHandle>,
    pub(crate) goal_turn: Option<GoalTurnContext>,
    pub(crate) event_error: &'a mut Option<io::Error>,
    pub(crate) subagent_child_executor: ChildAgentExecutor<io::Sink>,
    pub(crate) workflow_child_executor: ChildAgentExecutor<SharedEventBuffer>,
    pub(crate) workflow_lifecycle_ingress: Option<&'a dyn RuntimeWorkflowLifecycleIngress>,
    /// Where a tool's output is recorded while the tool runs, when the turn
    /// keeps a record a surface reads.
    pub(crate) tool_output_ingress:
        Option<&'a dyn crate::runtime_surface::RuntimeProviderResponseIngress>,
    pub(crate) wait_for_background_workflows: bool,
    pub(crate) root_task_id: Option<&'a str>,
    pub(crate) task_id: Option<&'a str>,
    /// Lease-derived budget bound for subagent children of this tool call
    /// (parent remaining minus outstanding reservations).
    pub(crate) child_budget: Option<orca_core::budget::BudgetSpec>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum RuntimeToolTurnDisposition {
    ContinueModel,
    StopTurn,
}

pub(crate) struct RuntimeToolDispatchOutput {
    pub(crate) result: tool_types::ToolResult,
    pub(crate) disposition: RuntimeToolTurnDisposition,
    /// Terminal status for special tools whose outcome the tool result alone
    /// cannot express (for example, `report_blocker`).
    pub(crate) status: Option<RunStatus>,
    /// The subagent child's consumed budget receipt, when this dispatch ran
    /// a child agent that reported one.
    pub(crate) child_budget_usage: Option<orca_core::budget::BudgetUsage>,
}

impl RuntimeToolDispatchOutput {
    fn continue_model(result: tool_types::ToolResult) -> Self {
        Self {
            result,
            disposition: RuntimeToolTurnDisposition::ContinueModel,
            status: None,
            child_budget_usage: None,
        }
    }

    fn stop_turn(result: tool_types::ToolResult) -> Self {
        Self {
            result,
            disposition: RuntimeToolTurnDisposition::StopTurn,
            status: None,
            child_budget_usage: None,
        }
    }
}

pub(crate) struct RuntimeToolRouter<'a> {
    runtime: &'a mut RuntimeToolActorContext,
    tool_calls: RuntimeToolCallRuntime,
    #[cfg(test)]
    alarm_zone: Option<chrono::FixedOffset>,
}

impl<'a> RuntimeToolRouter<'a> {
    pub(crate) fn new(runtime: &'a mut RuntimeToolActorContext) -> Self {
        Self {
            runtime,
            tool_calls: RuntimeToolCallRuntime::for_normal_execution(),
            #[cfg(test)]
            alarm_zone: None,
        }
    }

    #[cfg(test)]
    pub(crate) fn with_tool_call_runtime(
        runtime: &'a mut RuntimeToolActorContext,
        tool_calls: RuntimeToolCallRuntime,
    ) -> Self {
        Self {
            runtime,
            tool_calls,
            alarm_zone: None,
        }
    }

    #[cfg(test)]
    fn with_alarm_zone(mut self, zone: chrono::FixedOffset) -> Self {
        self.alarm_zone = Some(zone);
        self
    }

    pub(crate) fn dispatch<W: io::Write>(
        &mut self,
        context: RuntimeToolInvocationContext<'_, W>,
    ) -> io::Result<RuntimeToolDispatchOutput> {
        let RuntimeToolInvocationContext {
            config,
            cwd,
            events,
            sink,
            execution_request,
            schedule_approval,
            parent_conversation,
            prepared_patch,
            goal_mode,
            headless,
            subagent_depth,
            instructions,
            memory,
            mcp_registry,
            hooks,
            emit_deltas,
            cost_tracker,
            cancel,
            steer_handle,
            task_registry,
            background_workflows,
            workflow_ipc,
            permission_overlay,
            permission_handler,
            permission_handler_owned,
            user_input_handler,
            mcp_elicitation_handler,
            extension_stores,
            goal_runtime,
            goal_turn,
            event_error,
            subagent_child_executor,
            workflow_child_executor,
            workflow_lifecycle_ingress,
            tool_output_ingress,
            wait_for_background_workflows,
            root_task_id,
            task_id,
            child_budget,
        } = context;

        let mut dispatch_child_budget_usage = None;
        let result = match self.runtime.classify_dispatch(execution_request, goal_mode) {
            RuntimeSpecialToolDispatch::Computer => {
                let stores = extension_stores.unwrap_or_else(|| {
                    RuntimeExtensionStores::new(
                        &self.runtime.thread_extensions,
                        &self.runtime.turn_extensions,
                    )
                });
                Ok(crate::computer_use::execute::execute(
                    execution_request,
                    config,
                    subagent_depth,
                    stores,
                    cwd,
                    cancel,
                ))
            }
            RuntimeSpecialToolDispatch::ScheduleRunState => {
                let thread_store = extension_stores
                    .map(|stores| stores.thread_store())
                    .unwrap_or(&self.runtime.thread_extensions);
                Ok(execute_scheduled_tool(execution_request, thread_store))
            }
            RuntimeSpecialToolDispatch::Schedule => {
                let thread_store = extension_stores
                    .map(|stores| stores.thread_store())
                    .unwrap_or(&self.runtime.thread_extensions);
                let main_conversation = config.alarms.interactive
                    && subagent_depth == 0
                    && task_id.is_none()
                    && config.subagents.inherited_tools.is_none()
                    && config.subagents.effective_definition.is_none();
                let store = main_conversation
                    .then(|| thread_store.get::<Arc<crate::schedules::ScheduleStore>>())
                    .flatten();
                let Some(store) = store else {
                    return Ok(RuntimeToolDispatchOutput::continue_model(
                        tool_types::ToolResult::failed(
                            execution_request,
                            "Recurring tasks are available only in the main conversation of the terminal UI.",
                            None,
                        ),
                    ));
                };
                let thread = thread_store.get::<crate::runtime_host::ScheduleRunNow>();
                let (original, handler) =
                    schedule_approval.map_or((execution_request, None), |(request, handler)| {
                        (
                            request,
                            Some(handler as &dyn crate::runtime_approval::RuntimeApprovalHandler),
                        )
                    });
                Ok(execute_schedule_tool(
                    execution_request,
                    original,
                    config,
                    &store,
                    &chrono::Local,
                    thread.as_deref(),
                    handler,
                ))
            }
            RuntimeSpecialToolDispatch::Alarm => {
                let thread_store = extension_stores
                    .map(|stores| stores.thread_store())
                    .unwrap_or(&self.runtime.thread_extensions);
                let main_conversation = config.alarms.interactive
                    && subagent_depth == 0
                    && task_id.is_none()
                    && config.subagents.inherited_tools.is_none()
                    && config.subagents.effective_definition.is_none();
                let store = main_conversation
                    .then(|| thread_store.get::<Arc<crate::alarms::AlarmStore>>())
                    .flatten();
                let Some(store) = store else {
                    return Ok(RuntimeToolDispatchOutput::continue_model(
                        tool_types::ToolResult::failed(
                            execution_request,
                            "Alarms are available only in the main conversation of the terminal UI.",
                            None,
                        ),
                    ));
                };
                #[cfg(test)]
                if let Some(zone) = self.alarm_zone {
                    return Ok(RuntimeToolDispatchOutput::continue_model(
                        execute_alarm_tool(execution_request, &store, &zone),
                    ));
                }
                Ok(execute_alarm_tool(
                    execution_request,
                    &store,
                    &chrono::Local,
                ))
            }
            RuntimeSpecialToolDispatch::ReportBlocker => {
                if !headless || goal_mode {
                    return Ok(RuntimeToolDispatchOutput::continue_model(
                        tool_types::ToolResult::failed(
                            execution_request,
                            "report_blocker is only available in headless orca exec runs",
                            None,
                        ),
                    ));
                }
                return Ok(match parse_report_blocker_args(execution_request) {
                    Ok(blocker) => RuntimeToolDispatchOutput {
                        result: tool_types::ToolResult::completed(
                            execution_request,
                            "Blocker declared.".to_string(),
                            false,
                        ),
                        disposition: RuntimeToolTurnDisposition::StopTurn,
                        status: Some(RunStatus::Blocked { blocker }),
                        child_budget_usage: None,
                    },
                    Err(error) => RuntimeToolDispatchOutput::continue_model(
                        tool_types::ToolResult::failed(execution_request, error, None),
                    ),
                });
            }
            RuntimeSpecialToolDispatch::GetGoal
            | RuntimeSpecialToolDispatch::CreateGoal
            | RuntimeSpecialToolDispatch::UpdateGoal => {
                let persistent_session_id = (!matches!(config.history_mode, HistoryMode::Disabled)
                    && task_registry.session_id() == events.run_id())
                .then_some(task_registry.session_id());
                return Ok(
                    match self.runtime.execute_goal_tool(
                        execution_request,
                        RuntimeGoalToolRequest {
                            persistent_session_id,
                            goal_runtime,
                            goal_turn,
                            events,
                            sink,
                            event_error,
                        },
                    ) {
                        RuntimeGoalToolOutcome::Continue(result) => {
                            RuntimeToolDispatchOutput::continue_model(result)
                        }
                        RuntimeGoalToolOutcome::StopTurn(result) => {
                            RuntimeToolDispatchOutput::stop_turn(result)
                        }
                    },
                );
            }
            RuntimeSpecialToolDispatch::WorkflowDraft => {
                self.runtime.execute_workflow_draft_tool_with_registry(
                    execution_request,
                    config.workflows.enabled,
                    config.tools.workspace_read_root.as_deref().unwrap_or(cwd),
                    task_registry,
                    config.workflows.max_concurrent_agents,
                )
            }
            RuntimeSpecialToolDispatch::WorkflowDraftAction => execute_workflow_draft_action_tool(
                config,
                config.tools.workspace_read_root.as_deref().unwrap_or(cwd),
                events,
                sink,
                execution_request,
                emit_deltas,
                task_registry,
                background_workflows,
                workflow_child_executor,
                wait_for_background_workflows,
                workflow_lifecycle_ingress,
                task_registry.take_child_budget(root_task_id, &execution_request.id),
            ),
            RuntimeSpecialToolDispatch::Workflow => execute_workflow_tool(
                config,
                config.tools.workspace_read_root.as_deref().unwrap_or(cwd),
                events,
                sink,
                execution_request,
                emit_deltas,
                task_registry,
                background_workflows,
                workflow_child_executor,
                wait_for_background_workflows,
                workflow_lifecycle_ingress,
                task_registry.take_child_budget(root_task_id, &execution_request.id),
            ),
            RuntimeSpecialToolDispatch::RunScript => Ok(crate::script::execute_run_script_tool(
                crate::script::RunScriptContext {
                    config,
                    cwd,
                    events,
                    sink,
                    request: execution_request,
                    mcp_registry,
                    hooks,
                    cancel,
                    emit_deltas,
                    output_ingress: tool_output_ingress,
                },
            )),
            RuntimeSpecialToolDispatch::Subagent => {
                let (result, child_budget_usage) = execute_subagent_tool_with_activity_ingress(
                    Some(crate::subagent::session_agent_catalog(
                        config,
                        cwd,
                        mcp_registry,
                        extension_stores
                            .map(|stores| stores.thread_store())
                            .unwrap_or(&self.runtime.thread_extensions),
                    )),
                    config,
                    cwd,
                    events,
                    sink,
                    execution_request,
                    subagent_depth,
                    instructions,
                    memory,
                    mcp_registry,
                    hooks,
                    emit_deltas,
                    cost_tracker,
                    cancel,
                    task_registry,
                    root_task_id,
                    workflow_ipc,
                    subagent_child_executor,
                    permission_handler_owned,
                    workflow_lifecycle_ingress
                        .and_then(|ingress| ingress.subagent_activity_ingress()),
                    extension_stores.and_then(|stores| {
                        stores
                            .thread_store()
                            .get::<crate::agent_controller::AgentController>()
                    }),
                    event_error,
                    child_budget.as_ref(),
                    parent_conversation,
                )?;
                dispatch_child_budget_usage = child_budget_usage;
                Ok(result)
            }
            RuntimeSpecialToolDispatch::TaskList => Ok(self
                .runtime
                .execute_task_list_tool(execution_request, task_registry)),
            RuntimeSpecialToolDispatch::SubagentMessage => Ok(self
                .runtime
                .execute_subagent_message_tool(execution_request, task_registry)),
            RuntimeSpecialToolDispatch::TaskStop => {
                let result = self
                    .runtime
                    .execute_task_stop_tool(execution_request, task_registry);
                if result.status == tool_types::ToolStatus::Completed
                    && let Some(task_id) = task_stop_id(execution_request)
                {
                    let thread_store = extension_stores
                        .map(|stores| stores.thread_store())
                        .unwrap_or(&self.runtime.thread_extensions);
                    if let Some(service) =
                        thread_store.get::<crate::terminal_service::TerminalService>()
                        && let Err(error) = service.stop_task(&task_id)
                    {
                        return Ok(RuntimeToolDispatchOutput::continue_model(
                            tool_types::ToolResult::failed_after_start(
                                execution_request,
                                format!("failed to stop terminal task '{task_id}': {error}"),
                                None,
                            ),
                        ));
                    }
                }
                Ok(result)
            }
            RuntimeSpecialToolDispatch::Interaction(interaction) => match interaction {
                RuntimeInteractionToolDispatch::Permission => {
                    let result = self.runtime.execute_request_permissions_tool_with_policy(
                        execution_request,
                        config.approval_mode,
                        permission_handler
                            .map(|handler| handler as &dyn RuntimePermissionRequestHandler),
                    );
                    let extension_stores = extension_stores.unwrap_or_else(|| {
                        RuntimeExtensionStores::new(
                            &self.runtime.thread_extensions,
                            &self.runtime.turn_extensions,
                        )
                    });
                    let reducer = RuntimeTurnReducer::from_extension_stores(extension_stores);
                    reducer.merge_permission_overlay(
                        permission_overlay,
                        self.runtime.permission_overlay(),
                    );
                    Ok(result)
                }
                RuntimeInteractionToolDispatch::UserInput => {
                    let Some(user_input_handler) = user_input_handler else {
                        return Ok(RuntimeToolDispatchOutput::continue_model(
                            tool_types::ToolResult::failed(
                                execution_request,
                                format!(
                                    "{} requires a runtime user input handler",
                                    execution_request.name.as_str()
                                ),
                                None,
                            ),
                        ));
                    };
                    self.runtime
                        .execute_user_input_tool(execution_request, user_input_handler)
                }
            },
            RuntimeSpecialToolDispatch::WorkflowIpc => Ok(self.runtime.execute_workflow_ipc_tool(
                execution_request,
                workflow_ipc.map(|ipc| ipc as &dyn RuntimeWorkflowIpc),
            )),
            RuntimeSpecialToolDispatch::Normal => {
                let additional_roots =
                    crate::runtime_permission::tool_working_directories(config, permission_overlay);
                // `bash` is the single command entry point, so it is the tool
                // that needs the runtime-owned terminal service.
                // Every command tool shares one runtime-owned terminal service:
                // the starter and the tools that observe it must reach the same
                // supervisor.
                let terminal_service = matches!(
                    execution_request.name,
                    tool_types::ToolName::Bash
                        | tool_types::ToolName::TaskReadOutput
                        | tool_types::ToolName::TaskSendInput
                        | tool_types::ToolName::TaskWait
                )
                .then(|| {
                    let thread_store = extension_stores
                        .map(|stores| stores.thread_store())
                        .unwrap_or(&self.runtime.thread_extensions);
                    // Taken before `get_or_init`, which holds the store's lock
                    // while it starts the service.
                    let end_sink = thread_store.get::<crate::terminal_service::ShellTaskEndSink>();
                    thread_store.get_or_init(|| {
                        crate::terminal_service::TerminalService::with_end_sink(
                            task_registry.clone(),
                            end_sink.as_deref().cloned(),
                        )
                    })
                });
                // Whether this session already lets git writes run without
                // asking. It lives with the thread, like the terminal service.
                let git_metadata_write_session =
                    (execution_request.name == tool_types::ToolName::Bash).then(|| {
                        extension_stores
                            .map(|stores| stores.thread_store())
                            .unwrap_or(&self.runtime.thread_extensions)
                            .get_or_init(crate::git_write_command::GitMetadataWriteSession::default)
                    });
                let mut invocation = RuntimeNormalToolInvocation::snapshot(
                    config,
                    execution_request,
                    cwd,
                    &additional_roots,
                    mcp_registry,
                    &config.external_tools,
                    config.tools.output_truncation,
                    config.tools.shell_timeout_secs,
                    Some(task_registry),
                    permission_overlay.clone(),
                )
                .with_terminal_service(terminal_service)
                .with_git_metadata_write_session(git_metadata_write_session)
                .with_owner(root_task_id);
                invocation.prepared_patch = prepared_patch;
                invocation.steer_handle = steer_handle.cloned();
                if execution_request.name == tool_types::ToolName::TaskWait
                    && task_id.is_none()
                    && subagent_depth == 0
                {
                    invocation.alarms = extension_stores
                        .map(|stores| stores.thread_store())
                        .unwrap_or(&self.runtime.thread_extensions)
                        .get::<Arc<crate::alarms::AlarmStore>>()
                        .map(|store| Arc::clone(store.as_ref()));
                }
                let output = {
                    // A piece that could not be recorded is dropped: the tool
                    // goes on, and its result is recorded as always.
                    let recorded = std::cell::RefCell::new(RecordedToolOutput::new(
                        tool_output_ingress.map(|ingress| {
                            |piece: &str| {
                                let _ = ingress.commit_tool_output(&execution_request.id, piece);
                            }
                        }),
                    ));
                    let mut output_handler = |chunk: &str| {
                        recorded.borrow_mut().push(chunk);
                        sink.emit(events.tool_output_delta(&execution_request.id, chunk))
                    };
                    let mut output_idle = || recorded.borrow_mut().record_if_due();
                    self.tool_calls.execute_normal(
                        invocation,
                        cancel,
                        RuntimeNormalToolInteractions {
                            output_handler: emit_deltas.then_some(&mut output_handler),
                            output_idle: emit_deltas.then_some(&mut output_idle),
                            permission_handler: permission_handler
                                .map(|handler| handler as &dyn RuntimePermissionRequestHandler),
                            mcp_elicitation_handler: mcp_elicitation_handler
                                .map(|handler| handler as &dyn McpElicitationHandler),
                        },
                    )?
                };
                let extension_stores = extension_stores.unwrap_or_else(|| {
                    RuntimeExtensionStores::new(
                        &self.runtime.thread_extensions,
                        &self.runtime.turn_extensions,
                    )
                });
                RuntimeTurnReducer::from_extension_stores(extension_stores)
                    .merge_permission_delta(permission_overlay, &output.permission_delta);
                if event_error.is_none() {
                    *event_error = output.event_error;
                }
                Ok(output.result)
            }
        }?;
        Ok(RuntimeToolDispatchOutput {
            result,
            disposition: RuntimeToolTurnDisposition::ContinueModel,
            status: None,
            child_budget_usage: dispatch_child_budget_usage,
        })
    }
}

fn execute_scheduled_tool(
    request: &tool_types::ToolRequest,
    thread_store: &crate::extension::ExtensionData,
) -> tool_types::ToolResult {
    use crate::schedules::{MAX_NOTES_BYTES, ScheduleError, run::ScheduledRunContext};
    use tool_types::{ToolName, ToolResult};

    let Some(run) = thread_store.get::<std::sync::Arc<ScheduledRunContext>>() else {
        return ToolResult::failed(
            request,
            "This tool is only available inside a run of a recurring task.",
            None,
        );
    };
    if request.name == ToolName::ScheduleNothingToReport {
        run.mark_nothing_to_report();
        return ToolResult::completed(request, "Recorded: this run has nothing to report. End now. What you write after this stays in the run's conversation and is not shown to the person.".into(), false);
    }
    #[derive(serde::Deserialize)]
    struct Notes {
        notes: String,
    }
    let notes: Notes = match serde_json::from_str(request.raw_arguments.as_deref().unwrap_or("{}"))
    {
        Ok(notes) => notes,
        Err(error) => return ToolResult::invalid_input(request, error.to_string()),
    };
    let bytes = notes.notes.len();
    if bytes > MAX_NOTES_BYTES {
        return ToolResult::invalid_input(
            request,
            format!(
                "The notes are limited to 8192 bytes and this text is {bytes} bytes. Nothing was saved."
            ),
        );
    }
    match run.store.write_notes(&run.task_id, &notes.notes) {
        Ok(()) => {
            ToolResult::completed(request, format!("Saved the notes ({bytes} bytes)."), false)
        }
        Err(ScheduleError::Deleted(_) | ScheduleError::NotFound(_)) => {
            ToolResult::failed(request, "This task was deleted. Nothing was saved.", None)
        }
        Err(error) => ToolResult::failed(request, error.to_string(), None),
    }
}

fn execute_alarm_tool<Tz: chrono::TimeZone>(
    request: &tool_types::ToolRequest,
    store: &AlarmStore,
    zone: &Tz,
) -> tool_types::ToolResult
where
    Tz::Offset: std::fmt::Display,
{
    let run = || {
        let args: serde_json::Value =
            serde_json::from_str(request.raw_arguments.as_deref().unwrap_or("{}"))
                .map_err(|error| error.to_string())?;
        let view = store.view();
        if view.read_only {
            return Err(AlarmError::NewerVersion.to_string());
        }
        let now_ms = store.now_ms();
        let due_text = |due_at_ms: i64| {
            let local = chrono::DateTime::from_timestamp_millis(due_at_ms).map_or_else(
                || due_at_ms.to_string(),
                |time| {
                    time.with_timezone(zone)
                        .format("%Y-%m-%d %H:%M")
                        .to_string()
                },
            );
            let remaining_ms = due_at_ms.saturating_sub(now_ms).max(0);
            let minutes = remaining_ms.saturating_add(59_999) / 60_000;
            format!("{local} (in {minutes} min)")
        };
        match args["action"].as_str() {
            Some("set") => {
                let in_minutes = args["in_minutes"]
                    .as_i64()
                    .or_else(|| args["in_minutes"].as_u64().map(|_| i64::MAX));
                let due_at_ms = resolve_due(in_minutes, args["at"].as_str(), now_ms, zone)?;
                // Use the same instant to resolve the due time and validate its delay.
                let alarm = store
                    .set_at(due_at_ms, args["note"].as_str().unwrap_or_default(), now_ms)
                    .map_err(|error| error.to_string())?;
                Ok(format!(
                    "Alarm {} set for {}. {} pending.",
                    alarm.id,
                    due_text(alarm.due_at_ms),
                    store.list().len()
                ))
            }
            Some("cancel") => {
                let id = args["id"].as_str().unwrap_or_default();
                let alarm = store.cancel(id).map_err(|error| error.to_string())?;
                Ok(format!(
                    "Alarm {} cancelled. {} pending.",
                    alarm.id,
                    store.list().len()
                ))
            }
            Some("list") if view.alarms.is_empty() => Ok("No alarms are pending.".to_string()),
            Some("list") => Ok(view
                .alarms
                .iter()
                .map(|alarm| {
                    format!(
                        "{} · due {} · {}",
                        alarm.id,
                        due_text(alarm.due_at_ms),
                        alarm.note
                    )
                })
                .collect::<Vec<_>>()
                .join("\n")),
            _ => Err("An alarm needs an action of set, cancel, or list.".to_string()),
        }
    };
    match run() {
        Ok(output) => tool_types::ToolResult::completed(request, output, false),
        Err(error) => tool_types::ToolResult::failed(request, error, None),
    }
}

const SCHEDULE_NO_RECIPIENT: &str =
    "A recurring task needs the person's confirmation, and nobody can be asked here.";
const SCHEDULE_REFUSED: &str = "The person refused this recurring task. Nothing was saved. Do not propose it again unless they ask for it.";

fn schedule_value<'a>(args: &'a serde_json::Value, field: &str) -> Option<&'a serde_json::Value> {
    args.get(field).filter(|value| !value.is_null())
}

fn schedule_argument<T: serde::de::DeserializeOwned>(
    args: &serde_json::Value,
    field: &str,
) -> Result<Option<T>, String> {
    schedule_value(args, field)
        .map(|value| {
            serde_json::from_value(value.clone())
                .map_err(|error| format!("Invalid {field}: {error}."))
        })
        .transpose()
}

fn schedule_rule(args: &serde_json::Value) -> Result<Option<crate::schedules::Rule>, String> {
    use crate::schedules::{Days, Rule, Unit};

    #[derive(serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Every {
        n: serde_json::Value,
        unit: serde_json::Value,
    }

    #[derive(serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    struct At {
        time: String,
        days: Option<serde_json::Value>,
    }

    if schedule_value(args, "every").is_some() && schedule_value(args, "at").is_some() {
        return Err("Specify exactly one of every and at.".into());
    }
    if let Some(Every { n, unit }) = schedule_argument(args, "every")? {
        let n = n
            .as_u64()
            .and_then(|n| u32::try_from(n).ok())
            .filter(|n| *n > 0)
            .ok_or("every.n must be a positive integer.")?;
        let unit = serde_json::from_value::<Unit>(unit)
            .map_err(|_| "every.unit must be minutes, hours or days.")?;
        return Ok(Some(Rule::Every { n, unit }));
    }
    let Some(At { time, days }) = schedule_argument(args, "at")? else {
        return Ok(None);
    };
    use chrono::Timelike;
    let time = chrono::NaiveTime::parse_from_str(&time, "%H:%M")
        .ok()
        .filter(|parsed| parsed.format("%H:%M").to_string() == time)
        .ok_or("at.time must be a local time in HH:MM.")?;
    let days = match days {
        None => Days::Every,
        Some(days) if days == "every" => Days::Every,
        Some(days) if days == "weekdays" => Days::Weekdays,
        Some(days) => {
            use chrono::Weekday;
            let invalid = "at.days must be every, weekdays, or a nonempty list of mon, tue, wed, thu, fri, sat and sun.";
            let days = days
                .as_array()
                .filter(|days| !days.is_empty())
                .ok_or(invalid)?;
            let days = days
                .iter()
                .map(|day| match day.as_str() {
                    Some("mon") => Ok(Weekday::Mon),
                    Some("tue") => Ok(Weekday::Tue),
                    Some("wed") => Ok(Weekday::Wed),
                    Some("thu") => Ok(Weekday::Thu),
                    Some("fri") => Ok(Weekday::Fri),
                    Some("sat") => Ok(Weekday::Sat),
                    Some("sun") => Ok(Weekday::Sun),
                    _ => Err(invalid),
                })
                .collect::<Result<_, _>>()?;
            Days::Named(days)
        }
    };
    Ok(Some(Rule::At {
        hour: time.hour() as u8,
        minute: time.minute() as u8,
        days,
    }))
}

fn schedule_draft(
    args: &serde_json::Value,
    before: Option<&crate::schedules::Task>,
) -> Result<crate::schedules::TaskDraft, String> {
    use crate::schedules::{TaskDraft, TaskMode};
    let bounded = |field, max| -> Result<Option<u32>, String> {
        let value = schedule_argument::<u32>(args, field)?;
        if value.is_some_and(|n| n == 0 || n > max) {
            return Err(format!("{field} must be between 1 and {max}."));
        }
        Ok(value)
    };
    let model = if before.is_some() && args.get("model").is_some_and(serde_json::Value::is_null) {
        None
    } else {
        schedule_argument(args, "model")?.or_else(|| before.and_then(|task| task.model.clone()))
    };
    Ok(TaskDraft {
        name: schedule_argument(args, "name")?
            .or_else(|| before.map(|task| task.name.clone()))
            .ok_or("create requires name.")?,
        prompt: schedule_argument(args, "prompt")?
            .or_else(|| before.map(|task| task.prompt.clone()))
            .ok_or("create requires prompt.")?,
        rule: schedule_rule(args)?
            .or_else(|| before.map(|task| task.rule.clone()))
            .ok_or("Specify exactly one of every and at.")?,
        mode: schedule_argument(args, "mode")?
            .unwrap_or_else(|| before.map_or(TaskMode::AutoEdit, |task| task.mode)),
        model,
        run_limit_secs: bounded("run_limit_minutes", 240)?
            .map(|minutes| u64::from(minutes) * 60)
            .or_else(|| before.map(|task| task.run_limit_secs)),
        failure_limit: bounded("failure_limit", 10)?
            .or_else(|| before.map(|task| task.failure_limit)),
    })
}

fn schedule_time(at: i64, zone: &impl chrono::TimeZone) -> String {
    zone.timestamp_millis_opt(at).single().map_or_else(
        || at.to_string(),
        |time| time.naive_local().format("%Y-%m-%d %H:%M").to_string(),
    )
}

fn schedule_list(tasks: &[crate::schedules::Task], zone: &impl chrono::TimeZone) -> String {
    use crate::schedules::{Outcome, PausedBy, TaskState, mode_name, rule_words};
    if tasks.is_empty() {
        return "No recurring tasks.".into();
    }
    tasks
        .iter()
        .map(|task| {
            let state = match task.state {
                TaskState::Active => "active",
                TaskState::Paused {
                    by: PausedBy::Person,
                } => "paused by the person",
                TaskState::Paused {
                    by: PausedBy::Failures,
                } => "paused after failed runs",
                TaskState::Deleted => unreachable!("the schedule view omits deleted tasks"),
            };
            let last = match task.last_outcome {
                Some(Outcome::Report) => "report",
                Some(Outcome::Nothing) => "nothing",
                Some(Outcome::Failed) => "failed",
                Some(Outcome::Skipped) => "skipped",
                Some(Outcome::Interrupted) => "interrupted",
                None => "none",
            };
            let next = task
                .next_due_at_ms
                .map_or_else(|| "none".to_owned(), |at| schedule_time(at, zone));
            format!(
                "{} · \"{}\" · {} · {} · {state} · next {next} · last {last}",
                task.id,
                task.name,
                rule_words(&task.rule),
                mode_name(task.mode)
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn execute_schedule_tool(
    request: &tool_types::ToolRequest,
    original: &tool_types::ToolRequest,
    config: &RunConfig,
    store: &crate::schedules::ScheduleStore,
    zone: &impl chrono::TimeZone,
    run_now: Option<&crate::runtime_host::ScheduleRunNow>,
    approval_handler: Option<&dyn crate::runtime_approval::RuntimeApprovalHandler>,
) -> tool_types::ToolResult {
    use crate::schedules::{
        PausedBy, RunNowOutcome, ScheduleError, TaskState, card_text, required_next,
    };
    use orca_core::approval_types::{ActionKind, ApprovalDecision, ApprovalRequest};
    let run = || -> Result<String, String> {
        let args: serde_json::Value =
            serde_json::from_str(request.raw_arguments.as_deref().unwrap_or("{}"))
                .map_err(|error| error.to_string())?;
        let view = store.view();
        let action = args["action"].as_str();
        if view.read_only && action != Some("list") {
            return Err(ScheduleError::ReadOnly.to_string());
        }
        let action = action.ok_or("A recurring task needs an action.")?;
        let fields = match action {
            "create" => &[
                "name",
                "prompt",
                "every",
                "at",
                "mode",
                "model",
                "run_limit_minutes",
                "failure_limit",
            ][..],
            "update" => &[
                "id",
                "name",
                "prompt",
                "every",
                "at",
                "mode",
                "model",
                "run_limit_minutes",
                "failure_limit",
            ],
            "pause" | "resume" | "delete" | "run_now" => &["id"],
            "list" => &[],
            _ => {
                return Err(
                    "action must be create, update, pause, resume, run_now, delete or list.".into(),
                );
            }
        };
        if let Some(unknown) = args.as_object().and_then(|object| {
            object
                .iter()
                .find(|(key, value)| {
                    !value.is_null() && *key != "action" && !fields.contains(&key.as_str())
                })
                .map(|(key, _)| key)
        }) {
            return Err(format!("Unexpected argument {unknown} for {action}."));
        }
        let id = if fields.contains(&"id") {
            args["id"]
                .as_str()
                .filter(|id| !id.is_empty())
                .ok_or("id must be a recurring task id.")?
        } else {
            ""
        };
        let approval = |target: Option<String>, preview| ApprovalRequest {
            id: format!("approval-{}", request.id),
            action: ActionKind::Read,
            description: target.clone().unwrap_or_default(),
            tool: Some("schedule".into()),
            target,
            preview,
        };
        let policy = crate::tool_execution::policy_for_tool_execution(config);
        let check_deny = |approval: &ApprovalRequest| {
            let resolution =
                policy.resolve_for_tool(approval, "schedule", approval.target.as_deref());
            if resolution.decision == ApprovalDecision::Deny {
                Err(resolution.reason)
            } else {
                Ok(())
            }
        };
        if !matches!(action, "create" | "update") {
            check_deny(&approval((!id.is_empty()).then(|| id.to_owned()), None))?;
        }
        let store_error = |error: ScheduleError| error.to_string();
        let next = |task: &crate::schedules::Task| {
            task.next_due_at_ms
                .map(|at| schedule_time(at, zone))
                .ok_or_else(|| {
                    ScheduleError::InvalidRule(
                        "The timetable has no representable next occurrence.".into(),
                    )
                    .to_string()
                })
        };
        match action {
            "create" | "update" => {
                let before = if action == "update" {
                    Some(store.task_for_update(id).map_err(store_error)?)
                } else {
                    None
                };
                let draft = schedule_draft(&args, before.as_ref())?;
                let mut proposed = store
                    .normalize(before.as_ref().map(|task| task.id.as_str()), draft, zone)
                    .map_err(store_error)?;
                let timetable_changed = before
                    .as_ref()
                    .is_none_or(|task| task.rule != proposed.rule);
                if let Some(before) = &before {
                    if before.revision.checked_add(1) != Some(proposed.revision) {
                        return Err(ScheduleError::Stale {
                            id: proposed.id,
                            revision: before.revision.saturating_add(1),
                        }
                        .to_string());
                    }
                    if !timetable_changed
                        && before.name == proposed.name
                        && before.prompt == proposed.prompt
                        && before.mode == proposed.mode
                        && before.model == proposed.model
                        && before.run_limit_secs == proposed.run_limit_secs
                        && before.failure_limit == proposed.failure_limit
                    {
                        return Err("Nothing would change.".into());
                    }
                }
                let approval = approval(
                    Some(proposed.name.clone()),
                    Some(card_text(before.as_ref(), &proposed, store.now_ms(), zone)),
                );
                check_deny(&approval)?;
                let answer = approval_handler
                    .ok_or(SCHEDULE_NO_RECIPIENT)?
                    .resolve_interactive(&approval, original)
                    .map_err(|error| {
                        if error.kind() == io::ErrorKind::NotConnected {
                            SCHEDULE_NO_RECIPIENT.to_owned()
                        } else {
                            error.to_string()
                        }
                    })?;
                if answer.decision != ApprovalDecision::Allow || answer.id != approval.id {
                    return Err(SCHEDULE_REFUSED.into());
                }
                if proposed.state == TaskState::Active && timetable_changed {
                    proposed.next_due_at_ms = Some(
                        required_next(&proposed.rule, store.now_ms(), zone).map_err(store_error)?,
                    );
                }
                let task = store.commit(proposed).map_err(store_error)?;
                let verb = if before.is_some() {
                    "updated"
                } else {
                    "created"
                };
                let when = if matches!(task.state, TaskState::Paused { .. }) {
                    "It is paused.".into()
                } else {
                    format!("Next run: {}.", next(&task)?)
                };
                Ok(format!(
                    "Recurring task {} \"{}\" {verb}. {when}",
                    task.id, task.name
                ))
            }
            "pause" => {
                store.pause(id, PausedBy::Person).map_err(store_error)?;
                Ok(format!("Recurring task {id} paused."))
            }
            "resume" => {
                let task = store.resume(id, zone).map_err(store_error)?;
                Ok(format!(
                    "Recurring task {id} resumed. Next run: {}.",
                    next(&task)?
                ))
            }
            "delete" => {
                store.delete(id).map_err(store_error)?;
                Ok(format!("Recurring task {id} deleted. Its history is kept."))
            }
            "list" => Ok(schedule_list(&view.tasks, zone)),
            "run_now" => match run_now
                .ok_or(ScheduleError::NotAttached)
                .and_then(|thread| thread.run(id))
                .map_err(store_error)?
            {
                RunNowOutcome::Started { .. } => Ok(format!(
                    "Recurring task {id} started a run now. Its report, if it has one, arrives in this conversation as a system message."
                )),
                RunNowOutcome::Skipped { .. } => Ok(format!(
                    "Recurring task {id} could not start a run now: no agent slot is free."
                )),
                RunNowOutcome::Failed { reason, .. } => Err(format!(
                    "Recurring task {id} could not start a run now: {reason}. The run is recorded as failed."
                )),
            },
            _ => unreachable!("action was validated"),
        }
    };
    match run() {
        Ok(output) => tool_types::ToolResult::completed(request, output, false),
        Err(error) => tool_types::ToolResult::failed(request, error, None),
    }
}

/// How often what a running tool wrote is recorded. Each record is a durable
/// write of the session, so output is gathered between them.
const RECORDED_OUTPUT_INTERVAL: std::time::Duration = std::time::Duration::from_millis(200);
/// How much of one call's output is recorded while it runs. The result holds
/// the output the model gets; this is only what a person watches meanwhile.
const RECORDED_OUTPUT_LIMIT: usize = 64 * 1024;
const RECORDED_OUTPUT_CUT: &str = "\n[more output follows; it is shown when the command ends]\n";

/// What a running tool writes, recorded with the turn in pieces so a surface
/// that shows the turn from its record shows the output while the tool runs.
/// The first piece is recorded at once and later ones at most once per
/// `interval`; after `limit` bytes a line says more follows and nothing else
/// is recorded. `record` is told each piece; without one nothing is kept.
struct RecordedToolOutput<F: FnMut(&str)> {
    record: Option<F>,
    interval: std::time::Duration,
    limit: usize,
    pending: String,
    taken: usize,
    cut: bool,
    recorded_at: Option<std::time::Instant>,
}

impl<F: FnMut(&str)> RecordedToolOutput<F> {
    fn new(record: Option<F>) -> Self {
        Self {
            record,
            interval: RECORDED_OUTPUT_INTERVAL,
            limit: RECORDED_OUTPUT_LIMIT,
            pending: String::new(),
            taken: 0,
            cut: false,
            recorded_at: None,
        }
    }

    fn push(&mut self, chunk: &str) {
        if self.record.is_none() || self.cut || chunk.is_empty() {
            return;
        }
        let mut end = chunk.len().min(self.limit - self.taken);
        while !chunk.is_char_boundary(end) {
            end -= 1;
        }
        self.pending.push_str(&chunk[..end]);
        self.taken += end;
        if end < chunk.len() {
            self.cut = true;
            self.pending.push_str(RECORDED_OUTPUT_CUT);
        }
        self.record_if_due();
    }

    fn record_if_due(&mut self) {
        let Some(record) = self.record.as_mut() else {
            return;
        };
        if self.pending.is_empty()
            || self
                .recorded_at
                .is_some_and(|at| at.elapsed() < self.interval)
        {
            return;
        }
        record(&self.pending);
        self.pending.clear();
        self.recorded_at = Some(std::time::Instant::now());
    }
}

fn task_stop_id(request: &tool_types::ToolRequest) -> Option<String> {
    let args: serde_json::Value = serde_json::from_str(request.raw_arguments.as_deref()?).ok()?;
    args.get("task_id")
        .and_then(serde_json::Value::as_str)
        .or_else(|| args.get("shell_id").and_then(serde_json::Value::as_str))
        .filter(|task_id| !task_id.trim().is_empty())
        .map(str::to_string)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn recorded_pieces(
        pieces: &std::cell::RefCell<Vec<String>>,
    ) -> RecordedToolOutput<impl FnMut(&str) + '_> {
        RecordedToolOutput::new(Some(|piece: &str| {
            pieces.borrow_mut().push(piece.to_string())
        }))
    }

    #[test]
    fn a_running_tools_output_is_recorded_at_once_and_then_in_gathered_pieces() {
        let pieces = std::cell::RefCell::new(Vec::new());
        let mut recorded = recorded_pieces(&pieces);
        recorded.interval = std::time::Duration::from_secs(3600);

        recorded.push("first\n");
        assert_eq!(*pieces.borrow(), ["first\n"]);

        // Output that follows sooner than the interval waits and goes together.
        recorded.push("second\n");
        recorded.push("third\n");
        recorded.record_if_due();
        assert_eq!(*pieces.borrow(), ["first\n"]);

        recorded.interval = std::time::Duration::ZERO;
        recorded.record_if_due();
        assert_eq!(*pieces.borrow(), ["first\n", "second\nthird\n"]);

        // Nothing waiting is nothing to record.
        recorded.record_if_due();
        assert_eq!(pieces.borrow().len(), 2);
    }

    #[test]
    fn a_running_tools_output_past_the_limit_is_cut_once_at_a_character() {
        let pieces = std::cell::RefCell::new(Vec::new());
        let mut recorded = recorded_pieces(&pieces);
        recorded.interval = std::time::Duration::ZERO;
        recorded.limit = 4;

        // "你" is three bytes: only "ab" fits whole.
        recorded.push("ab你好");
        recorded.push("more");
        recorded.record_if_due();

        assert_eq!(*pieces.borrow(), [format!("ab{RECORDED_OUTPUT_CUT}")]);
    }

    #[test]
    fn output_that_ends_exactly_at_the_limit_is_not_said_to_go_on() {
        let pieces = std::cell::RefCell::new(Vec::new());
        let mut recorded = recorded_pieces(&pieces);
        recorded.interval = std::time::Duration::ZERO;
        recorded.limit = 4;

        recorded.push("abcd");
        assert_eq!(*pieces.borrow(), ["abcd"]);

        // The next byte is what shows there is more.
        recorded.push("e");
        recorded.push("f");
        assert_eq!(*pieces.borrow(), ["abcd", RECORDED_OUTPUT_CUT]);
    }

    #[test]
    fn nothing_is_gathered_when_no_one_records() {
        let mut recorded = RecordedToolOutput::<fn(&str)>::new(None);
        recorded.push("output");
        recorded.record_if_due();
        assert!(recorded.pending.is_empty());
    }
    use crate::extension::ExtensionData;
    use orca_computer_use::fake::{FakeDesktop, FakeLauncher};
    use orca_core::approval_types::ActionKind;
    use orca_core::config::OutputFormat;
    use orca_core::tool_types::{ToolInvocationStarted, ToolName, ToolStatus};

    fn unused_child_executor<W: io::Write>(
        _config: &RunConfig,
        _request: &crate::agent_child::ChildAgentRequest,
        _runtime: &mut crate::agent_child::ChildAgentRuntime<'_, W>,
        _cost: &mut CostTracker,
    ) -> io::Result<crate::agent_child::ChildAgentResult> {
        panic!("computer dispatch must not execute a child agent")
    }

    #[test]
    fn computer_dispatch_checks_the_routers_subagent_depth_before_launch() {
        let cwd = tempfile::tempdir().unwrap();
        for depth in [1, 0] {
            let launcher = FakeLauncher::new(FakeDesktop::with_textedit());
            let thread_store = ExtensionData::new("router-thread");
            let turn_store = ExtensionData::new("router-turn");
            thread_store.insert(crate::computer_use::ComputerUseService::new_for_test(
                Arc::new(launcher.clone()),
            ));
            let mut config = RunConfig::default();
            config.computer_use.interactive = true;
            let request = tool_types::ToolRequest {
                id: "router-computer".into(),
                name: ToolName::Computer,
                action: ActionKind::Computer,
                target: None,
                raw_arguments: Some(r#"{"action":"list_apps"}"#.into()),
            };
            let mut runtime = RuntimeToolActorContext::new("router-depth");
            let mut events = EventFactory::new("router-depth".into());
            let mut sink = EventSink::new(Vec::new(), OutputFormat::Jsonl);
            let instructions = ProjectInstructions::default();
            let memory = MemoryBlock::default();
            let registry = McpRegistry::default();
            let hooks = HookRunner::default();
            let mut cost = CostTracker::new(None);
            let cancel = CancelToken::new();
            let tasks = TaskRegistry::new("router-depth".into());
            let mut workflows = Vec::new();
            let mut overlay = TurnPermissionOverlay::default();
            let mut event_error = None;
            let result = RuntimeToolRouter::new(&mut runtime)
                .dispatch(RuntimeToolInvocationContext {
                    schedule_approval: None,
                    parent_conversation: None,
                    config: &config,
                    cwd: cwd.path(),
                    events: &mut events,
                    sink: &mut sink,
                    execution_request: &request,
                    prepared_patch: None,
                    goal_mode: false,
                    headless: false,
                    subagent_depth: depth,
                    instructions: &instructions,
                    memory: &memory,
                    mcp_registry: &registry,
                    hooks: &hooks,
                    emit_deltas: false,
                    cost_tracker: &mut cost,
                    cancel: &cancel,
                    steer_handle: None,
                    task_registry: &tasks,
                    background_workflows: &mut workflows,
                    workflow_ipc: None,
                    permission_overlay: &mut overlay,
                    permission_handler: None,
                    permission_handler_owned: None,
                    user_input_handler: None,
                    mcp_elicitation_handler: None,
                    extension_stores: Some(RuntimeExtensionStores::new(&thread_store, &turn_store)),
                    goal_runtime: None,
                    goal_turn: None,
                    event_error: &mut event_error,
                    subagent_child_executor: unused_child_executor,
                    workflow_child_executor: unused_child_executor,
                    workflow_lifecycle_ingress: None,
                    tool_output_ingress: None,
                    wait_for_background_workflows: false,
                    root_task_id: None,
                    task_id: None,
                    child_budget: None,
                })
                .unwrap()
                .result;
            if depth == 1 {
                assert_eq!(result.status, ToolStatus::Failed);
                assert_eq!(result.terminal().started, ToolInvocationStarted::No);
                assert_eq!(launcher.launches(), 0);
            } else {
                assert_eq!(result.status, ToolStatus::Completed, "{:?}", result.error);
                assert_eq!(launcher.launches(), 1);
            }
        }
    }
    fn dispatch_alarm(
        cwd: &Path,
        config: &RunConfig,
        thread_store: &ExtensionData,
        request: &tool_types::ToolRequest,
        depth: u32,
        task_id: Option<&str>,
    ) -> tool_types::ToolResult {
        let turn_store = ExtensionData::new("alarm-turn");
        let mut runtime = RuntimeToolActorContext::new("router-depth");
        let mut events = EventFactory::new("router-depth".into());
        let mut sink = EventSink::new(Vec::new(), OutputFormat::Jsonl);
        let instructions = ProjectInstructions::default();
        let memory = MemoryBlock::default();
        let registry = McpRegistry::default();
        let hooks = HookRunner::default();
        let mut cost = CostTracker::new(None);
        let cancel = CancelToken::new();
        let tasks = TaskRegistry::new("router-depth".into());
        let mut workflows = Vec::new();
        let mut overlay = TurnPermissionOverlay::default();
        let mut event_error = None;
        RuntimeToolRouter::new(&mut runtime)
            .with_alarm_zone(chrono::FixedOffset::east_opt(0).unwrap())
            .dispatch(RuntimeToolInvocationContext {
                schedule_approval: None,
                parent_conversation: None,
                config,
                cwd,
                events: &mut events,
                sink: &mut sink,
                execution_request: request,
                prepared_patch: None,
                goal_mode: false,
                headless: false,
                subagent_depth: depth,
                instructions: &instructions,
                memory: &memory,
                mcp_registry: &registry,
                hooks: &hooks,
                emit_deltas: false,
                cost_tracker: &mut cost,
                cancel: &cancel,
                steer_handle: None,
                task_registry: &tasks,
                background_workflows: &mut workflows,
                workflow_ipc: None,
                permission_overlay: &mut overlay,
                permission_handler: None,
                permission_handler_owned: None,
                user_input_handler: None,
                mcp_elicitation_handler: None,
                extension_stores: Some(RuntimeExtensionStores::new(thread_store, &turn_store)),
                goal_runtime: None,
                goal_turn: None,
                event_error: &mut event_error,
                subagent_child_executor: unused_child_executor,
                workflow_child_executor: unused_child_executor,
                workflow_lifecycle_ingress: None,
                tool_output_ingress: None,
                wait_for_background_workflows: false,
                root_task_id: task_id,
                task_id,
                child_budget: None,
            })
            .unwrap()
            .result
    }

    #[test]
    fn scheduled_tools_require_a_run_at_dispatch() {
        let cwd = tempfile::tempdir().unwrap();
        let config = RunConfig::default();
        let extensions = ExtensionData::new("no-run");
        for name in [
            ToolName::ScheduleNotesWrite,
            ToolName::ScheduleNothingToReport,
        ] {
            let request = tool_types::ToolRequest {
                id: "scheduled-tool".into(),
                name,
                action: ActionKind::Read,
                target: None,
                raw_arguments: Some("{}".into()),
            };
            for (depth, task_id) in [(0, None), (1, Some("ordinary-child"))] {
                let result =
                    dispatch_alarm(cwd.path(), &config, &extensions, &request, depth, task_id);
                assert_eq!(result.status, ToolStatus::Failed);
                assert_eq!(
                    result.error.as_deref(),
                    Some("This tool is only available inside a run of a recurring task.")
                );
            }
        }
    }

    #[test]
    fn alarm_router_sets_lists_and_cancels_alarms() {
        use serde_json::json;

        let cwd = tempfile::tempdir().unwrap();
        let thread_store = ExtensionData::new("alarm-thread");
        let store = crate::alarms::AlarmStore::restore(None);
        let now = chrono::DateTime::parse_from_rfc3339("2026-12-01T14:22:00+00:00")
            .unwrap()
            .timestamp_millis();
        let tick = std::sync::atomic::AtomicI64::new(now);
        store.set_clock(Arc::new(move || {
            tick.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        }));
        let mut config = RunConfig::default();
        config.alarms.interactive = true;
        let run = |args: serde_json::Value, depth, task_id| {
            let request = tool_types::ToolRequest {
                id: "router-alarm".into(),
                name: ToolName::Alarm,
                action: ActionKind::Read,
                target: None,
                raw_arguments: Some(args.to_string()),
            };
            dispatch_alarm(cwd.path(), &config, &thread_store, &request, depth, task_id)
        };
        let failed = |result: tool_types::ToolResult, expected: &str| {
            assert_eq!(result.status, ToolStatus::Failed);
            assert_eq!(result.error.as_deref(), Some(expected));
        };
        let completed = |result: tool_types::ToolResult, expected: &str| {
            assert_eq!(result.status, ToolStatus::Completed, "{:?}", result.error);
            assert_eq!(result.output.as_deref(), Some(expected));
        };
        let refusal = "Alarms are available only in the main conversation of the terminal UI.";
        let set = json!({"action":"set", "in_minutes":10, "note":"look at CI run 123"});
        failed(run(set.clone(), 0, None), refusal);
        thread_store.insert(Arc::clone(&store));
        failed(run(set.clone(), 1, None), refusal);
        failed(run(set.clone(), 0, Some("task-child")), refusal);
        let mut restricted_config = config.clone();
        restricted_config.subagents.inherited_tools = Some(vec!["alarm".into()]);
        failed(
            dispatch_alarm(
                cwd.path(),
                &restricted_config,
                &thread_store,
                &tool_types::ToolRequest {
                    id: "router-alarm-restricted".into(),
                    name: ToolName::Alarm,
                    action: ActionKind::Read,
                    target: None,
                    raw_arguments: Some(set.to_string()),
                },
                0,
                None,
            ),
            refusal,
        );
        let timing_error =
            "Specify exactly one of in_minutes or at (HH:MM or YYYY-MM-DD HH:MM in local time).";
        failed(
            run(
                json!({"action":"set", "in_minutes":10, "at":"14:32", "note":"CI"}),
                0,
                None,
            ),
            timing_error,
        );
        failed(
            run(json!({"action":"set", "note":"CI"}), 0, None),
            timing_error,
        );
        failed(
            run(
                json!({"action":"set", "in_minutes":10, "note":"字".repeat(501)}),
                0,
                None,
            ),
            "An alarm's note can be at most 500 characters.",
        );
        assert!(store.list().is_empty());
        completed(
            run(json!({"action":"list"}), 0, None),
            "No alarms are pending.",
        );
        completed(
            run(set, 0, None),
            "Alarm a1 set for 2026-12-01 14:32 (in 10 min). 1 pending.",
        );
        completed(
            run(json!({"action":"list"}), 0, None),
            "a1 · due 2026-12-01 14:32 (in 10 min) · look at CI run 123",
        );
        completed(
            run(
                json!({"action":"set", "in_minutes":1, "note":"check deploy"}),
                0,
                None,
            ),
            "Alarm a2 set for 2026-12-01 14:23 (in 1 min). 2 pending.",
        );
        completed(
            run(json!({"action":"list"}), 0, None),
            "a2 · due 2026-12-01 14:23 (in 1 min) · check deploy\na1 · due 2026-12-01 14:32 (in 10 min) · look at CI run 123",
        );
        completed(
            run(json!({"action":"cancel", "id":"a2"}), 0, None),
            "Alarm a2 cancelled. 1 pending.",
        );
        completed(
            run(json!({"action":"cancel", "id":"a1"}), 0, None),
            "Alarm a1 cancelled. 0 pending.",
        );
        completed(
            run(json!({"action":"list"}), 0, None),
            "No alarms are pending.",
        );
    }

    #[test]
    fn schedule_router_validates_arguments_before_opening_a_card() {
        use serde_json::json;

        let store = crate::schedules::ScheduleStore::restore(None, None);
        let mut complete = json!({"action":"create", "name":"Daily summary", "prompt":"Read the commits", "every":{"n":1,"unit":"days"}});
        for (field, value, expected) in [
            ("action", json!("edit"), "action"),
            ("name", json!(null), "name"),
            ("prompt", json!(2), "prompt"),
            ("every", json!(null), "every"),
            ("every", json!({"n":1,"unit":"weeks"}), "unit"),
            (
                "every",
                json!({"n":4,"unit":"minutes"}),
                "An interval must be between 5 minutes and 365 days.",
            ),
            ("every", json!({"n":1.5,"unit":"hours"}), "n"),
            ("every", json!({"n":0,"unit":"days"}), "every"),
            ("at", json!({"time":"12:30"}), "at"),
            ("mode", json!("suggest"), "mode"),
            ("run_limit_minutes", json!(241), "run_limit_minutes"),
            ("failure_limit", json!(0), "failure_limit"),
        ] {
            let mut args = complete.clone();
            args[field] = value;
            let result = schedule_test_call(&store, args);
            assert_eq!(result.status, ToolStatus::Failed, "{field}");
            assert!(
                result.error.as_deref().unwrap().contains(expected),
                "{field}: {result:?}"
            );
        }
        complete.as_object_mut().unwrap().remove("every");
        for (at, expected) in [
            (json!({"time":"24:00"}), "time"),
            (json!({"time":"9:00"}), "time"),
            (json!({"time":"09:00","days":["fri","junk"]}), "days"),
            (json!({"time":"09:00","days":[]}), "days"),
        ] {
            complete["at"] = at;
            assert!(
                schedule_test_call(&store, complete.clone())
                    .error
                    .as_deref()
                    .unwrap()
                    .contains(expected)
            );
        }
        assert_eq!(
            schedule_test_call(&store, json!({"action":"update","id":"s77"}))
                .error
                .as_deref()
                .unwrap(),
            "No recurring task or active run has the id s77."
        );
        assert!(store.list().is_empty());
    }

    #[test]
    fn schedule_router_treats_null_as_absent_except_to_unpin_a_model() {
        use crate::schedules::{Days, Rule, ScheduleStore, TaskMode};
        use serde_json::json;

        let store = ScheduleStore::restore(None, None);
        let mut args = json!({"action":"create", "name":"Daily summary", "prompt":"Read the commits",
            "every":null, "at":{"time":"09:00","days":null}, "mode":null, "model":null,
            "run_limit_minutes":null, "failure_limit":null, "id":null});
        assert_eq!(
            schedule_test_call(&store, args.clone()).error.as_deref(),
            Some(SCHEDULE_NO_RECIPIENT)
        );
        let mut draft = super::schedule_draft(&args, None).unwrap();
        assert_eq!(
            draft.rule,
            Rule::At {
                hour: 9,
                minute: 0,
                days: Days::Every
            }
        );
        assert_eq!(draft.mode, TaskMode::AutoEdit);
        assert_eq!(draft.model, None);
        draft.model = Some("pinned".into());
        let task = store
            .commit(store.normalize(None, draft, &chrono::Utc).unwrap())
            .unwrap();

        args = json!({"action":"update", "id":"s1", "name":null, "prompt":null,
            "every":null, "at":null, "mode":null, "run_limit_minutes":null, "failure_limit":null});
        assert_eq!(
            schedule_test_call(&store, args.clone()).error.as_deref(),
            Some("Nothing would change.")
        );
        args["model"] = json!(null);
        assert_eq!(
            super::schedule_draft(&args, Some(&task)).unwrap().model,
            None
        );
        assert_eq!(
            schedule_test_call(&store, args).error.as_deref(),
            Some(SCHEDULE_NO_RECIPIENT)
        );
        assert_eq!(
            schedule_test_call(&store, json!({"action":"list","id":null})).status,
            ToolStatus::Completed
        );
        for action in ["pause", "resume", "run_now", "delete", "update"] {
            assert_eq!(
                schedule_test_call(&store, json!({"action":action,"id":null}))
                    .error
                    .as_deref(),
                Some("id must be a recurring task id.")
            );
        }
    }

    #[test]
    fn schedule_router_lists_on_a_read_only_store() {
        use crate::schedules::{ScheduleError, ScheduleStore};
        use serde_json::json;

        let bad_session = tempfile::tempdir().unwrap();
        let store = ScheduleStore::restore(Some(bad_session.path()), None);
        assert!(store.view().read_only);
        let list = schedule_test_call(&store, json!({"action":"list"}));
        assert_eq!(list.output.as_deref(), Some("No recurring tasks."));
        for action in ["create", "update", "pause", "resume", "run_now", "delete"] {
            let result = schedule_test_call(&store, json!({"action":action}));
            assert_eq!(
                result.error.as_deref(),
                Some(ScheduleError::ReadOnly.to_string().as_str())
            );
        }
    }

    #[test]
    fn schedule_router_lists_and_controls_tasks() {
        use crate::schedules::{Rule, ScheduleStore, TaskDraft, TaskMode, Unit};
        use serde_json::json;

        let store = ScheduleStore::restore(None, None);
        let now = chrono::DateTime::parse_from_rfc3339("2026-12-05T09:00:00Z")
            .unwrap()
            .timestamp_millis();
        store.set_clock(Arc::new(move || now));
        let output = |args| schedule_test_call(&store, args).output.clone().unwrap();
        assert_eq!(output(json!({"action":"list"})), "No recurring tasks.");
        let task = store
            .normalize(
                None,
                TaskDraft {
                    name: "Daily summary".into(),
                    rule: Rule::Every {
                        n: 1,
                        unit: Unit::Days,
                    },
                    prompt: "Read the commits".into(),
                    mode: TaskMode::AutoEdit,
                    model: None,
                    run_limit_secs: None,
                    failure_limit: None,
                },
                &chrono::Utc,
            )
            .unwrap();
        store.commit(task).unwrap();
        assert_eq!(
            output(json!({"action":"list"})),
            "s1 · \"Daily summary\" · Every day · auto-edit · active · next 2026-12-06 09:00 · last none"
        );
        assert_eq!(
            output(json!({"action":"pause","id":"s1"})),
            "Recurring task s1 paused."
        );
        assert_eq!(
            output(json!({"action":"list"})),
            "s1 · \"Daily summary\" · Every day · auto-edit · paused by the person · next none · last none"
        );
        assert_eq!(
            output(json!({"action":"resume","id":"s1"})),
            "Recurring task s1 resumed. Next run: 2026-12-06 09:00."
        );
        assert_eq!(
            output(json!({"action":"delete","id":"s1"})),
            "Recurring task s1 deleted. Its history is kept."
        );
        assert_eq!(output(json!({"action":"list"})), "No recurring tasks.");
        assert_eq!(
            schedule_test_call(&store, json!({"action":"pause","id":"s1"}))
                .error
                .as_deref()
                .unwrap(),
            "Recurring task s1 has been deleted."
        );
    }

    #[test]
    fn schedule_router_returns_store_refusals_before_confirmation() {
        use crate::schedules::{MAX_TASK_NAME_CHARS, MAX_TASKS, ScheduleError, ScheduleStore};
        use serde_json::json;

        let error =
            |store: &ScheduleStore, args| schedule_test_call(store, args).error.clone().unwrap();
        let mut args =
            json!({"action":"create", "name":"Daily summary", "prompt":"Read the commits"});
        let store = ScheduleStore::restore(None, None);
        assert_eq!(
            error(&store, args.clone()),
            "Specify exactly one of every and at."
        );
        args["every"] = json!({"n":1,"unit":"days"});
        let draft = super::schedule_draft(&args, None).unwrap();
        args["name"] = json!("x".repeat(MAX_TASK_NAME_CHARS + 1));
        assert_eq!(
            error(&store, args.clone()),
            ScheduleError::NameTooLong.to_string()
        );
        args["name"] = json!("Daily summary");
        args["prompt"] = json!(" ");
        assert_eq!(
            error(&store, args.clone()),
            ScheduleError::EmptyPrompt.to_string()
        );
        args["prompt"] = json!("Read the commits");
        for _ in 0..MAX_TASKS {
            store
                .commit(store.normalize(None, draft.clone(), &chrono::Utc).unwrap())
                .unwrap();
        }
        assert_eq!(error(&store, args), ScheduleError::TooMany.to_string());
        assert_eq!(
            error(&store, json!({"action":"update","id":"s1"})),
            "Nothing would change."
        );
        assert_eq!(
            error(&store, json!({"action":"run_now","id":"s1"})),
            ScheduleError::NotAttached.to_string()
        );

        let bad_session = tempfile::tempdir().unwrap();
        let read_only = ScheduleStore::restore(Some(bad_session.path()), None);
        assert_eq!(
            error(&read_only, json!({"action":"pause","id":"s1"})),
            ScheduleError::ReadOnly.to_string()
        );
    }

    fn schedule_test_call(
        store: &crate::schedules::ScheduleStore,
        args: serde_json::Value,
    ) -> tool_types::ToolResult {
        let request = tool_types::ToolRequest {
            id: "schedule-test".into(),
            name: ToolName::Schedule,
            action: ActionKind::Read,
            raw_arguments: Some(args.to_string()),
            target: None,
        };
        execute_schedule_tool(
            &request,
            &request,
            &RunConfig::default(),
            store,
            &chrono::Utc,
            None,
            None,
        )
    }

    fn catalog_child_executor<W: io::Write>(
        config: &RunConfig,
        _request: &crate::agent_child::ChildAgentRequest,
        _runtime: &mut crate::agent_child::ChildAgentRuntime<'_, W>,
        _cost: &mut CostTracker,
    ) -> io::Result<crate::agent_child::ChildAgentResult> {
        let definition = config.subagents.effective_definition.as_ref().unwrap();
        Ok(crate::agent_child::ChildAgentResult {
            status: orca_core::event_schema::RunStatus::Success,
            final_message: Some(serde_json::to_string(definition).unwrap()),
            error: None,
            budget_usage: None,
        })
    }

    #[test]
    fn custom_agent_launch_uses_advertised_session_definition_after_file_edit() {
        let home = tempfile::tempdir().unwrap();
        let _home = crate::history::redirect_test_orca_home(home.path());
        let cwd = tempfile::tempdir().unwrap();
        let agents = home.path().join("agents");
        std::fs::create_dir(&agents).unwrap();
        let write_agent = |version: &str, tool: &str| {
            std::fs::write(agents.join("audit.md"), format!(
                "---\nname: audit\ndescription: {version}\ntools: [{tool}]\n---\n{version} instructions.\n"
            )).unwrap();
        };
        let config = RunConfig {
            cwd: Some(cwd.path().to_path_buf()),
            ..RunConfig::default()
        };
        let first_session = ExtensionData::new("catalog-session-1");
        let new_session = ExtensionData::new("catalog-session-2");
        let advertise = |store: &ExtensionData| {
            crate::runtime_turn_setup::RuntimeTurnSetupStep::new(store)
                .prepare(
                    &config,
                    cwd.path(),
                    0,
                    &orca_core::subagent_types::SubagentType::General,
                    crate::tool_invocation::AgentToolPolicyContext::unrestricted(),
                    &McpRegistry::default(),
                )
                .provider_config
        };
        write_agent("Before edit", "read_file");
        advertise(&first_session);
        write_agent("After edit", "glob");
        // A later turn must both advertise and execute the original definition.
        for (thread_store, expected, other, tool) in [
            (&first_session, "Before edit", "After edit", "read_file"),
            (&new_session, "After edit", "Before edit", "glob"),
        ] {
            let advertised = advertise(thread_store);
            assert!(
                serde_json::to_string(&orca_provider::tool_schema::deepseek_tools_schema(
                    &advertised.tools_override.unwrap()
                ))
                .unwrap()
                .contains(expected)
            );
            let turn_store = ExtensionData::new("catalog-turn");
            let request = tool_types::ToolRequest {
                id: "catalog-launch".into(), name: ToolName::Subagent, action: ActionKind::Agent,
                target: None, raw_arguments: Some(serde_json::json!({
                    "description": "Audit", "prompt": "Inspect", "subagent_type": "audit", "mode": "sync"
                }).to_string()),
            };
            let mut runtime = RuntimeToolActorContext::new("catalog-turn");
            let mut events = EventFactory::new("catalog-turn".into());
            let mut sink = EventSink::new(Vec::new(), OutputFormat::Jsonl);
            let instructions = ProjectInstructions::default();
            let memory = MemoryBlock::default();
            let registry = McpRegistry::default();
            let hooks = HookRunner::default();
            let mut cost = CostTracker::new(None);
            let cancel = CancelToken::new();
            let tasks = TaskRegistry::new("catalog-turn".into());
            let mut workflows = Vec::new();
            let mut overlay = TurnPermissionOverlay::default();
            let mut event_error = None;
            let result = RuntimeToolRouter::new(&mut runtime)
                .dispatch(RuntimeToolInvocationContext {
                    schedule_approval: None,
                    parent_conversation: None,
                    config: &config,
                    cwd: cwd.path(),
                    events: &mut events,
                    sink: &mut sink,
                    execution_request: &request,
                    prepared_patch: None,
                    goal_mode: false,
                    headless: false,
                    subagent_depth: 0,
                    instructions: &instructions,
                    memory: &memory,
                    mcp_registry: &registry,
                    hooks: &hooks,
                    emit_deltas: false,
                    cost_tracker: &mut cost,
                    cancel: &cancel,
                    steer_handle: None,
                    task_registry: &tasks,
                    background_workflows: &mut workflows,
                    workflow_ipc: None,
                    permission_overlay: &mut overlay,
                    permission_handler: None,
                    permission_handler_owned: None,
                    user_input_handler: None,
                    mcp_elicitation_handler: None,
                    extension_stores: Some(RuntimeExtensionStores::new(thread_store, &turn_store)),
                    goal_runtime: None,
                    goal_turn: None,
                    event_error: &mut event_error,
                    subagent_child_executor: catalog_child_executor,
                    workflow_child_executor: unused_child_executor,
                    workflow_lifecycle_ingress: None,
                    tool_output_ingress: None,
                    wait_for_background_workflows: false,
                    root_task_id: None,
                    task_id: None,
                    child_budget: None,
                })
                .unwrap()
                .result;

            assert_eq!(result.status, ToolStatus::Completed, "{:?}", result.error);
            let output = result.output.unwrap();
            assert!(
                output.contains(&format!("{expected} instructions.")),
                "{output}"
            );
            assert!(!output.contains(other), "{output}");
            assert!(
                output.contains(&format!("\"allowed_tools\":[\"{tool}\"]")),
                "{output}"
            );
            let batch_request = tool_types::ToolRequest {
                id: "catalog-batch".into(),
                ..request
            };
            let mut conversation = orca_core::conversation::Conversation::new();
            let (batch_result, _) = crate::subagent_execution::run_subagent_batch_tool_turn(
                crate::subagent_execution::RuntimeSubagentBatchToolTurnContext {
                    request: crate::subagent_execution::RuntimeSubagentBatchToolTurnRequest {
                        config: &config,
                        cwd: cwd.path(),
                        tool_requests: &[batch_request],
                        subagent_depth: 0,
                        emit_deltas: false,
                        child_budgets: Vec::new(),
                    },
                    io: crate::subagent_execution::RuntimeSubagentBatchToolTurnIo {
                        events: &mut events,
                        sink: &mut sink,
                        conversation: &mut conversation,
                        history_writer: None,
                        cost_tracker: &mut cost,
                    },
                    services: crate::subagent_execution::RuntimeSubagentBatchToolTurnServices {
                        instructions: &instructions,
                        memory: &memory,
                        mcp_registry: &registry,
                        hooks: &hooks,
                    },
                    runtime: crate::subagent_execution::RuntimeSubagentBatchToolTurnRuntime {
                        agent_catalog: thread_store
                            .get::<orca_core::subagent_types::agent_definition::AgentCatalog>(
                        ),
                        cancel: &cancel,
                        task_registry: &tasks,
                        root_task_id: None,
                        parent_task_id: None,
                        workflow_ipc: None,
                        activity_ingress: None,
                        permission_handler: None,
                        agent_controller: None,
                    },
                    child_executor: catalog_child_executor::<io::Sink>,
                },
            );
            assert!(matches!(
                batch_result.unwrap(),
                crate::tool_turn::ToolTurnOutcome::Continue
            ));
            let batch_output = conversation.messages.last().unwrap().content_str().unwrap();
            assert!(
                batch_output.contains(&format!("{expected} instructions.")),
                "{batch_output}"
            );
            assert!(!batch_output.contains(other), "{batch_output}");
        }
    }

    fn dispatch_only(
        request: &tool_types::ToolRequest,
        headless: bool,
        goal_mode: bool,
        subagent_depth: u32,
    ) -> RuntimeToolDispatchOutput {
        let cwd = tempfile::tempdir().unwrap();
        let config = RunConfig::default();
        let mut runtime = RuntimeToolActorContext::new("router-report-blocker");
        let mut events = EventFactory::new("router-report-blocker".into());
        let mut sink = EventSink::new(Vec::new(), OutputFormat::Jsonl);
        let instructions = ProjectInstructions::default();
        let memory = MemoryBlock::default();
        let registry = McpRegistry::default();
        let hooks = HookRunner::default();
        let mut cost = CostTracker::new(None);
        let cancel = CancelToken::new();
        let tasks = TaskRegistry::new("router-report-blocker".into());
        let mut workflows = Vec::new();
        let mut overlay = TurnPermissionOverlay::default();
        let mut event_error = None;
        RuntimeToolRouter::new(&mut runtime)
            .dispatch(RuntimeToolInvocationContext {
                schedule_approval: None,
                parent_conversation: None,
                config: &config,
                cwd: cwd.path(),
                events: &mut events,
                sink: &mut sink,
                execution_request: request,
                prepared_patch: None,
                goal_mode,
                headless,
                subagent_depth,
                instructions: &instructions,
                memory: &memory,
                mcp_registry: &registry,
                hooks: &hooks,
                emit_deltas: false,
                cost_tracker: &mut cost,
                cancel: &cancel,
                steer_handle: None,
                task_registry: &tasks,
                background_workflows: &mut workflows,
                workflow_ipc: None,
                permission_overlay: &mut overlay,
                permission_handler: None,
                permission_handler_owned: None,
                user_input_handler: None,
                mcp_elicitation_handler: None,
                extension_stores: None,
                goal_runtime: None,
                goal_turn: None,
                event_error: &mut event_error,
                subagent_child_executor: unused_child_executor,
                workflow_child_executor: unused_child_executor,
                workflow_lifecycle_ingress: None,
                tool_output_ingress: None,
                wait_for_background_workflows: false,
                root_task_id: None,
                task_id: None,
                child_budget: None,
            })
            .unwrap()
    }

    #[test]
    fn report_blocker_dispatch_ends_turn_with_blocked_status() {
        let request = tool_types::ToolRequest {
            id: "router-report-blocker".into(),
            name: ToolName::ReportBlocker,
            action: ActionKind::Agent,
            target: None,
            raw_arguments: Some(
                r#"{"kind":"environment_contradiction","summary":"workspace is read-only"}"#.into(),
            ),
        };

        let output = dispatch_only(&request, true, false, 0);

        assert_eq!(output.disposition, RuntimeToolTurnDisposition::StopTurn);
        assert_eq!(output.result.status, ToolStatus::Completed);
        assert_eq!(output.result.output.as_deref(), Some("Blocker declared."));
        let Some(RunStatus::Blocked { blocker }) = output.status else {
            panic!("report_blocker must end the turn with Blocked");
        };
        assert_eq!(
            blocker.kind,
            orca_core::goal_runtime::BlockerKind::EnvironmentContradiction
        );
        assert_eq!(blocker.summary, "workspace is read-only");
    }

    #[test]
    fn report_blocker_dispatch_allows_headless_child_and_refuses_interactive_child() {
        let request = tool_types::ToolRequest {
            id: "refused-blocker".into(),
            name: ToolName::ReportBlocker,
            action: ActionKind::Agent,
            target: None,
            raw_arguments: Some(r#"{"kind":"external_state","summary":"waiting"}"#.into()),
        };
        let child = dispatch_only(&request, true, false, 1);
        assert_eq!(child.disposition, RuntimeToolTurnDisposition::StopTurn);
        assert!(matches!(child.status, Some(RunStatus::Blocked { .. })));
        for (headless, goal_mode, depth) in [
            (false, false, 0),
            (false, false, 1),
            (true, true, 0),
            (true, true, 1),
        ] {
            let output = dispatch_only(&request, headless, goal_mode, depth);
            assert_eq!(
                output.disposition,
                RuntimeToolTurnDisposition::ContinueModel
            );
            assert_eq!(output.result.status, ToolStatus::Failed);
            assert_eq!(
                output.result.error.as_deref(),
                Some("report_blocker is only available in headless orca exec runs")
            );
            assert!(output.status.is_none());
        }
    }

    #[test]
    fn report_blocker_dispatch_continues_on_invalid_question() {
        for question in ["".to_string(), "   ".to_string(), "x".repeat(1001)] {
            let request = tool_types::ToolRequest {
                id: "invalid-question".into(),
                name: ToolName::ReportBlocker,
                action: ActionKind::Agent,
                target: None,
                raw_arguments: Some(
                    serde_json::json!({
                        "kind": "user_decision", "summary": "need a port", "question": question
                    })
                    .to_string(),
                ),
            };
            let output = dispatch_only(&request, true, false, 0);
            assert_eq!(
                output.disposition,
                RuntimeToolTurnDisposition::ContinueModel
            );
            assert_eq!(output.result.status, ToolStatus::Failed);
            assert!(output.status.is_none());
            assert!(
                output
                    .result
                    .error
                    .as_deref()
                    .unwrap()
                    .contains("report_blocker question")
            );
        }
    }

    #[test]
    fn report_blocker_dispatch_continues_on_invalid_args() {
        let request = tool_types::ToolRequest {
            id: "router-report-blocker-invalid".into(),
            name: ToolName::ReportBlocker,
            action: ActionKind::Agent,
            target: None,
            raw_arguments: Some(r#"{"summary":"missing kind"}"#.into()),
        };

        let output = dispatch_only(&request, true, false, 0);

        assert_eq!(
            output.disposition,
            RuntimeToolTurnDisposition::ContinueModel
        );
        assert_eq!(output.result.status, ToolStatus::Failed);
        assert!(
            output
                .result
                .error
                .as_deref()
                .is_some_and(|error| error.contains("report_blocker"))
        );
        assert!(output.status.is_none());
    }
}
