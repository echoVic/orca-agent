use std::io;
use std::path::Path;
use std::sync::Arc;

use orca_core::cancel::CancelToken;
use orca_core::config::RunConfig;
use orca_core::conversation::Conversation;
use orca_core::event_schema::{EventDraft, EventFactory, RunStatus};
use orca_core::event_sink::EventSink;
use orca_core::hook_types::HookEvent;
use orca_core::tool_types;
use orca_mcp::McpRegistry;

use crate::agent_child::ChildAgentExecutor;
use crate::agent_controller::AgentController;
use crate::cost::CostTracker;
use crate::hooks::{HookContext, HookRunError, HookRunner};
use crate::instructions::ProjectInstructions;
use crate::lifecycle::{
    RuntimePermissionRequestHandler, RuntimeSessionLifecycle, RuntimeTaskKind,
    RuntimeTaskLifecycle, RuntimeTaskStatus,
};
use crate::memory::MemoryBlock;
use crate::runtime_subagent_call::{
    RuntimeSubagentCallOutput, RuntimeSubagentInvocation, child_qualifies_for_thread,
};
use crate::runtime_tool_call::RuntimeToolCallRuntime;
use crate::session::record_tool_result_for_agent;
use crate::subagent::{self, SubagentIsolation, SubagentMode};
use crate::subagent_async_worker::{AsyncSubagentLaunchContext, launch_async_subagent};
use crate::tasks::TaskRegistry;
use crate::thread_store::SessionWriter;
use crate::tool_invocation::{
    apply_pre_tool_outcome_with_external, prepare_tool_invocation_with_external,
    validate_shell_readiness, validate_tool_invocation_with_external,
};
use crate::tool_turn::ToolTurnOutcome;
use crate::workflow::ipc::WorkflowIpcContext;

pub(crate) enum SubagentBatchRecordOutcome {
    Continue,
    Return {
        status: RunStatus,
        error: Option<String>,
    },
}

pub(crate) struct RuntimeSubagentBatchToolTurnContext<'a, W: io::Write> {
    pub(crate) request: RuntimeSubagentBatchToolTurnRequest<'a>,
    pub(crate) io: RuntimeSubagentBatchToolTurnIo<'a, W>,
    pub(crate) services: RuntimeSubagentBatchToolTurnServices<'a>,
    pub(crate) runtime: RuntimeSubagentBatchToolTurnRuntime<'a>,
    pub(crate) child_executor: ChildAgentExecutor<io::Sink>,
}

pub(crate) struct RuntimeSubagentBatchToolTurnRequest<'a> {
    pub(crate) config: &'a RunConfig,
    pub(crate) cwd: &'a Path,
    pub(crate) tool_requests: &'a [tool_types::ToolRequest],
    pub(crate) subagent_depth: u32,
    pub(crate) emit_deltas: bool,
    /// Per-child lease-derived budget bounds (parent remaining minus
    /// outstanding reservations), one per batch child in tool_requests order.
    pub(crate) child_budgets: Vec<Option<orca_core::budget::BudgetSpec>>,
}

pub(crate) struct RuntimeSubagentBatchToolTurnIo<'a, W: io::Write> {
    pub(crate) events: &'a mut EventFactory,
    pub(crate) sink: &'a mut EventSink<W>,
    pub(crate) conversation: &'a mut Conversation,
    pub(crate) history_writer: Option<&'a mut SessionWriter>,
    pub(crate) cost_tracker: &'a mut CostTracker,
}

pub(crate) struct RuntimeSubagentBatchToolTurnServices<'a> {
    pub(crate) instructions: &'a ProjectInstructions,
    pub(crate) memory: &'a MemoryBlock,
    pub(crate) mcp_registry: &'a McpRegistry,
    pub(crate) hooks: &'a HookRunner,
}

pub(crate) struct RuntimeSubagentBatchToolTurnRuntime<'a> {
    pub(crate) agent_catalog:
        Option<Arc<orca_core::subagent_types::agent_definition::AgentCatalog>>,
    pub(crate) cancel: &'a CancelToken,
    pub(crate) task_registry: &'a TaskRegistry,
    pub(crate) root_task_id: Option<&'a str>,
    /// The task that is dispatching these children. It is their parent in the
    /// task tree, which is what makes a nested parent's wait visible as
    /// `waiting_children` instead of looking like a busy grandchild of root.
    pub(crate) parent_task_id: Option<&'a str>,
    pub(crate) workflow_ipc: Option<&'a WorkflowIpcContext>,
    pub(crate) activity_ingress:
        Option<Arc<dyn crate::runtime_surface::RuntimeSubagentActivityIngress>>,
    pub(crate) permission_handler: Option<Arc<dyn RuntimePermissionRequestHandler + Send + Sync>>,
    pub(crate) agent_controller: Option<Arc<AgentController>>,
}

struct SubagentBatchExecution {
    results: Vec<(RunStatus, tool_types::ToolResult)>,
    event_error: Option<io::Error>,
    /// Each child's consumed budget receipt, in child order.
    child_budget_usage: Vec<Option<orca_core::budget::BudgetUsage>>,
}

fn emit_batch_event<W: io::Write>(
    sink: &mut EventSink<W>,
    event: EventDraft,
    event_error: &mut Option<io::Error>,
) -> bool {
    match sink.emit(event) {
        Ok(()) => true,
        Err(error) => {
            if event_error.is_none() {
                *event_error = Some(error);
            }
            false
        }
    }
}

pub(crate) fn should_run_subagent_batch(
    config: &RunConfig,
    tool_request: &tool_types::ToolRequest,
    subagent_depth: u32,
) -> bool {
    tool_request.name == tool_types::ToolName::Subagent
        && subagent_depth < config.subagents.max_depth
        && batch_window_width(config) > 1
        && config.budget.max_cost_usd_micros.is_none()
        && is_batchable_subagent_request(tool_request)
}

/// Synchronous internal callers share the scope ceiling; there is no second
/// fixed-width pool. Model submissions are nonblocking and use the dispatcher.
fn batch_window_width(config: &RunConfig) -> usize {
    config.subagents.max_running().max(1)
}

pub(crate) fn collect_subagent_batch(
    config: &RunConfig,
    tool_requests: &[tool_types::ToolRequest],
    start: usize,
) -> usize {
    let max_end = (start + batch_window_width(config)).min(tool_requests.len());
    let mut end = start;
    while end < max_end && is_batchable_subagent_request(&tool_requests[end]) {
        end += 1;
    }
    end
}

pub(crate) fn record_subagent_batch_results(
    conversation: &mut Conversation,
    mut history_writer: Option<&mut SessionWriter>,
    results: Vec<(RunStatus, tool_types::ToolResult)>,
    emit_deltas: bool,
) -> io::Result<SubagentBatchRecordOutcome> {
    let mut terminal = None;
    let mut record_error = None;
    for (status, result) in results {
        if let Err(error) = record_tool_result_for_agent(
            conversation,
            history_writer.as_deref_mut(),
            &result,
            emit_deltas,
        ) && record_error.is_none()
        {
            record_error = Some(error);
        }

        if terminal.is_none()
            && (matches!(status, RunStatus::ApprovalRequired | RunStatus::Cancelled)
                || result.status == tool_types::ToolStatus::Indeterminate
                || result
                    .error
                    .as_deref()
                    .is_some_and(crate::step_context::is_terminal_continuation_violation))
        {
            terminal = Some((status, result.error.clone()));
        }
    }

    if let Some(error) = record_error {
        return Err(error);
    }

    Ok(match terminal {
        Some((status, error)) => SubagentBatchRecordOutcome::Return { status, error },
        None => SubagentBatchRecordOutcome::Continue,
    })
}

pub(crate) fn run_subagent_batch_tool_turn<W: io::Write>(
    context: RuntimeSubagentBatchToolTurnContext<'_, W>,
) -> (
    io::Result<ToolTurnOutcome>,
    Vec<Option<orca_core::budget::BudgetUsage>>,
) {
    let RuntimeSubagentBatchToolTurnContext {
        request,
        io,
        services,
        runtime,
        child_executor,
    } = context;
    let RuntimeSubagentBatchToolTurnRequest {
        config,
        cwd,
        tool_requests,
        subagent_depth,
        emit_deltas,
        child_budgets,
    } = request;
    let RuntimeSubagentBatchToolTurnIo {
        events,
        sink,
        conversation,
        history_writer,
        cost_tracker,
    } = io;
    let RuntimeSubagentBatchToolTurnServices {
        instructions,
        memory,
        mcp_registry,
        hooks,
    } = services;
    let RuntimeSubagentBatchToolTurnRuntime {
        agent_catalog,
        cancel,
        task_registry,
        root_task_id,
        parent_task_id,
        workflow_ipc,
        activity_ingress,
        permission_handler,
        agent_controller,
    } = runtime;
    let execution = execute_subagent_batch(
        agent_catalog,
        config,
        cwd,
        events,
        sink,
        tool_requests,
        subagent_depth,
        emit_deltas,
        instructions,
        memory,
        mcp_registry,
        hooks,
        cost_tracker,
        cancel,
        task_registry,
        root_task_id,
        parent_task_id,
        workflow_ipc,
        child_executor,
        permission_handler,
        activity_ingress,
        agent_controller,
        &child_budgets,
        Some(conversation),
    );

    let receipts = execution.child_budget_usage;
    let record_outcome = match record_subagent_batch_results(
        conversation,
        history_writer,
        execution.results,
        emit_deltas,
    ) {
        Ok(record_outcome) => record_outcome,
        // Child receipts survive persistence failures: the parent still
        // charges exactly what each child consumed.
        Err(error) => return (Err(error), receipts),
    };
    if let Some(error) = execution.event_error {
        return (Err(error), receipts);
    }

    match record_outcome {
        SubagentBatchRecordOutcome::Continue => (Ok(ToolTurnOutcome::Continue), receipts),
        SubagentBatchRecordOutcome::Return { status, error } => (
            Ok(ToolTurnOutcome::Return {
                status,
                error,
                terminal: None,
            }),
            receipts,
        ),
    }
}

fn is_batchable_subagent_request(tool_request: &tool_types::ToolRequest) -> bool {
    if tool_request.name != tool_types::ToolName::Subagent {
        return false;
    }
    let request = subagent::create_subagent_request(tool_request);
    request.mode == SubagentMode::Sync && request.isolation == SubagentIsolation::None
}

#[allow(clippy::too_many_arguments)]
fn execute_subagent_batch(
    agent_catalog: Option<Arc<orca_core::subagent_types::agent_definition::AgentCatalog>>,
    config: &RunConfig,
    cwd: &Path,
    events: &mut EventFactory,
    sink: &mut EventSink<impl io::Write>,
    tool_requests: &[tool_types::ToolRequest],
    subagent_depth: u32,
    emit_deltas: bool,
    instructions: &ProjectInstructions,
    memory: &MemoryBlock,
    mcp_registry: &McpRegistry,
    hooks: &HookRunner,
    cost_tracker: &mut CostTracker,
    cancel: &CancelToken,
    task_registry: &TaskRegistry,
    root_task_id: Option<&str>,
    parent_task_id: Option<&str>,
    workflow_ipc: Option<&WorkflowIpcContext>,
    child_executor: ChildAgentExecutor<io::Sink>,
    permission_handler: Option<Arc<dyn RuntimePermissionRequestHandler + Send + Sync>>,
    activity_ingress: Option<Arc<dyn crate::runtime_surface::RuntimeSubagentActivityIngress>>,
    agent_controller: Option<Arc<AgentController>>,
    child_budgets: &[Option<orca_core::budget::BudgetSpec>],
    parent_conversation: Option<&Conversation>,
) -> SubagentBatchExecution {
    #[cfg(test)]
    let activity_ingress =
        activity_ingress.or_else(|| Some(crate::runtime_subagent_call::test_activity_ingress()));
    // Each child's own lease bounds it (parent remaining minus outstanding
    // reservations); without a lease the child falls back to the parent
    // config's budget. The child_config is resolved per child below.
    let mut results: Vec<Option<(RunStatus, tool_types::ToolResult)>> =
        vec![None; tool_requests.len()];
    let mut child_budget_usage: Vec<Option<orca_core::budget::BudgetUsage>> =
        vec![None; tool_requests.len()];
    let mut fork_notes = vec![None; tool_requests.len()];
    let mut runtime_outputs: Vec<Option<RuntimeSubagentCallOutput>> =
        (0..tool_requests.len()).map(|_| None).collect();
    let mut event_error = None;
    let tool_calls = RuntimeToolCallRuntime::for_normal_execution();
    let mut runtime = tool_calls.start_subagent_batch(
        cancel,
        task_registry,
        config.subagents.limits,
        parent_task_id,
        root_task_id,
    );
    let batch_id = uuid::Uuid::now_v7().to_string();

    let event_registry = orca_tools::registry::tool_registry_for_session(
        Some(mcp_registry),
        &config.external_tools,
        config.tools.apply_patch,
        config.alarms,
    );
    for (idx, tool_request) in tool_requests.iter().enumerate() {
        if event_error.is_some() {
            let result = tool_types::ToolResult::failed_before_start(
                tool_request,
                "subagent dispatch stopped after event delivery failed",
                None,
            );
            if emit_deltas {
                emit_batch_event(
                    sink,
                    crate::lifecycle::RuntimeTaskActor::tool_call_requested_event_with_registry_for(
                        events,
                        tool_request,
                        &event_registry,
                    ),
                    &mut event_error,
                );
                emit_batch_event(sink, events.tool_call_completed(&result), &mut event_error);
            }
            results[idx] = Some((RunStatus::Failed, result));
            continue;
        }
        if emit_deltas {
            let requested =
                crate::lifecycle::RuntimeTaskActor::tool_call_requested_event_with_registry_for(
                    events,
                    tool_request,
                    &event_registry,
                );
            if !emit_batch_event(sink, requested, &mut event_error) {
                let result = tool_types::ToolResult::failed_before_start(
                    tool_request,
                    "subagent dispatch stopped because the requested event could not be delivered",
                    None,
                );
                emit_batch_event(sink, events.tool_call_completed(&result), &mut event_error);
                results[idx] = Some((RunStatus::Failed, result));
                continue;
            }
        }

        let invocation = prepare_tool_invocation_with_external(
            tool_request,
            subagent_depth,
            config.subagents.max_depth,
            mcp_registry,
            &[],
        );
        if let Err(error) = validate_shell_readiness(&invocation, config) {
            let result = error.into_result();
            if emit_deltas {
                emit_batch_event(sink, events.tool_call_completed(&result), &mut event_error);
            }
            results[idx] = Some((RunStatus::Failed, result));
            continue;
        }
        if let Err(error) = validate_tool_invocation_with_external(&invocation, mcp_registry, &[]) {
            let result = error.into_result();
            if emit_deltas {
                emit_batch_event(sink, events.tool_call_completed(&result), &mut event_error);
            }
            results[idx] = Some((RunStatus::Failed, result));
            continue;
        }

        let pre_tool_outcome = match hooks.run_with_cancel_result(
            HookEvent::PreToolUse,
            HookContext {
                cwd: &cwd.display().to_string(),
                session_status: None,
                tool_request: Some(tool_request),
                tool_result: None,
                before_messages: None,
                after_messages: None,
                usage: None,
            },
            cancel,
        ) {
            Ok(outcome) => outcome,
            Err(error) => {
                let (status, result) = match error {
                    HookRunError::Cancelled(_) => (
                        RunStatus::Cancelled,
                        tool_types::ToolResult::cancelled_before_start(
                            tool_request,
                            "the pre-tool hook was cancelled",
                        ),
                    ),
                    HookRunError::Failed(error) => (
                        RunStatus::Failed,
                        tool_types::ToolResult::failed_before_start(
                            tool_request,
                            format!("pre_tool_use hook blocked tool: {error}"),
                            None,
                        ),
                    ),
                };
                if emit_deltas {
                    emit_batch_event(sink, events.tool_call_completed(&result), &mut event_error);
                }
                results[idx] = Some((status, result));
                continue;
            }
        };
        let invocation = match apply_pre_tool_outcome_with_external(
            invocation,
            &pre_tool_outcome,
            mcp_registry,
            &[],
        ) {
            Ok(invocation) => invocation,
            Err(error) => {
                let result = error.into_result();
                if emit_deltas {
                    emit_batch_event(sink, events.tool_call_completed(&result), &mut event_error);
                }
                results[idx] = Some((RunStatus::Failed, result));
                continue;
            }
        };
        if let Err(error) = validate_shell_readiness(&invocation, config) {
            let result = error.into_result();
            if emit_deltas {
                emit_batch_event(sink, events.tool_call_completed(&result), &mut event_error);
            }
            results[idx] = Some((RunStatus::Failed, result));
            continue;
        }

        let effective = invocation.effective;
        let mut request = subagent::with_delegation_snapshot(
            subagent::create_subagent_request(&effective),
            orca_core::config::DelegationSnapshot::from_config(config),
        );
        match subagent::prepare_fork_request(
            &mut request,
            config,
            parent_conversation,
            task_registry,
        ) {
            Ok(note) => fork_notes[idx] = note,
            Err(error) => {
                let result = tool_types::ToolResult::failed_before_start(&effective, error, None);
                if emit_deltas {
                    emit_batch_event(sink, events.tool_call_completed(&result), &mut event_error);
                }
                results[idx] = Some((RunStatus::Failed, result));
                continue;
            }
        }
        let description = request.description.clone();
        let tool_id = effective.id.clone();
        let child_config = match child_budgets.get(idx) {
            Some(Some(spec)) => apply_child_budget_spec(config, spec),
            _ => config.clone(),
        };
        let mut invocation = RuntimeSubagentInvocation::snapshot(
            effective,
            request,
            &child_config,
            cwd,
            instructions,
            memory,
            mcp_registry,
            hooks,
            workflow_ipc,
            subagent_depth + 1,
            child_executor,
            activity_ingress.clone(),
            permission_handler.clone(),
            task_registry,
            root_task_id,
            agent_controller.clone(),
            batch_id.clone(),
            u32::try_from(tool_requests.len()).unwrap_or(u32::MAX),
        );
        invocation.agent_catalog = agent_catalog.clone();
        let admission = runtime.admit(idx, invocation, |task| {
            if !emit_deltas || agent_controller.is_some() {
                return Ok(());
            }
            sink.emit(task.attach_to_event(events.subagent_started(&tool_id, &description)))
        });
        if event_error.is_none() {
            event_error = admission.event_error;
        }
        if let Some((idx, output)) = admission.immediate {
            runtime_outputs[idx] = Some(output);
        }
    }

    // A queued child is announced when it actually starts, which may be after
    // the dispatch loop has finished looking at it.
    let mut publish_late =
        |_index: usize, task: &RuntimeTaskLifecycle, tool_id: &str, description: &str| {
            if !emit_deltas || agent_controller.is_some() {
                return Ok(());
            }
            sink.emit(task.attach_to_event(events.subagent_started(tool_id, description)))
        };
    let (finished, finish_error) = runtime.finish(&mut publish_late);
    if event_error.is_none() {
        event_error = finish_error;
    }
    for (idx, output) in finished {
        runtime_outputs[idx] = Some(output);
    }
    for (idx, output) in runtime_outputs.into_iter().enumerate() {
        let Some(mut output) = output else {
            continue;
        };
        add_fork_note(&mut output.result, fork_notes[idx]);
        cost_tracker.merge(&output.cost_tracker);
        if emit_deltas && agent_controller.is_none() {
            emit_runtime_subagent_terminal(events, sink, &output, &mut event_error);
        }
        if emit_deltas {
            emit_batch_event(
                sink,
                events.tool_call_completed(&output.result),
                &mut event_error,
            );
            if let Err(error) = hooks.run(
                HookEvent::PostToolUse,
                HookContext {
                    cwd: &cwd.display().to_string(),
                    session_status: None,
                    tool_request: Some(&output.tool_request),
                    tool_result: Some(&output.result),
                    before_messages: None,
                    after_messages: None,
                    usage: None,
                },
            ) {
                emit_batch_event(
                    sink,
                    events.error(&format!("post_tool_use hook failed: {error}")),
                    &mut event_error,
                );
            }
        }
        let child_receipt = output.child_budget_usage;
        results[idx] = Some((output.status, output.result));
        child_budget_usage[idx] = child_receipt;
    }

    SubagentBatchExecution {
        results: results
            .into_iter()
            .map(|result| result.expect("each subagent batch item has a result"))
            .collect(),
        event_error,
        child_budget_usage,
    }
}

#[allow(clippy::too_many_arguments)]
#[allow(dead_code)]
pub(crate) fn execute_subagent_tool<W: io::Write>(
    config: &RunConfig,
    cwd: &Path,
    events: &mut EventFactory,
    sink: &mut EventSink<W>,
    tool_request: &tool_types::ToolRequest,
    subagent_depth: u32,
    instructions: &ProjectInstructions,
    memory: &MemoryBlock,
    mcp_registry: &McpRegistry,
    hooks: &HookRunner,
    emit_deltas: bool,
    cost_tracker: &mut CostTracker,
    cancel: &CancelToken,
    task_registry: &TaskRegistry,
    root_task_id: Option<&str>,
    workflow_ipc: Option<&WorkflowIpcContext>,
    child_executor: ChildAgentExecutor<io::Sink>,
    event_error: &mut Option<io::Error>,
    child_budget: Option<&orca_core::budget::BudgetSpec>,
) -> io::Result<(
    tool_types::ToolResult,
    Option<orca_core::budget::BudgetUsage>,
)> {
    #[cfg(test)]
    let test_ingress = Some(crate::runtime_subagent_call::test_activity_ingress());
    #[cfg(not(test))]
    let test_ingress = None;
    execute_subagent_tool_with_activity_ingress(
        None,
        config,
        cwd,
        events,
        sink,
        tool_request,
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
        child_executor,
        None,
        test_ingress,
        None,
        event_error,
        child_budget,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn execute_subagent_tool_with_activity_ingress<W: io::Write>(
    agent_catalog: Option<Arc<orca_core::subagent_types::agent_definition::AgentCatalog>>,
    config: &RunConfig,
    cwd: &Path,
    events: &mut EventFactory,
    sink: &mut EventSink<W>,
    tool_request: &tool_types::ToolRequest,
    subagent_depth: u32,
    instructions: &ProjectInstructions,
    memory: &MemoryBlock,
    mcp_registry: &McpRegistry,
    hooks: &HookRunner,
    emit_deltas: bool,
    cost_tracker: &mut CostTracker,
    cancel: &CancelToken,
    task_registry: &TaskRegistry,
    root_task_id: Option<&str>,
    workflow_ipc: Option<&WorkflowIpcContext>,
    child_executor: ChildAgentExecutor<io::Sink>,
    permission_handler: Option<Arc<dyn RuntimePermissionRequestHandler + Send + Sync>>,
    activity_ingress: Option<Arc<dyn crate::runtime_surface::RuntimeSubagentActivityIngress>>,
    agent_controller: Option<Arc<AgentController>>,
    event_error: &mut Option<io::Error>,
    child_budget: Option<&orca_core::budget::BudgetSpec>,
    parent_conversation: Option<&Conversation>,
) -> io::Result<(
    tool_types::ToolResult,
    Option<orca_core::budget::BudgetUsage>,
)> {
    let mut request = subagent::with_delegation_snapshot(
        subagent::create_subagent_request(tool_request),
        orca_core::config::DelegationSnapshot::from_config(config),
    );
    if cancel.is_cancelled() {
        return Ok((
            tool_types::ToolResult::cancelled_before_start(tool_request, "parent cancelled"),
            None,
        ));
    }
    let fork_note = match subagent::prepare_fork_request(
        &mut request,
        config,
        parent_conversation,
        task_registry,
    ) {
        Ok(note) => note,
        Err(error) => {
            return Ok((
                tool_types::ToolResult::failed_before_start(tool_request, error, None),
                None,
            ));
        }
    };
    request.budget_reservation = task_registry.take_child_budget(root_task_id, &tool_request.id);
    if let Some(binding) = &request.budget_reservation
        && binding.settled_without_submission()?
    {
        return Ok((
            tool_types::ToolResult::failed_before_start(
                tool_request,
                "this submission was already settled before starting; submit a new tool call to retry",
                None,
            ),
            None,
        ));
    }
    if let Some(binding) = &request.budget_reservation
        && let Some(id) = binding.bound_task()?
    {
        let record = task_registry.get(&id).ok_or_else(|| {
            io::Error::other("accepted child task is unavailable; refusing duplicate execution")
        })?;
        if record.parent_task_id.as_deref() != root_task_id {
            return Err(io::Error::other(
                "child budget belongs to a different parent",
            ));
        }
        let mut payload = crate::task_view::TaskView::of_task(task_registry, &record).to_json();
        payload["accepted"] = serde_json::json!(true);
        payload["replayed"] = serde_json::json!(true);
        let result = if record.status.is_active() {
            tool_types::ToolResult::running(tool_request, payload.to_string(), false)
        } else {
            tool_types::ToolResult::completed(tool_request, payload.to_string(), false)
        };
        return Ok((result, None));
    }
    if let Some(selector) = request.resume_from.as_deref() {
        let parent_fence = activity_ingress
            .as_ref()
            .and_then(|ingress| ingress.parent_fence());
        let source = crate::agent_continuation::ChildAgentCoordinator::new(task_registry.clone())
            .and_then(|coordinator| {
                coordinator.validate_resume_admission(
                    selector,
                    root_task_id.map(str::to_owned),
                    parent_fence.as_ref(),
                )
            });
        match source {
            Ok(source) => {
                if let Err(error) = crate::runtime_subagent_call::validate_resume_overrides(
                    tool_request,
                    &request.subagent_type,
                    request.model.as_deref(),
                    request.isolation,
                    &source,
                ) {
                    return Ok((
                        tool_types::ToolResult::failed_before_start(tool_request, error, None),
                        None,
                    ));
                }
            }
            Err(error) => {
                return Ok((
                    tool_types::ToolResult::failed_before_start(
                        tool_request,
                        crate::runtime_subagent_call::continuation_error(
                            "failed to validate child continuation before admission",
                            &error,
                        ),
                        None,
                    ),
                    None,
                ));
            }
        }
    }
    if let Err(error) =
        subagent::freeze_agent_request(agent_catalog, config, cwd, mcp_registry, &mut request)
    {
        return Ok((
            tool_types::ToolResult::failed_before_start(tool_request, error, None),
            None,
        ));
    }
    let description = request.description.clone();

    if subagent_depth >= config.subagents.max_depth {
        let error = format!("subagent max depth {} reached", config.subagents.max_depth);
        emit_rejected_subagent_lifecycle(
            events,
            sink,
            tool_request,
            &description,
            &error,
            emit_deltas,
            event_error,
        );
        return Ok((
            tool_types::ToolResult::failed(tool_request, error, None),
            None,
        ));
    }

    let child_config = config_for_remaining_subagent_budget(config, cost_tracker, child_budget);
    if request.mode == SubagentMode::Async
        && !child_config.budget.to_spec().is_unlimited()
        && request.budget_reservation.is_none()
    {
        return Ok((
            tool_types::ToolResult::failed_before_start(
                tool_request,
                "a finite child budget requires a durable parent reservation",
                None,
            ),
            None,
        ));
    }
    if let Some(wall_ms) = child_config.budget.max_wall_time_ms {
        request.deadline_ms = Some(
            request
                .deadline_ms
                .map_or(wall_ms, |current| current.min(wall_ms)),
        );
    }

    let has_parent_fence = activity_ingress
        .as_ref()
        .and_then(|ingress| ingress.parent_fence())
        .is_some();
    let placement = crate::subagent_placement::ChildPlacement {
        mode_async: request.mode == SubagentMode::Async,
        registry_shared: !task_registry.is_process_local(),
        parent_fence: has_parent_fence,
        activity_ingress: activity_ingress.is_some(),
        host_keeps_children: agent_controller
            .as_ref()
            .is_some_and(|controller| controller.keeps_subagents_in_process()),
        qualifies_for_thread: child_qualifies_for_thread(
            &request,
            agent_controller.is_some(),
            child_config.budget.to_spec().is_unlimited(),
        ),
    };
    if crate::subagent_placement::detaches(placement) {
        let mut launch = launch_async_subagent(AsyncSubagentLaunchContext {
            config: &child_config,
            cwd,
            tool_request,
            request,
            subagent_depth,
            task_registry,
            root_task_id,
            parent_fence: activity_ingress
                .as_ref()
                .and_then(|ingress| ingress.parent_fence()),
            activity_ingress: activity_ingress.clone(),
            enforce_admission: true,
        });
        add_fork_note(&mut launch.result, fork_note);
        if emit_deltas && let Some(task) = launch.task.as_ref() {
            emit_batch_event(sink, events.task_status_updated(task), event_error);
        }
        return Ok((launch.result, None));
    }
    let invocation = RuntimeSubagentInvocation::snapshot(
        tool_request.clone(),
        request,
        &child_config,
        cwd,
        instructions,
        memory,
        mcp_registry,
        hooks,
        workflow_ipc,
        subagent_depth + 1,
        child_executor,
        activity_ingress,
        permission_handler,
        task_registry,
        root_task_id,
        if child_config.budget.to_spec().is_unlimited() {
            agent_controller.clone()
        } else {
            None
        },
        tool_request.id.clone(),
        1,
    );
    let tool_calls = RuntimeToolCallRuntime::for_normal_execution();
    let mut execution = tool_calls.execute_subagent(invocation, cancel, |task| {
        if !emit_deltas || agent_controller.is_some() {
            return Ok(());
        }
        sink.emit(task.attach_to_event(events.subagent_started(&tool_request.id, &description)))
    });
    add_fork_note(&mut execution.output.result, fork_note);
    cost_tracker.merge(&execution.output.cost_tracker);
    if event_error.is_none() {
        *event_error = execution.event_error;
    }
    if emit_deltas && agent_controller.is_none() {
        emit_runtime_subagent_terminal(events, sink, &execution.output, event_error);
    }
    Ok((execution.output.result, execution.output.child_budget_usage))
}

fn add_fork_note(result: &mut tool_types::ToolResult, note: Option<&str>) {
    let (Some(note), Some(output)) = (note, &mut result.output) else {
        return;
    };
    let note = format!("Fork context unavailable: {note}. Started fresh.");
    if let Ok(serde_json::Value::Object(mut payload)) = serde_json::from_str(output) {
        payload.insert("context_note".into(), note.into());
        *output = serde_json::Value::Object(payload).to_string();
    } else {
        output.push_str("\n\n");
        output.push_str(&note);
    }
}

fn config_for_remaining_subagent_budget(
    config: &RunConfig,
    cost_tracker: &CostTracker,
    child_budget: Option<&orca_core::budget::BudgetSpec>,
) -> RunConfig {
    let mut child_config = config.clone();
    if let Some(child_budget) = child_budget {
        // The parent operation's lease bounds this child precisely (parent
        // remaining minus outstanding reservations); every dimension comes
        // from the lease spec.
        child_config.budget = orca_core::config::BudgetConfig::from_spec(*child_budget);
        return child_config;
    }
    if let Some(max_cost_usd_micros) = config.budget.max_cost_usd_micros {
        let spent_micros = crate::cost::usd_to_micros(cost_tracker.totals().estimated_cost_usd);
        child_config.budget.max_cost_usd_micros =
            Some(max_cost_usd_micros.saturating_sub(spent_micros));
    }
    child_config
}

/// Applies a lease-derived budget spec to a child config copy.
fn apply_child_budget_spec(config: &RunConfig, spec: &orca_core::budget::BudgetSpec) -> RunConfig {
    let mut child_config = config.clone();
    child_config.budget = orca_core::config::BudgetConfig::from_spec(*spec);
    child_config
}

fn emit_runtime_subagent_terminal(
    events: &mut EventFactory,
    sink: &mut EventSink<impl io::Write>,
    output: &RuntimeSubagentCallOutput,
    event_error: &mut Option<io::Error>,
) {
    let Some(task) = output.task.as_ref() else {
        return;
    };
    emit_batch_event(
        sink,
        task.attach_to_event(events.subagent_completed(
            &output.tool_request.id,
            &output.description,
            output.status.clone(),
            output.event_output.as_deref(),
            output.event_error.as_deref(),
        )),
        event_error,
    );
}

#[allow(clippy::too_many_arguments)]
fn emit_rejected_subagent_lifecycle(
    events: &mut EventFactory,
    sink: &mut EventSink<impl io::Write>,
    tool_request: &tool_types::ToolRequest,
    description: &str,
    error: &str,
    emit_deltas: bool,
    event_error: &mut Option<io::Error>,
) {
    if !emit_deltas {
        return;
    }
    let mut lifecycle = RuntimeSessionLifecycle::new(format!("subagent-{}", tool_request.id));
    let task = lifecycle.start_task(RuntimeTaskKind::Subagent).clone();
    emit_batch_event(
        sink,
        task.attach_to_event(events.subagent_started(&tool_request.id, description)),
        event_error,
    );
    let failed = lifecycle
        .finish_task(RunStatus::Failed)
        .cloned()
        .unwrap_or_else(|| task.with_status(RuntimeTaskStatus::Failed));
    emit_batch_event(
        sink,
        failed.attach_to_event(events.subagent_completed(
            &tool_request.id,
            description,
            RunStatus::Failed,
            None,
            Some(error),
        )),
        event_error,
    );
}

#[cfg(test)]
mod tests {
    use std::io;
    use std::process::Command;
    use std::sync::{Arc, Mutex, mpsc};
    use std::thread;
    use std::time::{Duration, Instant};

    use crate::agent_child::{ChildAgentRequest, ChildAgentResult, ChildAgentRuntime};
    use crate::cost::CostTracker;
    use crate::hooks::HookRunner;
    use crate::instructions::ProjectInstructions;
    use crate::memory::MemoryBlock;
    use crate::tasks::TaskRegistry;
    use orca_core::approval_types::ActionKind;
    use orca_core::cancel::CancelToken;
    use orca_core::config::{OutputFormat, ProviderKind, RunConfig};
    use orca_core::event_schema::{EventFactory, RunStatus};
    use orca_core::event_sink::EventSink;
    use orca_core::hook_types::{HookConfig, HookEvent};
    use orca_core::model::ModelSelection;
    use orca_core::provider_types::Usage;
    use orca_core::subagent_config::SubagentConfig;
    use orca_core::tool_types;
    use orca_mcp::McpRegistry;

    use crate::agent_continuation::ContinuationStatus;
    use crate::child_agent_types::{
        SubagentActivityEvent, SubagentActivityOwner, SubagentActivityPayload,
        SubagentActivityReceipt,
    };
    use crate::protocol::{
        PermissionGrantScope, PermissionResponseDecision, RequestPermissionProfile,
    };
    use crate::runtime_permission::{
        RuntimePermissionContext, RuntimePermissionRequest, RuntimePermissionRequestHandler,
        RuntimePermissionResponse,
    };
    use crate::runtime_surface::{
        RuntimeSubagentActivityIngress, Sha256Digest, SurfaceTaskId, TaskRevision,
    };
    use crate::surface::SurfacePermissionOrigin;
    use crate::tool_turn::ToolTurnOutcome;

    fn platform_hook_script(unix: &str, windows: &str) -> String {
        if cfg!(windows) {
            windows.to_string()
        } else {
            unix.to_string()
        }
    }

    fn platform_test_deadline(unix_secs: u64, windows_secs: u64) -> Duration {
        Duration::from_secs(if cfg!(windows) {
            windows_secs
        } else {
            unix_secs
        })
    }

    /// A config whose threads work in `cwd`, as a parent's children do in
    /// production, not in the test process's directory, whose `.orca` can
    /// hold anything a developer left there.
    fn config_in(cwd: &std::path::Path, subagents: SubagentConfig) -> RunConfig {
        RunConfig {
            cwd: Some(cwd.to_path_buf()),
            ..config(subagents)
        }
    }

    fn config(subagents: SubagentConfig) -> RunConfig {
        RunConfig {
            app_version: "0.0.0-test".to_string(),
            prompt: String::new(),
            cwd: None,
            output_format: OutputFormat::Text,
            approval_mode: orca_core::approval_types::ApprovalMode::Suggest,
            startup_approval_mode: None,
            execution_profile: orca_core::capability::ExecutionProfile::Workspace,
            provider: ProviderKind::Mock,
            verifier: None,
            model: ModelSelection::parse(None).unwrap(),
            model_runtime: Default::default(),
            reasoning_effort: orca_core::config::ReasoningEffort::Max,
            api_key: None,
            base_url: None,
            history_mode: orca_core::config::HistoryMode::Disabled,
            show_session_picker: false,
            active_permission_profile: None,
            permission_profiles: Default::default(),
            runtime_workspace_roots: None,
            permission_rules: Default::default(),
            additional_working_directories: Vec::new(),
            budget: orca_core::config::BudgetConfig::default(),
            mcp_servers: Vec::new(),
            mcp_credentials_path: None,
            external_tools: Vec::new(),
            hooks: Vec::new(),
            subagents,
            computer_use: orca_core::config::ComputerUseConfig::default(),
            alarms: Default::default(),
            tools: Default::default(),
            workflows: Default::default(),
            theme: orca_core::config::ThemeName::Dark,
            vim_mode: false,
            vim_insert_escape: None,
            update_check: false,
            pricing_refresh: false,
            desktop_notifications: false,
            terminal_notifications: false,
            auto_memory: false,
        }
    }

    fn subagent_request(id: &str) -> tool_types::ToolRequest {
        tool_types::ToolRequest {
            id: id.to_string(),
            name: tool_types::ToolName::Subagent,
            action: ActionKind::Agent,
            target: Some(format!("inspect {id}")),
            raw_arguments: Some(
                serde_json::json!({
                    "description": format!("inspect {id}"),
                    "prompt": format!("inspect {id}"),
                    "mode": "sync"
                })
                .to_string(),
            ),
        }
    }

    fn history_writer_that_fails_on_append(
        label: &str,
    ) -> (tempfile::TempDir, crate::thread_store::SessionWriter) {
        let history = tempfile::tempdir().expect("history tempdir");
        let history_path = history.path().join("session.jsonl");
        let meta = crate::history::create_meta(history.path(), "mock", None, label);
        let mut meta_record = serde_json::to_value(meta)
            .expect("serialize history metadata")
            .as_object()
            .cloned()
            .expect("history metadata object");
        meta_record.insert("type".to_string(), serde_json::json!("session.meta"));
        std::fs::write(
            &history_path,
            format!("{}\n", serde_json::Value::Object(meta_record)),
        )
        .expect("seed history file");
        let mut writer =
            crate::thread_store::SessionWriter::append_to_existing(history_path.clone())
                .expect("open existing history");
        writer.enter_turn(orca_core::thread_identity::TurnId::new());
        std::fs::remove_file(&history_path).expect("remove history file");
        std::fs::create_dir(&history_path).expect("replace history file with directory");
        (history, writer)
    }

    #[test]
    fn batch_plan_stops_at_async_request_boundary() {
        let mut subagents = SubagentConfig::default();
        subagents.limits.max_running = 3;
        let config = config(subagents);
        let async_request = tool_types::ToolRequest {
            raw_arguments: Some(
                serde_json::json!({
                    "description": "async task",
                    "prompt": "inspect later",
                    "mode": "async"
                })
                .to_string(),
            ),
            ..subagent_request("async")
        };
        let requests = vec![subagent_request("a"), async_request, subagent_request("b")];

        assert!(super::should_run_subagent_batch(&config, &requests[0], 0));
        assert_eq!(super::collect_subagent_batch(&config, &requests, 0), 1);
    }

    #[test]
    fn budget_mode_disables_parallel_subagent_batching() {
        let subagents = SubagentConfig {
            limits: orca_core::subagent_config::SubagentLimits {
                max_running: 3,
                ..Default::default()
            },
            ..SubagentConfig::default()
        };
        let mut config = config(subagents);
        config.budget.max_cost_usd_micros = Some(1_000_000);
        let requests = [subagent_request("a"), subagent_request("b")];

        assert!(!super::should_run_subagent_batch(&config, &requests[0], 0));
    }

    #[test]
    fn sync_subagent_receives_only_remaining_aggregate_budget() {
        let mut config = config(SubagentConfig::default());
        config.budget.max_cost_usd_micros = Some(500_000);
        let mut cost_tracker =
            CostTracker::new(None).with_clock(crate::pricing::rates::off_peak_instant);
        cost_tracker.add_usage(Usage {
            input_tokens: 1_000_000,
            output_tokens: 0,
            cache_tokens: 0,
        });

        let child_config =
            super::config_for_remaining_subagent_budget(&config, &cost_tracker, None);

        // 1M flash input tokens cost $0.15 off-peak, leaving $0.35 of the $0.50 budget.
        let remaining = child_config
            .budget
            .max_cost_usd_micros
            .expect("remaining budget");
        assert!((remaining as f64 - 350_000.0).abs() < 2_000.0);
        assert_eq!(config.budget.max_cost_usd_micros, Some(500_000));
    }

    #[test]
    fn record_subagent_batch_results_returns_plain_failure_to_the_model() {
        let request = subagent_request("failed");
        let result = tool_types::ToolResult::failed(&request, "child failed", None);
        let mut conversation = orca_core::conversation::Conversation::new();

        let outcome = super::record_subagent_batch_results(
            &mut conversation,
            None,
            vec![(RunStatus::Failed, result)],
            true,
        )
        .expect("records subagent batch result");

        assert!(matches!(
            outcome,
            super::SubagentBatchRecordOutcome::Continue
        ));
        assert_eq!(conversation.messages.len(), 1);
    }

    #[test]
    fn record_subagent_batch_results_terminalizes_continuation_ownership_violation() {
        let request = subagent_request("resume");
        let result = tool_types::ToolResult::failed(
            &request,
            "continuation_parent_mismatch: attempted cross-session resume",
            None,
        );
        let mut conversation = orca_core::conversation::Conversation::new();

        let outcome = super::record_subagent_batch_results(
            &mut conversation,
            None,
            vec![(RunStatus::Failed, result)],
            true,
        )
        .expect("record continuation violation");

        assert!(matches!(
            outcome,
            super::SubagentBatchRecordOutcome::Return {
                status: RunStatus::Failed,
                ..
            }
        ));
        assert_eq!(conversation.messages.len(), 1);
    }

    #[test]
    fn record_subagent_batch_results_records_all_siblings_after_plain_failure() {
        let first_request = subagent_request("first");
        let failed_request = subagent_request("failed");
        let third_request = subagent_request("third");
        let mut conversation = orca_core::conversation::Conversation::new();

        let outcome = super::record_subagent_batch_results(
            &mut conversation,
            None,
            vec![
                (
                    RunStatus::Success,
                    tool_types::ToolResult::completed(
                        &first_request,
                        "first completed".to_string(),
                        false,
                    ),
                ),
                (
                    RunStatus::Failed,
                    tool_types::ToolResult::failed(&failed_request, "child failed", None),
                ),
                (
                    RunStatus::Success,
                    tool_types::ToolResult::completed(
                        &third_request,
                        "third completed".to_string(),
                        false,
                    ),
                ),
            ],
            false,
        )
        .expect("record complete subagent batch");

        assert!(matches!(
            outcome,
            super::SubagentBatchRecordOutcome::Continue
        ));
        assert_eq!(conversation.messages.len(), 3);
        assert_eq!(
            conversation
                .messages
                .iter()
                .map(|message| match message {
                    orca_core::conversation::Message::Tool { tool_call_id, .. } => {
                        tool_call_id.as_str()
                    }
                    _ => panic!("expected tool result"),
                })
                .collect::<Vec<_>>(),
            vec!["first", "failed", "third"]
        );
    }

    #[test]
    fn record_subagent_batch_results_keeps_live_terminals_after_history_failure() {
        let (_history, mut writer) =
            history_writer_that_fails_on_append("subagent batch history failure");
        let first = subagent_request("first");
        let second = subagent_request("second");
        let mut conversation = orca_core::conversation::Conversation::new();

        super::record_subagent_batch_results(
            &mut conversation,
            Some(&mut writer),
            vec![
                (
                    RunStatus::Success,
                    tool_types::ToolResult::completed(&first, "first completed".to_string(), false),
                ),
                (
                    RunStatus::Success,
                    tool_types::ToolResult::completed(
                        &second,
                        "second completed".to_string(),
                        false,
                    ),
                ),
            ],
            true,
        )
        .expect("a history append failure must not fail the subagent batch");

        // The writer is degraded but both live results (and their terminals)
        // stay in the conversation.
        assert!(writer.is_degraded());
        assert_eq!(
            conversation
                .messages
                .iter()
                .map(|message| match message {
                    orca_core::conversation::Message::Tool {
                        tool_call_id,
                        terminal: Some(terminal),
                        ..
                    } => (tool_call_id.as_str(), terminal.status),
                    _ => panic!("expected terminal-aware tool result"),
                })
                .collect::<Vec<_>>(),
            [
                ("first", tool_types::ToolStatus::Completed),
                ("second", tool_types::ToolStatus::Completed),
            ]
        );
    }

    #[test]
    fn run_subagent_batch_tool_turn_executes_and_records_results() {
        let cwd = tempfile::tempdir().expect("temp cwd");
        let mut subagents = SubagentConfig::default();
        subagents.limits.max_running = 2;
        let config = config(subagents);
        let mut events = EventFactory::new("subagent-batch-turn".to_string());
        let mut sink = EventSink::new(Vec::new(), OutputFormat::Jsonl);
        let requests = vec![subagent_request("injected"), subagent_request("injected")];
        let instructions = ProjectInstructions::default();
        let memory = MemoryBlock::default();
        let mcp_registry = McpRegistry::default();
        let hooks = HookRunner::default();
        let mut cost_tracker = CostTracker::new(None);
        let cancel = CancelToken::new();
        let task_registry = TaskRegistry::new("subagent-batch-turn".to_string());
        let mut conversation = orca_core::conversation::Conversation::new();

        let (batch_result, _receipts) =
            super::run_subagent_batch_tool_turn(super::RuntimeSubagentBatchToolTurnContext {
                request: super::RuntimeSubagentBatchToolTurnRequest {
                    config: &config,
                    cwd: cwd.path(),
                    tool_requests: &requests,
                    subagent_depth: 0,
                    child_budgets: Vec::new(),
                    emit_deltas: true,
                },
                io: super::RuntimeSubagentBatchToolTurnIo {
                    events: &mut events,
                    sink: &mut sink,
                    conversation: &mut conversation,
                    history_writer: None,
                    cost_tracker: &mut cost_tracker,
                },
                services: super::RuntimeSubagentBatchToolTurnServices {
                    instructions: &instructions,
                    memory: &memory,
                    mcp_registry: &mcp_registry,
                    hooks: &hooks,
                },
                runtime: super::RuntimeSubagentBatchToolTurnRuntime {
                    agent_catalog: None,
                    cancel: &cancel,
                    task_registry: &task_registry,
                    root_task_id: None,
                    parent_task_id: None,
                    workflow_ipc: None,
                    activity_ingress: None,
                    permission_handler: None,
                    agent_controller: None,
                },
                child_executor: fake_child_executor::<std::io::Sink>,
            });
        let outcome = batch_result.expect("run subagent batch tool turn");

        assert!(matches!(outcome, ToolTurnOutcome::Continue));
        assert_eq!(conversation.messages.len(), 2);
        assert!(
            matches!(&conversation.messages[0], orca_core::conversation::Message::Tool { tool_call_id, content, .. }
                if tool_call_id == "injected" && content.contains("injected child result"))
        );
        assert!(
            matches!(&conversation.messages[1], orca_core::conversation::Message::Tool { tool_call_id, content, .. }
                if tool_call_id == "injected" && content.contains("injected child result"))
        );
    }

    fn fake_child_executor<W: io::Write>(
        _config: &RunConfig,
        request: &ChildAgentRequest,
        _runtime: &mut ChildAgentRuntime<'_, W>,
        _child_cost_tracker: &mut CostTracker,
    ) -> io::Result<ChildAgentResult> {
        assert_eq!(request.prompt, "inspect injected");
        Ok(ChildAgentResult {
            status: RunStatus::Success,
            final_message: Some("injected child result".to_string()),
            error: None,
            budget_usage: None,
        })
    }

    fn silent_child_executor<W: io::Write>(
        _config: &RunConfig,
        _request: &ChildAgentRequest,
        _runtime: &mut ChildAgentRuntime<'_, W>,
        _child_cost_tracker: &mut CostTracker,
    ) -> io::Result<ChildAgentResult> {
        Ok(ChildAgentResult {
            status: RunStatus::Success,
            final_message: Some("Mock silent final response.".to_string()),
            error: None,
            budget_usage: None,
        })
    }

    struct CapturingPermissionHandler {
        requests: Arc<Mutex<Vec<RuntimePermissionRequest>>>,
    }

    #[derive(Debug, Default)]
    struct CapturingActivityIngress {
        events: Mutex<Vec<SubagentActivityEvent>>,
    }

    impl RuntimeSubagentActivityIngress for CapturingActivityIngress {
        fn owner(&self) -> SubagentActivityOwner {
            SubagentActivityOwner::DetachedTask {
                task_id: SurfaceTaskId::try_new("permission-test-owner").unwrap(),
                task_revision: TaskRevision::try_new(1).unwrap(),
                authority_digest: Sha256Digest::new([7; 32]),
            }
        }

        fn commit_activity(
            &self,
            event: SubagentActivityEvent,
        ) -> io::Result<SubagentActivityReceipt> {
            self.events.lock().unwrap().push(event);
            Ok(SubagentActivityReceipt::Committed)
        }
    }

    #[derive(Debug, Default)]
    struct FailingTerminalActivityIngress {
        events: Mutex<Vec<SubagentActivityEvent>>,
    }

    impl RuntimeSubagentActivityIngress for FailingTerminalActivityIngress {
        fn owner(&self) -> SubagentActivityOwner {
            SubagentActivityOwner::DetachedTask {
                task_id: SurfaceTaskId::try_new("failing-terminal-owner").unwrap(),
                task_revision: TaskRevision::try_new(1).unwrap(),
                authority_digest: Sha256Digest::new([6; 32]),
            }
        }

        fn commit_activity(
            &self,
            event: SubagentActivityEvent,
        ) -> io::Result<SubagentActivityReceipt> {
            if matches!(event.payload, SubagentActivityPayload::Completed { .. }) {
                return Err(io::Error::other("simulated ambiguous terminal commit"));
            }
            self.events.lock().unwrap().push(event);
            Ok(SubagentActivityReceipt::Committed)
        }
    }

    #[derive(Debug)]
    struct ContinuationCheckingActivityIngress {
        registry: TaskRegistry,
        events: Mutex<Vec<SubagentActivityEvent>>,
        terminal_continuation_statuses: Mutex<Vec<Option<ContinuationStatus>>>,
    }

    impl ContinuationCheckingActivityIngress {
        fn new(registry: TaskRegistry) -> Self {
            Self {
                registry,
                events: Mutex::new(Vec::new()),
                terminal_continuation_statuses: Mutex::new(Vec::new()),
            }
        }
    }

    impl RuntimeSubagentActivityIngress for ContinuationCheckingActivityIngress {
        fn owner(&self) -> SubagentActivityOwner {
            SubagentActivityOwner::DetachedTask {
                task_id: SurfaceTaskId::try_new("continuation-order-owner").unwrap(),
                task_revision: TaskRevision::try_new(1).unwrap(),
                authority_digest: Sha256Digest::new([8; 32]),
            }
        }

        fn commit_activity(
            &self,
            event: SubagentActivityEvent,
        ) -> io::Result<SubagentActivityReceipt> {
            if matches!(event.payload, SubagentActivityPayload::Completed { .. }) {
                let status = self
                    .registry
                    .continuation_projection(event.task_id.as_str())
                    .ok()
                    .flatten()
                    .and_then(|projection| {
                        self.registry
                            .continuation_store()
                            .ok()?
                            .load_record(&projection.continuation_id)
                            .ok()?
                            .map(|record| record.status)
                    });
                self.terminal_continuation_statuses
                    .lock()
                    .unwrap()
                    .push(status);
            }
            self.events.lock().unwrap().push(event);
            Ok(SubagentActivityReceipt::Committed)
        }
    }

    fn hosted_request(id: &str, description: &str, prompt: &str) -> tool_types::ToolRequest {
        tool_types::ToolRequest {
            raw_arguments: Some(
                serde_json::json!({"mode": "sync",
                    "description": description,
                    "prompt": prompt,
                })
                .to_string(),
            ),
            ..subagent_request(id)
        }
    }

    fn execute_hosted_batch_for_test(
        config: RunConfig,
        cwd: std::path::PathBuf,
        requests: Vec<tool_types::ToolRequest>,
        cancel: CancelToken,
        task_registry: TaskRegistry,
        activity_ingress: Arc<dyn RuntimeSubagentActivityIngress>,
        controller: Arc<crate::agent_controller::AgentController>,
    ) -> super::SubagentBatchExecution {
        let mut events = EventFactory::new("hosted-cancellation-batch".to_string());
        let mut sink = EventSink::new(Vec::new(), OutputFormat::Jsonl);
        let instructions = ProjectInstructions::default();
        let memory = MemoryBlock::default();
        let mcp_registry = McpRegistry::default();
        let hooks = HookRunner::default();
        let mut cost_tracker = CostTracker::new(None);
        super::execute_subagent_batch(
            None,
            &config,
            &cwd,
            &mut events,
            &mut sink,
            &requests,
            0,
            false,
            &instructions,
            &memory,
            &mcp_registry,
            &hooks,
            &mut cost_tracker,
            &cancel,
            &task_registry,
            None,
            None,
            None,
            unexpected_child_executor::<io::Sink>,
            None,
            Some(activity_ingress),
            Some(controller),
            &[],
            None,
        )
    }

    impl RuntimePermissionRequestHandler for CapturingPermissionHandler {
        fn request_permissions(
            &self,
            request: &RuntimePermissionRequest,
        ) -> io::Result<RuntimePermissionResponse> {
            self.requests.lock().unwrap().push(request.clone());
            Ok(RuntimePermissionResponse {
                decision: PermissionResponseDecision::Allow,
                scope: PermissionGrantScope::Turn,
                permissions: request.permissions.clone(),
                strict_auto_review: false,
            })
        }
    }

    fn child_executor_observes_permission_handler<W: io::Write>(
        _config: &RunConfig,
        request: &ChildAgentRequest,
        runtime: &mut ChildAgentRuntime<'_, W>,
        _child_cost_tracker: &mut CostTracker,
    ) -> io::Result<ChildAgentResult> {
        let handler = runtime
            .permission_handler
            .as_ref()
            .ok_or_else(|| io::Error::other("sync child permission handler missing"))?;
        let permission_request = RuntimePermissionRequest {
            id: request.prompt.clone(),
            reason: None,
            permissions: RequestPermissionProfile::default(),
            context: RuntimePermissionContext::foreground(SurfacePermissionOrigin::CommandExec),
        };
        handler.request_permissions(&permission_request)?;
        Ok(ChildAgentResult {
            status: RunStatus::Success,
            final_message: Some("permission handler observed".to_string()),
            error: None,
            budget_usage: None,
        })
    }

    fn unexpected_child_executor<W: io::Write>(
        _config: &RunConfig,
        _request: &ChildAgentRequest,
        _runtime: &mut ChildAgentRuntime<'_, W>,
        _child_cost_tracker: &mut CostTracker,
    ) -> io::Result<ChildAgentResult> {
        panic!("budget-rejected async subagent must not start a child executor")
    }

    fn cancelled_child_executor<W: io::Write>(
        _config: &RunConfig,
        _request: &ChildAgentRequest,
        _runtime: &mut ChildAgentRuntime<'_, W>,
        _child_cost_tracker: &mut CostTracker,
    ) -> io::Result<ChildAgentResult> {
        Ok(ChildAgentResult {
            status: RunStatus::Cancelled,
            final_message: None,
            error: Some("child turn cancelled".to_string()),
            budget_usage: None,
        })
    }

    fn started_child_executor<W: io::Write>(
        _config: &RunConfig,
        request: &ChildAgentRequest,
        runtime: &mut ChildAgentRuntime<'_, W>,
        _child_cost_tracker: &mut CostTracker,
    ) -> io::Result<ChildAgentResult> {
        let marker = runtime
            .cwd
            .join(format!("{}.started", request.prompt.replace(' ', "-")));
        std::fs::write(marker, "started\n")?;
        Ok(ChildAgentResult {
            status: RunStatus::Success,
            final_message: Some("child finished".to_string()),
            error: None,
            budget_usage: None,
        })
    }

    fn delayed_child_executor<W: io::Write>(
        _config: &RunConfig,
        _request: &ChildAgentRequest,
        runtime: &mut ChildAgentRuntime<'_, W>,
        _child_cost_tracker: &mut CostTracker,
    ) -> io::Result<ChildAgentResult> {
        std::thread::sleep(Duration::from_millis(250));
        std::fs::write(runtime.cwd.join("delayed-child-finished"), "finished\n")?;
        Ok(ChildAgentResult {
            status: RunStatus::Success,
            final_message: Some("finished".to_string()),
            error: None,
            budget_usage: None,
        })
    }

    fn panic_child_executor<W: io::Write>(
        _config: &RunConfig,
        _request: &ChildAgentRequest,
        _runtime: &mut ChildAgentRuntime<'_, W>,
        _child_cost_tracker: &mut CostTracker,
    ) -> io::Result<ChildAgentResult> {
        panic!("child worker panic")
    }

    #[derive(Default)]
    struct FailThirdFlush {
        flushes: usize,
    }

    impl io::Write for FailThirdFlush {
        fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
            Ok(buffer.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            self.flushes += 1;
            if self.flushes == 3 {
                return Err(io::Error::other("event consumer disconnected"));
            }
            Ok(())
        }
    }

    #[test]
    fn subagent_batch_cancellation_stops_blocked_hook_and_unstarted_sibling() {
        let cwd = tempfile::tempdir().expect("temp cwd");
        let mut subagents = SubagentConfig::default();
        subagents.limits.max_running = 2;
        let config = config(subagents);
        let mut events = EventFactory::new("subagent-batch-hook-cancel".to_string());
        let mut sink = EventSink::new(Vec::new(), OutputFormat::Jsonl);
        let requests = vec![subagent_request("first"), subagent_request("second")];
        let instructions = ProjectInstructions::default();
        let memory = MemoryBlock::default();
        let mcp_registry = McpRegistry::default();
        let hooks = HookRunner::new(vec![HookConfig {
            event: HookEvent::PreToolUse,
            command: platform_hook_script(
                r#"if [ "$ORCA_TOOL_TARGET" = "inspect second" ]; then sleep 5; fi"#,
                "if ($env:ORCA_TOOL_TARGET -eq 'inspect second') { Start-Sleep -Seconds 5 }",
            ),
            tool: Some("subagent".to_string()),
        }]);
        let mut cost_tracker = CostTracker::new(None);
        let cancel = CancelToken::new();
        let task_registry = TaskRegistry::new("subagent-batch-hook-cancel".to_string());
        let mut conversation = orca_core::conversation::Conversation::new();
        let started = Instant::now();
        let parent_cancel = cancel.clone();
        let first_child_started = cwd.path().join("inspect-first.started");
        let cancel_parent = std::thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(5);
            while !first_child_started.exists() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(5));
            }
            parent_cancel.cancel();
        });

        let (batch_result, _receipts) =
            super::run_subagent_batch_tool_turn(super::RuntimeSubagentBatchToolTurnContext {
                request: super::RuntimeSubagentBatchToolTurnRequest {
                    config: &config,
                    cwd: cwd.path(),
                    tool_requests: &requests,
                    subagent_depth: 0,
                    child_budgets: Vec::new(),
                    emit_deltas: false,
                },
                io: super::RuntimeSubagentBatchToolTurnIo {
                    events: &mut events,
                    sink: &mut sink,
                    conversation: &mut conversation,
                    history_writer: None,
                    cost_tracker: &mut cost_tracker,
                },
                services: super::RuntimeSubagentBatchToolTurnServices {
                    instructions: &instructions,
                    memory: &memory,
                    mcp_registry: &mcp_registry,
                    hooks: &hooks,
                },
                runtime: super::RuntimeSubagentBatchToolTurnRuntime {
                    agent_catalog: None,
                    cancel: &cancel,
                    task_registry: &task_registry,
                    root_task_id: None,
                    parent_task_id: None,
                    workflow_ipc: None,
                    activity_ingress: None,
                    permission_handler: None,
                    agent_controller: None,
                },
                child_executor: started_child_executor::<std::io::Sink>,
            });
        cancel_parent.join().unwrap();
        let outcome = batch_result.expect("cancel subagent batch");

        assert!(started.elapsed() < platform_test_deadline(2, 4));
        assert!(matches!(
            outcome,
            ToolTurnOutcome::Return {
                status: RunStatus::Cancelled,
                ..
            }
        ));
        assert!(cwd.path().join("inspect-first.started").exists());
        assert!(!cwd.path().join("inspect-second.started").exists());
        assert_eq!(conversation.messages.len(), 2);
        assert!(matches!(
            &conversation.messages[1],
            orca_core::conversation::Message::Tool {
                terminal: Some(terminal),
                ..
            } if terminal.status == tool_types::ToolStatus::Cancelled
                && terminal.started == tool_types::ToolInvocationStarted::No
        ));
    }

    #[test]
    fn subagent_batch_joins_started_worker_before_event_io_error_returns() {
        let cwd = tempfile::tempdir().expect("temp cwd");
        let mut subagents = SubagentConfig::default();
        subagents.limits.max_running = 2;
        let config = config(subagents);
        let mut events = EventFactory::new("subagent-batch-event-error".to_string());
        let mut sink = EventSink::new(FailThirdFlush::default(), OutputFormat::Text);
        let requests = vec![subagent_request("first"), subagent_request("second")];
        let instructions = ProjectInstructions::default();
        let memory = MemoryBlock::default();
        let mcp_registry = McpRegistry::default();
        let hooks = HookRunner::default();
        let mut cost_tracker = CostTracker::new(None);
        let cancel = CancelToken::new();
        let task_registry = TaskRegistry::new("subagent-batch-event-error".to_string());
        let mut conversation = orca_core::conversation::Conversation::new();
        let started = Instant::now();

        let (batch_result, _receipts) =
            super::run_subagent_batch_tool_turn(super::RuntimeSubagentBatchToolTurnContext {
                request: super::RuntimeSubagentBatchToolTurnRequest {
                    config: &config,
                    cwd: cwd.path(),
                    tool_requests: &requests,
                    subagent_depth: 0,
                    child_budgets: Vec::new(),
                    emit_deltas: true,
                },
                io: super::RuntimeSubagentBatchToolTurnIo {
                    events: &mut events,
                    sink: &mut sink,
                    conversation: &mut conversation,
                    history_writer: None,
                    cost_tracker: &mut cost_tracker,
                },
                services: super::RuntimeSubagentBatchToolTurnServices {
                    instructions: &instructions,
                    memory: &memory,
                    mcp_registry: &mcp_registry,
                    hooks: &hooks,
                },
                runtime: super::RuntimeSubagentBatchToolTurnRuntime {
                    agent_catalog: None,
                    cancel: &cancel,
                    task_registry: &task_registry,
                    root_task_id: None,
                    parent_task_id: None,
                    workflow_ipc: None,
                    activity_ingress: None,
                    permission_handler: None,
                    agent_controller: None,
                },
                child_executor: delayed_child_executor::<std::io::Sink>,
            });
        let error = match batch_result {
            Err(error) => error,
            Ok(_) => panic!("third event flush should fail after recording terminals"),
        };

        assert!(error.to_string().contains("event consumer disconnected"));
        assert!(started.elapsed() >= Duration::from_millis(200));
        assert!(cwd.path().join("delayed-child-finished").exists());
        assert_eq!(conversation.messages.len(), 2);
        assert!(matches!(
            &conversation.messages[0],
            orca_core::conversation::Message::Tool {
                terminal: Some(terminal),
                ..
            } if terminal.status == tool_types::ToolStatus::Completed
        ));
        assert!(matches!(
            &conversation.messages[1],
            orca_core::conversation::Message::Tool {
                terminal: Some(terminal),
                ..
            } if terminal.status == tool_types::ToolStatus::Failed
                && terminal.started == tool_types::ToolInvocationStarted::No
        ));
    }

    #[test]
    fn subagent_batch_panic_is_indeterminate_and_closes_lifecycle_event() {
        let cwd = tempfile::tempdir().expect("temp cwd");
        let mut subagents = SubagentConfig::default();
        subagents.limits.max_running = 2;
        let config = config(subagents);
        let mut events = EventFactory::new("subagent-batch-panic".to_string());
        let mut sink = EventSink::new(Vec::new(), OutputFormat::Jsonl);
        let requests = vec![subagent_request("panic")];
        let instructions = ProjectInstructions::default();
        let memory = MemoryBlock::default();
        let mcp_registry = McpRegistry::default();
        let hooks = HookRunner::default();
        let mut cost_tracker = CostTracker::new(None);
        let cancel = CancelToken::new();
        let task_registry = TaskRegistry::new("subagent-batch-panic".to_string());
        let mut conversation = orca_core::conversation::Conversation::new();

        let (batch_result, _receipts) =
            super::run_subagent_batch_tool_turn(super::RuntimeSubagentBatchToolTurnContext {
                request: super::RuntimeSubagentBatchToolTurnRequest {
                    config: &config,
                    cwd: cwd.path(),
                    tool_requests: &requests,
                    subagent_depth: 0,
                    child_budgets: Vec::new(),
                    emit_deltas: true,
                },
                io: super::RuntimeSubagentBatchToolTurnIo {
                    events: &mut events,
                    sink: &mut sink,
                    conversation: &mut conversation,
                    history_writer: None,
                    cost_tracker: &mut cost_tracker,
                },
                services: super::RuntimeSubagentBatchToolTurnServices {
                    instructions: &instructions,
                    memory: &memory,
                    mcp_registry: &mcp_registry,
                    hooks: &hooks,
                },
                runtime: super::RuntimeSubagentBatchToolTurnRuntime {
                    agent_catalog: None,
                    cancel: &cancel,
                    task_registry: &task_registry,
                    root_task_id: None,
                    parent_task_id: None,
                    workflow_ipc: None,
                    activity_ingress: None,
                    permission_handler: None,
                    agent_controller: None,
                },
                child_executor: panic_child_executor::<std::io::Sink>,
            });
        let outcome = batch_result.expect("panic must become a terminal result");

        assert!(matches!(
            outcome,
            ToolTurnOutcome::Return {
                status: RunStatus::Failed,
                ..
            }
        ));
        assert!(matches!(
            &conversation.messages[0],
            orca_core::conversation::Message::Tool {
                terminal: Some(terminal),
                ..
            } if terminal.status == tool_types::ToolStatus::Indeterminate
                && terminal.started == tool_types::ToolInvocationStarted::Yes
        ));
        let emitted = String::from_utf8(sink.writer_mut().clone()).expect("jsonl events");
        let parsed = emitted
            .lines()
            .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
            .collect::<Vec<_>>();
        assert!(parsed.iter().any(|event| {
            event["type"] == "subagent.completed"
                && event["payload"]["status"] == "failed"
                && event["payload"]["task"]["status"] == "failed"
        }));
        assert!(parsed.iter().any(|event| {
            event["type"] == "tool.call.completed" && event["payload"]["status"] == "indeterminate"
        }));
    }

    fn remove_worktree_child_executor<W: io::Write>(
        _config: &RunConfig,
        _request: &ChildAgentRequest,
        runtime: &mut ChildAgentRuntime<'_, W>,
        _child_cost_tracker: &mut CostTracker,
    ) -> io::Result<ChildAgentResult> {
        std::fs::remove_dir_all(runtime.cwd).expect("remove child worktree");
        Ok(ChildAgentResult {
            status: RunStatus::Success,
            final_message: Some("child completed before cleanup".to_string()),
            error: None,
            budget_usage: None,
        })
    }

    fn run_git(cwd: &std::path::Path, args: &[&str]) {
        let output = Command::new("git")
            .current_dir(cwd)
            .args(args)
            .output()
            .expect("run git");
        assert!(
            output.status.success(),
            "git {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    fn isolated_subagent_cleanup_failure_returns_started_terminal() {
        let repo = tempfile::tempdir().expect("temp repo");
        run_git(repo.path(), &["init"]);
        run_git(repo.path(), &["config", "user.email", "orca@example.test"]);
        run_git(repo.path(), &["config", "user.name", "Orca Test"]);
        std::fs::write(repo.path().join("tracked.txt"), "tracked\n").expect("write fixture");
        run_git(repo.path(), &["add", "tracked.txt"]);
        run_git(repo.path(), &["commit", "-m", "seed"]);

        let config = config(SubagentConfig::default());
        let request = tool_types::ToolRequest {
            raw_arguments: Some(
                serde_json::json!({"mode": "sync",
                    "description": "cleanup failure",
                    "prompt": "cleanup failure",
                    "isolation": "worktree"
                })
                .to_string(),
            ),
            ..subagent_request("cleanup-failure")
        };
        let mut events = EventFactory::new("subagent-cleanup-failure".to_string());
        let mut sink = EventSink::new(Vec::new(), OutputFormat::Jsonl);
        let instructions = ProjectInstructions::default();
        let memory = MemoryBlock::default();
        let mcp_registry = McpRegistry::default();
        let hooks = HookRunner::default();
        let mut cost_tracker = CostTracker::new(None);
        let cancel = CancelToken::new();
        let task_registry = TaskRegistry::new("subagent-cleanup-failure".to_string());
        let mut event_error = None;

        let (result, _receipt) = super::execute_subagent_tool(
            &config,
            repo.path(),
            &mut events,
            &mut sink,
            &request,
            0,
            &instructions,
            &memory,
            &mcp_registry,
            &hooks,
            true,
            &mut cost_tracker,
            &cancel,
            &task_registry,
            None,
            None,
            remove_worktree_child_executor::<io::Sink>,
            &mut event_error,
            None,
        )
        .expect("cleanup failure must return a tool terminal");

        assert_eq!(result.status, tool_types::ToolStatus::Failed);
        assert_eq!(
            result.terminal().started,
            tool_types::ToolInvocationStarted::Yes
        );
        assert!(
            result
                .error
                .as_deref()
                .is_some_and(|error| error.contains("failed to finish subagent worktree"))
        );
        let emitted = String::from_utf8(sink.writer_mut().clone()).expect("jsonl events");
        assert!(emitted.lines().any(|line| {
            let event: serde_json::Value = serde_json::from_str(line).unwrap();
            event["type"] == "subagent.completed" && event["payload"]["status"] == "failed"
        }));
    }

    #[test]
    fn isolated_subagent_panic_cleans_registered_worktree_before_returning() {
        let repo = tempfile::tempdir().expect("temp repo");
        run_git(repo.path(), &["init"]);
        run_git(repo.path(), &["config", "user.email", "orca@example.test"]);
        run_git(repo.path(), &["config", "user.name", "Orca Test"]);
        std::fs::write(repo.path().join("tracked.txt"), "tracked\n").expect("write fixture");
        run_git(repo.path(), &["add", "tracked.txt"]);
        run_git(repo.path(), &["commit", "-m", "seed"]);

        let config = config(SubagentConfig::default());
        let request = tool_types::ToolRequest {
            raw_arguments: Some(
                serde_json::json!({"mode": "sync",
                    "description": "panic cleanup",
                    "prompt": "panic cleanup",
                    "isolation": "worktree"
                })
                .to_string(),
            ),
            ..subagent_request("panic-cleanup")
        };
        let mut events = EventFactory::new("subagent-panic-cleanup".to_string());
        let mut sink = EventSink::new(Vec::new(), OutputFormat::Jsonl);
        let instructions = ProjectInstructions::default();
        let memory = MemoryBlock::default();
        let mcp_registry = McpRegistry::default();
        let hooks = HookRunner::default();
        let mut cost_tracker = CostTracker::new(None);
        let cancel = CancelToken::new();
        let task_registry = TaskRegistry::new("subagent-panic-cleanup".to_string());
        let mut event_error = None;

        let (result, _receipt) = super::execute_subagent_tool(
            &config,
            repo.path(),
            &mut events,
            &mut sink,
            &request,
            0,
            &instructions,
            &memory,
            &mcp_registry,
            &hooks,
            true,
            &mut cost_tracker,
            &cancel,
            &task_registry,
            None,
            None,
            panic_child_executor::<io::Sink>,
            &mut event_error,
            None,
        )
        .expect("panic must become a terminal after worktree cleanup");

        assert_eq!(result.status, tool_types::ToolStatus::Indeterminate);
        assert!(
            result
                .error
                .as_deref()
                .is_some_and(|error| error.contains("Worktree cleaned:"))
        );
        let listed = Command::new("git")
            .current_dir(repo.path())
            .args(["worktree", "list", "--porcelain"])
            .output()
            .expect("list worktrees");
        assert!(listed.status.success());
        let registered = String::from_utf8_lossy(&listed.stdout)
            .lines()
            .filter(|line| line.starts_with("worktree "))
            .count();
        assert_eq!(registered, 1, "clean panic worktree must be removed");
    }

    #[test]
    fn subagent_batch_preserves_cancelled_child_terminals() {
        let cwd = tempfile::tempdir().expect("temp cwd");
        let mut subagents = SubagentConfig::default();
        subagents.limits.max_running = 2;
        let config = config(subagents);
        let mut events = EventFactory::new("subagent-batch-cancelled".to_string());
        let mut sink = EventSink::new(Vec::new(), OutputFormat::Jsonl);
        let requests = vec![
            subagent_request("cancelled-1"),
            subagent_request("cancelled-2"),
        ];
        let instructions = ProjectInstructions::default();
        let memory = MemoryBlock::default();
        let mcp_registry = McpRegistry::default();
        let hooks = HookRunner::default();
        let mut cost_tracker = CostTracker::new(None);
        let cancel = CancelToken::new();
        let task_registry = TaskRegistry::new("subagent-batch-cancelled".to_string());
        let mut conversation = orca_core::conversation::Conversation::new();

        let (batch_result, _receipts) =
            super::run_subagent_batch_tool_turn(super::RuntimeSubagentBatchToolTurnContext {
                request: super::RuntimeSubagentBatchToolTurnRequest {
                    config: &config,
                    cwd: cwd.path(),
                    tool_requests: &requests,
                    subagent_depth: 0,
                    child_budgets: Vec::new(),
                    emit_deltas: true,
                },
                io: super::RuntimeSubagentBatchToolTurnIo {
                    events: &mut events,
                    sink: &mut sink,
                    conversation: &mut conversation,
                    history_writer: None,
                    cost_tracker: &mut cost_tracker,
                },
                services: super::RuntimeSubagentBatchToolTurnServices {
                    instructions: &instructions,
                    memory: &memory,
                    mcp_registry: &mcp_registry,
                    hooks: &hooks,
                },
                runtime: super::RuntimeSubagentBatchToolTurnRuntime {
                    agent_catalog: None,
                    cancel: &cancel,
                    task_registry: &task_registry,
                    root_task_id: None,
                    parent_task_id: None,
                    workflow_ipc: None,
                    activity_ingress: None,
                    permission_handler: None,
                    agent_controller: None,
                },
                child_executor: cancelled_child_executor::<std::io::Sink>,
            });
        let outcome = batch_result.expect("run cancelled subagent batch");

        assert!(matches!(
            outcome,
            ToolTurnOutcome::Return {
                status: RunStatus::Cancelled,
                ..
            }
        ));
        assert_eq!(conversation.messages.len(), 2);
        for message in &conversation.messages {
            assert!(matches!(
                message,
                orca_core::conversation::Message::Tool {
                    terminal: Some(terminal),
                    ..
                } if terminal.status == tool_types::ToolStatus::Cancelled
                    && terminal.started == tool_types::ToolInvocationStarted::Yes
            ));
        }
    }

    #[test]
    fn sync_subagent_uses_injected_child_executor() {
        let cwd = tempfile::tempdir().expect("temp cwd");
        let config = config(SubagentConfig::default());
        let mut events = EventFactory::new("subagent-injected".to_string());
        let mut sink = EventSink::new(Vec::new(), OutputFormat::Jsonl);
        let request = tool_types::ToolRequest {
            raw_arguments: Some(
                serde_json::json!({"mode": "sync",
                    "description": "inspect injected",
                    "prompt": "inspect injected"
                })
                .to_string(),
            ),
            ..subagent_request("injected")
        };
        let instructions = ProjectInstructions::default();
        let memory = MemoryBlock::default();
        let mcp_registry = McpRegistry::default();
        let hooks = HookRunner::default();
        let mut cost_tracker = CostTracker::new(None);
        let cancel = CancelToken::new();
        let task_registry = TaskRegistry::new("subagent-injected".to_string());
        let mut event_error = None;

        let (result, _receipt) = super::execute_subagent_tool(
            &config,
            cwd.path(),
            &mut events,
            &mut sink,
            &request,
            0,
            &instructions,
            &memory,
            &mcp_registry,
            &hooks,
            true,
            &mut cost_tracker,
            &cancel,
            &task_registry,
            None,
            None,
            fake_child_executor::<io::Sink>,
            &mut event_error,
            None,
        )
        .expect("subagent tool");

        assert_eq!(result.status, tool_types::ToolStatus::Completed);
        assert!(
            result
                .output
                .as_deref()
                .unwrap_or_default()
                .contains("injected child result")
        );
    }

    #[test]
    fn sync_subagent_child_executor_receives_scoped_permission_handler() {
        let cwd = tempfile::tempdir().expect("temp cwd");
        let config = config(SubagentConfig::default());
        let mut events = EventFactory::new("subagent-permission-bridge".to_string());
        let mut sink = EventSink::new(Vec::new(), OutputFormat::Jsonl);
        let request = tool_types::ToolRequest {
            raw_arguments: Some(
                serde_json::json!({"mode": "sync",
                    "description": "inspect bridge",
                    "prompt": "child-permission-request"
                })
                .to_string(),
            ),
            ..subagent_request("permission-bridge")
        };
        let instructions = ProjectInstructions::default();
        let memory = MemoryBlock::default();
        let mcp_registry = McpRegistry::default();
        let hooks = HookRunner::default();
        let mut cost_tracker = CostTracker::new(None);
        let cancel = CancelToken::new();
        let task_registry = TaskRegistry::new("subagent-permission-bridge".to_string());
        let mut event_error = None;
        let captured = Arc::new(Mutex::new(Vec::new()));
        let permission_handler: Arc<dyn RuntimePermissionRequestHandler + Send + Sync> =
            Arc::new(CapturingPermissionHandler {
                requests: Arc::clone(&captured),
            });
        let activity_ingress = Arc::new(CapturingActivityIngress::default());

        let (result, _receipt) = super::execute_subagent_tool_with_activity_ingress(
            None,
            &config,
            cwd.path(),
            &mut events,
            &mut sink,
            &request,
            0,
            &instructions,
            &memory,
            &mcp_registry,
            &hooks,
            true,
            &mut cost_tracker,
            &cancel,
            &task_registry,
            None,
            None,
            child_executor_observes_permission_handler::<io::Sink>,
            Some(permission_handler),
            Some(activity_ingress.clone()),
            None,
            &mut event_error,
            None,
            None,
        )
        .expect("subagent permission bridge");

        assert_eq!(result.status, tool_types::ToolStatus::Completed);
        let requests = captured.lock().unwrap();
        assert_eq!(requests.len(), 1);
        assert!(matches!(
            requests[0].context,
            RuntimePermissionContext::Child { .. }
        ));
        assert!(!activity_ingress.events.lock().unwrap().is_empty());
    }

    #[test]
    fn threaded_sync_subagent_without_surface_ingress_uses_legacy_observer_path() {
        let cwd = tempfile::tempdir().expect("temp cwd");
        let config = config_in(cwd.path(), SubagentConfig::default());
        let mut events = EventFactory::new("threaded-sync-missing-ingress".to_string());
        let mut sink = EventSink::new(Vec::new(), OutputFormat::Jsonl);
        let request = subagent_request("threaded-sync-missing-ingress");
        let instructions = ProjectInstructions::default();
        let memory = MemoryBlock::default();
        let mcp_registry = McpRegistry::default();
        let hooks = HookRunner::default();
        let mut cost_tracker = CostTracker::new(None);
        let cancel = CancelToken::new();
        let task_registry = TaskRegistry::new("threaded-sync-missing-ingress".to_string());
        let host = crate::runtime_host::RuntimeHost::start().expect("start runtime host");
        let controller = Arc::new(crate::agent_controller::AgentController::new(
            host.handle(),
            "threaded-sync-missing-ingress".to_string(),
            "threaded-sync-missing-ingress".to_string(),
            0,
        ));
        let mut event_error = None;

        let (result, _receipt) = super::execute_subagent_tool_with_activity_ingress(
            None,
            &config,
            cwd.path(),
            &mut events,
            &mut sink,
            &request,
            0,
            &instructions,
            &memory,
            &mcp_registry,
            &hooks,
            false,
            &mut cost_tracker,
            &cancel,
            &task_registry,
            None,
            None,
            fake_child_executor::<io::Sink>,
            None,
            None,
            Some(controller),
            &mut event_error,
            None,
            None,
        )
        .expect("threaded sync launch result");

        assert_eq!(result.status, tool_types::ToolStatus::Completed);
        assert!(result.error.is_none());
        // Every launch is a task in the tree even on the legacy observer path:
        // the submitted record is adopted, marked running, and settled, so it
        // neither leaks a queue position nor hides its execution lease.
        let tasks = task_registry.list();
        assert_eq!(tasks.len(), 1, "one child, one task record");
        assert_eq!(
            tasks[0].status,
            orca_core::task_types::TaskStatus::Completed
        );
        host.shutdown().expect("shutdown runtime host");
    }

    #[test]
    fn hosted_async_subagent_uses_the_controller_when_no_parent_fence_exists() {
        let cwd = tempfile::tempdir().expect("temp cwd");
        let config = config_in(cwd.path(), SubagentConfig::default());
        let mut events = EventFactory::new("hosted-async-durable-route".to_string());
        let mut sink = EventSink::new(Vec::new(), OutputFormat::Jsonl);
        let request = tool_types::ToolRequest {
            raw_arguments: Some(
                serde_json::json!({
                    "description": "inspect later",
                    "prompt": "inspect later",
                    "mode": "async"
                })
                .to_string(),
            ),
            ..subagent_request("hosted-async-durable-route")
        };
        let instructions = ProjectInstructions::default();
        let memory = MemoryBlock::default();
        let mcp_registry = McpRegistry::default();
        let hooks = HookRunner::default();
        let mut cost_tracker = CostTracker::new(None);
        let cancel = CancelToken::new();
        let task_registry = TaskRegistry::new("hosted-async-durable-route".to_string());
        let host = crate::runtime_host::RuntimeHost::start().expect("start runtime host");
        let controller = Arc::new(crate::agent_controller::AgentController::new(
            host.handle(),
            "hosted-async-durable-route".to_string(),
            "hosted-async-durable-route".to_string(),
            0,
        ));
        let mut event_error = None;

        let (result, _receipt) = super::execute_subagent_tool_with_activity_ingress(
            None,
            &config,
            cwd.path(),
            &mut events,
            &mut sink,
            &request,
            0,
            &instructions,
            &memory,
            &mcp_registry,
            &hooks,
            false,
            &mut cost_tracker,
            &cancel,
            &task_registry,
            None,
            None,
            fake_child_executor::<io::Sink>,
            None,
            None,
            Some(controller),
            &mut event_error,
            None,
            None,
        )
        .expect("hosted async route result");

        assert_eq!(result.status, tool_types::ToolStatus::Running);
        let handle: serde_json::Value =
            serde_json::from_str(result.output.as_deref().unwrap()).unwrap();
        let id = handle["task_id"].as_str().expect("submission handle");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            let task = task_registry.get(id).expect("accepted task");
            if !matches!(
                task.status,
                orca_core::task_types::TaskStatus::Queued
                    | orca_core::task_types::TaskStatus::Running
            ) {
                assert_eq!(
                    task.status,
                    orca_core::task_types::TaskStatus::Completed,
                    "{:?}",
                    task.error
                );
                assert!(task.subagent_child_thread_id.is_some());
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "background child did not finish"
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        host.shutdown().expect("shutdown runtime host");
    }

    #[test]
    fn threaded_sync_launch_failure_finishes_the_canonical_registry_task() {
        let cwd = tempfile::tempdir().expect("temp cwd");
        let mut subagents = SubagentConfig::default();
        subagents.max_depth = 1;
        let config = config_in(cwd.path(), subagents);
        let mut events = EventFactory::new("threaded-sync-launch-failure".to_string());
        let mut sink = EventSink::new(Vec::new(), OutputFormat::Jsonl);
        let request = subagent_request("threaded-sync-launch-failure");
        let instructions = ProjectInstructions::default();
        let memory = MemoryBlock::default();
        let mcp_registry = McpRegistry::default();
        let hooks = HookRunner::default();
        let mut cost_tracker = CostTracker::new(None);
        let cancel = CancelToken::new();
        let task_registry = TaskRegistry::new("threaded-sync-launch-failure".to_string());
        let host = crate::runtime_host::RuntimeHost::start().expect("start runtime host");
        let controller = Arc::new(crate::agent_controller::AgentController::new(
            host.handle(),
            "threaded-sync-launch-failure".to_string(),
            "threaded-sync-launch-failure".to_string(),
            1,
        ));
        let activity_ingress = Arc::new(CapturingActivityIngress::default());
        let mut event_error = None;

        let (result, _receipt) = super::execute_subagent_tool_with_activity_ingress(
            None,
            &config,
            cwd.path(),
            &mut events,
            &mut sink,
            &request,
            0,
            &instructions,
            &memory,
            &mcp_registry,
            &hooks,
            false,
            &mut cost_tracker,
            &cancel,
            &task_registry,
            None,
            None,
            fake_child_executor::<io::Sink>,
            None,
            Some(activity_ingress.clone()),
            Some(controller),
            &mut event_error,
            None,
            None,
        )
        .expect("threaded sync launch failure result");

        assert_eq!(result.status, tool_types::ToolStatus::Failed);
        let tasks = task_registry.list();
        assert_eq!(tasks.len(), 1);
        assert_eq!(tasks[0].status, orca_core::task_types::TaskStatus::Failed);
        let activity = activity_ingress.events.lock().expect("surface activity");
        assert!(matches!(
            activity.first().map(|event| &event.payload),
            Some(crate::child_agent_types::SubagentActivityPayload::Started { .. })
        ));
        assert!(matches!(
            activity.last().map(|event| &event.payload),
            Some(
                crate::child_agent_types::SubagentActivityPayload::Completed {
                    status: crate::runtime_surface::SurfaceSubagentTerminalStatus::Failed,
                    ..
                }
            )
        ));
        host.shutdown().expect("shutdown runtime host");
    }

    #[test]
    fn threaded_sync_registry_stop_interrupts_the_hosted_child() {
        let cwd = tempfile::tempdir().expect("temp cwd");
        let cwd_path = cwd.path().to_path_buf();
        let config = config_in(cwd.path(), SubagentConfig::default());
        let request = tool_types::ToolRequest {
            raw_arguments: Some(
                serde_json::json!({"mode": "sync",
                    "description": "wait until stopped",
                    "prompt": "mock_stream_delay_ms 30000"
                })
                .to_string(),
            ),
            ..subagent_request("threaded-sync-registry-stop")
        };
        let task_registry = TaskRegistry::new("threaded-sync-registry-stop".to_string());
        let worker_registry = task_registry.clone();
        let host = crate::runtime_host::RuntimeHost::start().expect("start runtime host");
        let controller = Arc::new(crate::agent_controller::AgentController::new(
            host.handle(),
            "threaded-sync-registry-stop".to_string(),
            "threaded-sync-registry-stop".to_string(),
            0,
        ));
        let activity_ingress = Arc::new(CapturingActivityIngress::default());
        let observed_activity = activity_ingress.clone();
        let parent_cancel = CancelToken::new();
        let cleanup_cancel = parent_cancel.clone();
        let (result_tx, result_rx) = mpsc::channel();

        let worker = thread::spawn(move || {
            let mut events = EventFactory::new("threaded-sync-registry-stop".to_string());
            let mut sink = EventSink::new(Vec::new(), OutputFormat::Jsonl);
            let instructions = ProjectInstructions::default();
            let memory = MemoryBlock::default();
            let mcp_registry = McpRegistry::default();
            let hooks = HookRunner::default();
            let mut cost_tracker = CostTracker::new(None);
            let mut event_error = None;
            let result = super::execute_subagent_tool_with_activity_ingress(
                None,
                &config,
                &cwd_path,
                &mut events,
                &mut sink,
                &request,
                0,
                &instructions,
                &memory,
                &mcp_registry,
                &hooks,
                false,
                &mut cost_tracker,
                &parent_cancel,
                &worker_registry,
                None,
                None,
                fake_child_executor::<io::Sink>,
                None,
                Some(activity_ingress),
                Some(controller),
                &mut event_error,
                None,
                None,
            )
            .expect("threaded sync stop result")
            .0;
            let _ = result_tx.send(result);
        });

        let deadline = Instant::now() + Duration::from_secs(5);
        let task_id = loop {
            if let Some(task) = task_registry.list().into_iter().next()
                && task.status == orca_core::task_types::TaskStatus::Running
                && observed_activity
                    .events
                    .lock()
                    .expect("surface activity")
                    .iter()
                    .any(|event| {
                        matches!(
                            event.payload,
                            crate::child_agent_types::SubagentActivityPayload::ChildThreadBound { .. }
                        )
                    })
            {
                break task.id;
            }
            assert!(
                Instant::now() < deadline,
                "threaded child never reached running"
            );
            thread::sleep(Duration::from_millis(10));
        };
        task_registry
            .request_stop(&task_id)
            .expect("request registry stop");

        let (stopped_by_registry, result) = match result_rx.recv_timeout(Duration::from_secs(2)) {
            Ok(result) => (true, result),
            Err(mpsc::RecvTimeoutError::Timeout) => {
                cleanup_cancel.cancel();
                (
                    false,
                    result_rx
                        .recv_timeout(Duration::from_secs(5))
                        .expect("parent cancellation must clean up delayed child"),
                )
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                panic!("threaded child result channel disconnected")
            }
        };
        worker.join().expect("join threaded child caller");
        host.shutdown().expect("shutdown runtime host");

        assert!(
            stopped_by_registry,
            "request_stop(task_id) did not interrupt the hosted child"
        );
        assert_eq!(result.status, tool_types::ToolStatus::Cancelled);
        assert_eq!(
            task_registry.get(&task_id).expect("registry task").status,
            orca_core::task_types::TaskStatus::Stopped
        );
    }

    #[test]
    fn stopping_one_hosted_sibling_does_not_cancel_the_other_or_the_parent() {
        let cwd = tempfile::tempdir().expect("temp cwd");
        let release_marker = cwd.path().join("release-sibling");
        let mut subagents = SubagentConfig::default();
        subagents.limits.max_running = 2;
        let config = config_in(cwd.path(), subagents);
        let requests = vec![
            hosted_request(
                "stop-one",
                "stop only this child",
                "mock_stream_delay_ms 10000",
            ),
            hosted_request(
                "finish-one",
                "finish sibling",
                &format!("mock_stream_release_marker {}", release_marker.display()),
            ),
        ];
        let task_registry = TaskRegistry::new("hosted-independent-cancel".to_string());
        let worker_registry = task_registry.clone();
        let host = crate::runtime_host::RuntimeHost::start().expect("start runtime host");
        let controller = Arc::new(crate::agent_controller::AgentController::new(
            host.handle(),
            "hosted-independent-cancel".to_string(),
            "hosted-independent-cancel".to_string(),
            0,
        ));
        let activity_ingress = Arc::new(CapturingActivityIngress::default());
        let parent_cancel = CancelToken::new();
        let worker_cancel = parent_cancel.clone();
        let cwd_path = cwd.path().to_path_buf();
        let (result_tx, result_rx) = mpsc::channel();

        let worker = thread::spawn(move || {
            let result = execute_hosted_batch_for_test(
                config,
                cwd_path,
                requests,
                worker_cancel,
                worker_registry,
                activity_ingress,
                controller,
            );
            let _ = result_tx.send(result);
        });

        let deadline = Instant::now() + Duration::from_secs(5);
        let stopped_task_id = loop {
            let tasks = task_registry.list();
            if tasks.len() == 2
                && tasks
                    .iter()
                    .all(|task| task.status == orca_core::task_types::TaskStatus::Running)
            {
                break tasks
                    .iter()
                    .find(|task| task.description == "stop only this child")
                    .expect("stopped sibling task")
                    .id
                    .clone();
            }
            assert!(Instant::now() < deadline, "siblings never reached running");
            thread::sleep(Duration::from_millis(10));
        };
        task_registry
            .request_stop(&stopped_task_id)
            .expect("stop one sibling");
        thread::sleep(Duration::from_millis(100));
        std::fs::write(&release_marker, "release\n").expect("release sibling");

        let execution = match result_rx.recv_timeout(Duration::from_secs(5)) {
            Ok(execution) => execution,
            Err(error) => {
                parent_cancel.cancel();
                panic!("hosted sibling batch did not finish: {error}");
            }
        };
        worker.join().expect("join hosted batch");
        host.shutdown().expect("shutdown runtime host");

        assert!(!parent_cancel.is_cancelled());
        assert_eq!(execution.results[0].0, RunStatus::Cancelled);
        assert_eq!(
            execution.results[0].1.status,
            tool_types::ToolStatus::Cancelled
        );
        assert_eq!(execution.results[1].0, RunStatus::Success);
        assert_eq!(
            execution.results[1].1.status,
            tool_types::ToolStatus::Completed
        );
    }

    /// A cancelled batch still answers for every child it accepted.
    ///
    /// The children that never got a lease must come back as not started, not
    /// as a missing result, and their records must be closed instead of
    /// keeping a queue position after the turn is gone.
    #[test]
    fn a_cancelled_batch_reports_queued_children_as_not_started() {
        let cwd = tempfile::tempdir().expect("temp cwd");
        let mut subagents = SubagentConfig::default();
        subagents.limits.max_running = 1;
        subagents.limits.max_queued = 8;
        let config = config_in(cwd.path(), subagents);
        let requests = (0..3)
            .map(|index| {
                hosted_request(
                    &format!("blocked-{index}"),
                    &format!("blocked child {index}"),
                    "mock_stream_delay_ms 10000",
                )
            })
            .collect::<Vec<_>>();
        let task_registry = TaskRegistry::new("hosted-batch-cancel".to_string());
        let worker_registry = task_registry.clone();
        let host = crate::runtime_host::RuntimeHost::start().expect("start runtime host");
        let controller = Arc::new(crate::agent_controller::AgentController::new(
            host.handle(),
            "hosted-batch-cancel".to_string(),
            "hosted-batch-cancel".to_string(),
            0,
        ));
        let activity_ingress = Arc::new(CapturingActivityIngress::default());
        let parent_cancel = CancelToken::new();
        let worker_cancel = parent_cancel.clone();
        let cwd_path = cwd.path().to_path_buf();
        let (result_tx, result_rx) = mpsc::channel();

        let worker = thread::spawn(move || {
            let result = execute_hosted_batch_for_test(
                config,
                cwd_path,
                requests,
                worker_cancel,
                worker_registry,
                activity_ingress,
                controller,
            );
            let _ = result_tx.send(result);
        });

        let deadline = Instant::now() + Duration::from_secs(10);
        while task_registry.list().len() < 3 || task_registry.active_subagent_lease_count() != 1 {
            assert!(
                Instant::now() < deadline,
                "the batch never reached one running child: {:?}",
                task_registry.list()
            );
            thread::sleep(Duration::from_millis(10));
        }
        parent_cancel.cancel();

        let execution = match result_rx.recv_timeout(Duration::from_secs(10)) {
            Ok(execution) => execution,
            Err(error) => panic!("cancelled batch did not finish: {error}"),
        };
        worker.join().expect("join hosted batch");
        host.shutdown().expect("shutdown runtime host");

        assert_eq!(execution.results.len(), 3, "every child answers");
        assert!(
            execution
                .results
                .iter()
                .all(|(status, _)| *status == RunStatus::Cancelled),
            "a cancelled turn cancels the children it accepted: {:?}",
            execution
                .results
                .iter()
                .map(|(status, result)| (status.clone(), result.status.clone()))
                .collect::<Vec<_>>()
        );
        let statuses = task_registry
            .list()
            .into_iter()
            .map(|task| task.status)
            .collect::<Vec<_>>();
        assert!(
            statuses
                .iter()
                .all(|status| !orca_core::task_types::TaskStatus::is_active(*status)),
            "no child is left live after the batch: {statuses:?}"
        );
        assert_eq!(task_registry.active_subagent_lease_count(), 0);
    }

    /// A synchronous batch is one caller, not one pool.
    ///
    /// The children compete for the same leases as everything else: past the
    /// limit they are accepted and recorded as waiting, no worker is spawned
    /// for them, and each freed lease admits exactly one more.
    #[test]
    fn a_sync_batch_beyond_the_running_limit_queues_children_until_a_lease_frees() {
        let cwd = tempfile::tempdir().expect("temp cwd");
        let mut subagents = SubagentConfig::default();
        subagents.limits.max_running = 2;
        subagents.limits.max_queued = 16;
        let config = config_in(cwd.path(), subagents);
        let markers = (0..4)
            .map(|index| cwd.path().join(format!("release-{index}")))
            .collect::<Vec<_>>();
        let requests = (0..4)
            .map(|index| {
                hosted_request(
                    &format!("queued-{index}"),
                    &format!("queued child {index}"),
                    &format!("mock_stream_release_marker {}", markers[index].display()),
                )
            })
            .collect::<Vec<_>>();
        let task_registry = TaskRegistry::new("hosted-batch-queue".to_string());
        let worker_registry = task_registry.clone();
        let host = crate::runtime_host::RuntimeHost::start().expect("start runtime host");
        let controller = Arc::new(crate::agent_controller::AgentController::new(
            host.handle(),
            "hosted-batch-queue".to_string(),
            "hosted-batch-queue".to_string(),
            0,
        ));
        let activity_ingress = Arc::new(CapturingActivityIngress::default());
        let parent_cancel = CancelToken::new();
        let worker_cancel = parent_cancel.clone();
        let cwd_path = cwd.path().to_path_buf();
        let (result_tx, result_rx) = mpsc::channel();

        let worker = thread::spawn(move || {
            let result = execute_hosted_batch_for_test(
                config,
                cwd_path,
                requests,
                worker_cancel,
                worker_registry,
                activity_ingress,
                controller,
            );
            let _ = result_tx.send(result);
        });

        let statuses = |registry: &TaskRegistry| {
            registry
                .list()
                .into_iter()
                .map(|task| task.status)
                .collect::<Vec<_>>()
        };
        let running = |registry: &TaskRegistry| {
            statuses(registry)
                .into_iter()
                .filter(|status| *status == orca_core::task_types::TaskStatus::Running)
                .count()
        };
        let completed = |registry: &TaskRegistry| {
            statuses(registry)
                .into_iter()
                .filter(|status| *status == orca_core::task_types::TaskStatus::Completed)
                .count()
        };
        let wait_until = |condition: &dyn Fn() -> bool, what: &str| {
            let deadline = Instant::now() + Duration::from_secs(10);
            while !condition() {
                assert!(Instant::now() < deadline, "timed out waiting for {what}");
                thread::sleep(Duration::from_millis(10));
            }
        };

        // Two children hold the two leases; the other two are accepted and
        // waiting, with nothing started for them.
        wait_until(
            &|| running(&task_registry) == 2 && task_registry.list().len() == 4,
            "two running children and two accepted ones",
        );
        let queued = task_registry
            .list()
            .into_iter()
            .filter(|task| task.status == orca_core::task_types::TaskStatus::Queued)
            .collect::<Vec<_>>();
        assert_eq!(queued.len(), 2, "the rest wait instead of failing");
        for task in &queued {
            let record = task_registry.get(&task.id).expect("record");
            assert_eq!(
                record.wait_reason,
                Some(crate::task_view::WaitReason::ExecutionCapacity),
                "a queued child says why it waits"
            );
            assert!(
                record.started_at_ms.is_none(),
                "queued work must not have started: {record:?}"
            );
        }
        assert_eq!(
            task_registry.active_subagent_lease_count(),
            2,
            "accepted work that has not started holds no lease"
        );

        // Each released child returns exactly one lease to the queue.
        for (index, marker) in markers.iter().enumerate() {
            std::fs::write(marker, "release\n").expect("release child");
            let settled = index + 1;
            wait_until(
                &|| completed(&task_registry) >= settled,
                "a released child to finish",
            );
            assert!(
                task_registry.active_subagent_lease_count() <= 2,
                "the batch never exceeds the scope's running limit"
            );
        }

        let execution = match result_rx.recv_timeout(Duration::from_secs(10)) {
            Ok(execution) => execution,
            Err(error) => {
                parent_cancel.cancel();
                panic!("queued batch did not finish: {error}");
            }
        };
        worker.join().expect("join hosted batch");
        host.shutdown().expect("shutdown runtime host");

        assert!(
            execution
                .results
                .iter()
                .all(|(status, _)| *status == RunStatus::Success),
            "every accepted child eventually ran: {:?}",
            execution
                .results
                .iter()
                .map(|(status, result)| (status.clone(), result.status.clone()))
                .collect::<Vec<_>>()
        );
        assert_eq!(completed(&task_registry), 4);
        assert_eq!(task_registry.active_subagent_lease_count(), 0);
    }

    #[test]
    fn parent_cancellation_propagates_to_every_hosted_child() {
        let cwd = tempfile::tempdir().expect("temp cwd");
        let mut subagents = SubagentConfig::default();
        subagents.limits.max_running = 2;
        let config = config_in(cwd.path(), subagents);
        let requests = vec![
            hosted_request("cancel-a", "cancel child a", "mock_stream_delay_ms 10000"),
            hosted_request("cancel-b", "cancel child b", "mock_stream_delay_ms 10000"),
        ];
        let task_registry = TaskRegistry::new("hosted-parent-cancel".to_string());
        let worker_registry = task_registry.clone();
        let host = crate::runtime_host::RuntimeHost::start().expect("start runtime host");
        let controller = Arc::new(crate::agent_controller::AgentController::new(
            host.handle(),
            "hosted-parent-cancel".to_string(),
            "hosted-parent-cancel".to_string(),
            0,
        ));
        let activity_ingress = Arc::new(CapturingActivityIngress::default());
        let parent_cancel = CancelToken::new();
        let worker_cancel = parent_cancel.clone();
        let cwd_path = cwd.path().to_path_buf();
        let (result_tx, result_rx) = mpsc::channel();

        let worker = thread::spawn(move || {
            let result = execute_hosted_batch_for_test(
                config,
                cwd_path,
                requests,
                worker_cancel,
                worker_registry,
                activity_ingress,
                controller,
            );
            let _ = result_tx.send(result);
        });

        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let tasks = task_registry.list();
            if tasks.len() == 2
                && tasks
                    .iter()
                    .all(|task| task.status == orca_core::task_types::TaskStatus::Running)
            {
                break;
            }
            assert!(Instant::now() < deadline, "children never reached running");
            thread::sleep(Duration::from_millis(10));
        }
        parent_cancel.cancel();

        let execution = result_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("parent cancellation must settle every child");
        worker.join().expect("join hosted batch");
        host.shutdown().expect("shutdown runtime host");

        assert!(execution.results.iter().all(|(status, result)| {
            *status == RunStatus::Cancelled && result.status == tool_types::ToolStatus::Cancelled
        }));
    }

    #[test]
    fn hosted_sync_schema_request_uses_the_observable_runtime_route() {
        let cwd = tempfile::tempdir().expect("temp cwd");
        let config = config_in(cwd.path(), SubagentConfig::default());
        let mut events = EventFactory::new("hosted-schema-route".to_string());
        let mut sink = EventSink::new(Vec::new(), OutputFormat::Jsonl);
        let request = tool_types::ToolRequest {
            raw_arguments: Some(
                serde_json::json!({"mode": "sync",
                    "description": "schema child",
                    "prompt": "mock_silent_final",
                    "schema": { "type": "number" }
                })
                .to_string(),
            ),
            ..subagent_request("hosted-schema-route")
        };
        let instructions = ProjectInstructions::default();
        let memory = MemoryBlock::default();
        let mcp_registry = McpRegistry::default();
        let hooks = HookRunner::default();
        let mut cost_tracker = CostTracker::new(None);
        let cancel = CancelToken::new();
        let task_registry = TaskRegistry::new("hosted-schema-route".to_string());
        let host = crate::runtime_host::RuntimeHost::start().expect("start runtime host");
        let controller = Arc::new(crate::agent_controller::AgentController::new(
            host.handle(),
            "hosted-schema-route".to_string(),
            "hosted-schema-route".to_string(),
            0,
        ));
        let activity_ingress = Arc::new(CapturingActivityIngress::default());
        let mut event_error = None;

        let (result, _receipt) = super::execute_subagent_tool_with_activity_ingress(
            None,
            &config,
            cwd.path(),
            &mut events,
            &mut sink,
            &request,
            0,
            &instructions,
            &memory,
            &mcp_registry,
            &hooks,
            false,
            &mut cost_tracker,
            &cancel,
            &task_registry,
            None,
            None,
            unexpected_child_executor::<io::Sink>,
            None,
            Some(activity_ingress.clone()),
            Some(controller),
            &mut event_error,
            None,
            None,
        )
        .expect("hosted schema result");
        host.shutdown().expect("shutdown runtime host");

        assert_eq!(result.status, tool_types::ToolStatus::Failed);
        assert_eq!(
            result.terminal().started,
            tool_types::ToolInvocationStarted::Yes
        );
        let activity = activity_ingress.events.lock().unwrap();
        assert!(activity.iter().any(|event| {
            matches!(
                event.payload,
                SubagentActivityPayload::ChildThreadBound { .. }
            )
        }));
        assert_eq!(
            activity
                .iter()
                .filter_map(|event| match event.payload {
                    SubagentActivityPayload::Completed { ref status, .. } => Some(status),
                    _ => None,
                })
                .collect::<Vec<_>>(),
            vec![&crate::runtime_surface::SurfaceSubagentTerminalStatus::Failed]
        );
        assert_eq!(
            task_registry.list()[0].status,
            orca_core::task_types::TaskStatus::Failed
        );
    }

    #[test]
    fn invalid_hosted_resume_is_rejected_before_admission() {
        let cwd = tempfile::tempdir().expect("temp cwd");
        let config = config_in(cwd.path(), SubagentConfig::default());
        let mut events = EventFactory::new("hosted-resume-rejection".to_string());
        let mut sink = EventSink::new(Vec::new(), OutputFormat::Jsonl);
        let request = tool_types::ToolRequest {
            raw_arguments: Some(
                serde_json::json!({"mode": "sync",
                    "description": "resume child",
                    "prompt": "mock_silent_final",
                    "resume_from": "missing-continuation"
                })
                .to_string(),
            ),
            ..subagent_request("hosted-resume-rejection")
        };
        let instructions = ProjectInstructions::default();
        let memory = MemoryBlock::default();
        let mcp_registry = McpRegistry::default();
        let hooks = HookRunner::default();
        let mut cost_tracker = CostTracker::new(None);
        let cancel = CancelToken::new();
        let task_registry = TaskRegistry::new("hosted-resume-rejection".to_string());
        let host = crate::runtime_host::RuntimeHost::start().expect("start runtime host");
        let controller = Arc::new(crate::agent_controller::AgentController::new(
            host.handle(),
            "hosted-resume-rejection".to_string(),
            "hosted-resume-rejection".to_string(),
            0,
        ));
        let activity_ingress = Arc::new(CapturingActivityIngress::default());
        let mut event_error = None;

        let (result, _receipt) = super::execute_subagent_tool_with_activity_ingress(
            None,
            &config,
            cwd.path(),
            &mut events,
            &mut sink,
            &request,
            0,
            &instructions,
            &memory,
            &mcp_registry,
            &hooks,
            false,
            &mut cost_tracker,
            &cancel,
            &task_registry,
            None,
            None,
            unexpected_child_executor::<io::Sink>,
            None,
            Some(activity_ingress.clone()),
            Some(controller),
            &mut event_error,
            None,
            None,
        )
        .expect("hosted resume rejection");
        host.shutdown().expect("shutdown runtime host");

        assert_eq!(result.status, tool_types::ToolStatus::Failed);
        assert_eq!(
            result.terminal().started,
            tool_types::ToolInvocationStarted::No
        );
        assert!(result.error.as_deref().is_some_and(|error| {
            error.contains("failed to validate child continuation before admission")
        }));
        let tasks = task_registry.list();
        assert!(
            tasks.is_empty(),
            "invalid continuation must never be accepted: {tasks:?}"
        );
        assert!(task_registry.active_subagent_lease_count() == 0);
        assert!(activity_ingress.events.lock().unwrap().is_empty());
    }

    #[test]
    fn hosted_surface_terminal_observes_committed_continuation_terminal() {
        let cwd = tempfile::tempdir().expect("temp cwd");
        let config = config(SubagentConfig::default());
        let mut events = EventFactory::new("hosted-terminal-order".to_string());
        let mut sink = EventSink::new(Vec::new(), OutputFormat::Jsonl);
        let request = hosted_request(
            "hosted-terminal-order",
            "ordered terminal child",
            "mock_silent_final",
        );
        let instructions = ProjectInstructions::default();
        let memory = MemoryBlock::default();
        let mcp_registry = McpRegistry::default();
        let hooks = HookRunner::default();
        let mut cost_tracker = CostTracker::new(None);
        let cancel = CancelToken::new();
        let task_registry = TaskRegistry::new("hosted-terminal-order".to_string());
        let activity_ingress = Arc::new(ContinuationCheckingActivityIngress::new(
            task_registry.clone(),
        ));
        let mut event_error = None;

        let (result, _receipt) = super::execute_subagent_tool_with_activity_ingress(
            None,
            &config,
            cwd.path(),
            &mut events,
            &mut sink,
            &request,
            0,
            &instructions,
            &memory,
            &mcp_registry,
            &hooks,
            false,
            &mut cost_tracker,
            &cancel,
            &task_registry,
            None,
            None,
            silent_child_executor::<io::Sink>,
            None,
            Some(activity_ingress.clone()),
            None,
            &mut event_error,
            None,
            None,
        )
        .expect("ordered terminal result");
        assert_eq!(result.status, tool_types::ToolStatus::Completed);
        assert_eq!(
            activity_ingress
                .terminal_continuation_statuses
                .lock()
                .unwrap()
                .as_slice(),
            &[Some(ContinuationStatus::Completed)]
        );
        assert_eq!(
            activity_ingress
                .events
                .lock()
                .unwrap()
                .iter()
                .filter(|event| {
                    matches!(event.payload, SubagentActivityPayload::Completed { .. })
                })
                .count(),
            1
        );
    }

    #[test]
    fn hosted_terminal_commit_failure_returns_indeterminate_result() {
        let cwd = tempfile::tempdir().expect("temp cwd");
        let config = config_in(cwd.path(), SubagentConfig::default());
        let mut events = EventFactory::new("hosted-terminal-failure".to_string());
        let mut sink = EventSink::new(Vec::new(), OutputFormat::Jsonl);
        let request = hosted_request(
            "hosted-terminal-failure",
            "terminal failure child",
            "mock_silent_final",
        );
        let instructions = ProjectInstructions::default();
        let memory = MemoryBlock::default();
        let mcp_registry = McpRegistry::default();
        let hooks = HookRunner::default();
        let mut cost_tracker = CostTracker::new(None);
        let cancel = CancelToken::new();
        let task_registry = TaskRegistry::new("hosted-terminal-failure".to_string());
        let host = crate::runtime_host::RuntimeHost::start().expect("start runtime host");
        let controller = Arc::new(crate::agent_controller::AgentController::new(
            host.handle(),
            "hosted-terminal-failure".to_string(),
            "hosted-terminal-failure".to_string(),
            0,
        ));
        let activity_ingress = Arc::new(FailingTerminalActivityIngress::default());
        let mut event_error = None;

        let (result, _receipt) = super::execute_subagent_tool_with_activity_ingress(
            None,
            &config,
            cwd.path(),
            &mut events,
            &mut sink,
            &request,
            0,
            &instructions,
            &memory,
            &mcp_registry,
            &hooks,
            false,
            &mut cost_tracker,
            &cancel,
            &task_registry,
            None,
            None,
            unexpected_child_executor::<io::Sink>,
            None,
            Some(activity_ingress.clone()),
            Some(controller),
            &mut event_error,
            None,
            None,
        )
        .expect("hosted terminal failure result");
        host.shutdown().expect("shutdown runtime host");

        assert_eq!(result.status, tool_types::ToolStatus::Indeterminate);
        assert!(result.error.as_deref().is_some_and(|error| {
            error.contains("surface terminal commit failed")
                && error.contains("Inspect external state before retrying")
        }));
        assert_eq!(
            activity_ingress
                .events
                .lock()
                .unwrap()
                .iter()
                .filter(|event| matches!(event.payload, SubagentActivityPayload::Completed { .. }))
                .count(),
            0
        );
    }

    #[test]
    fn hosted_child_thread_binding_uses_the_canonical_task_identity() {
        let cwd = tempfile::tempdir().expect("temp cwd");
        let config = config_in(cwd.path(), SubagentConfig::default());
        let mut events = EventFactory::new("hosted-canonical-binding".to_string());
        let mut sink = EventSink::new(Vec::new(), OutputFormat::Jsonl);
        let request = hosted_request(
            "tool-call-is-not-task-id",
            "canonical binding child",
            "mock_silent_final",
        );
        let instructions = ProjectInstructions::default();
        let memory = MemoryBlock::default();
        let mcp_registry = McpRegistry::default();
        let hooks = HookRunner::default();
        let mut cost_tracker = CostTracker::new(None);
        let cancel = CancelToken::new();
        let task_registry = TaskRegistry::new("hosted-canonical-binding".to_string());
        let host = crate::runtime_host::RuntimeHost::start().expect("start runtime host");
        let host_handle = host.handle();
        let controller = Arc::new(crate::agent_controller::AgentController::new(
            host_handle.clone(),
            "hosted-canonical-binding".to_string(),
            "hosted-canonical-binding".to_string(),
            0,
        ));
        let activity_ingress = Arc::new(CapturingActivityIngress::default());
        let mut event_error = None;

        let (result, _receipt) = super::execute_subagent_tool_with_activity_ingress(
            None,
            &config,
            cwd.path(),
            &mut events,
            &mut sink,
            &request,
            0,
            &instructions,
            &memory,
            &mcp_registry,
            &hooks,
            false,
            &mut cost_tracker,
            &cancel,
            &task_registry,
            None,
            None,
            unexpected_child_executor::<io::Sink>,
            None,
            Some(activity_ingress.clone()),
            Some(controller),
            &mut event_error,
            None,
            None,
        )
        .expect("hosted canonical binding result");

        assert_eq!(result.status, tool_types::ToolStatus::Completed);
        let tasks = task_registry.list();
        assert_eq!(tasks.len(), 1);
        let canonical_task_id = tasks[0].id.as_str();
        assert_ne!(canonical_task_id, request.id);
        let activity = activity_ingress.events.lock().unwrap();
        assert!(activity.iter().all(|event| {
            event.task_id.as_str() == canonical_task_id
                && event.subagent_id.as_str() == canonical_task_id
        }));
        let child_thread_id = activity
            .iter()
            .find_map(|event| match &event.payload {
                SubagentActivityPayload::ChildThreadBound { thread_id } => {
                    Some(uuid::Uuid::from_bytes(*thread_id.as_bytes()).to_string())
                }
                _ => None,
            })
            .expect("typed child thread binding");
        drop(activity);
        let child = host_handle
            .resolve_live_thread(&child_thread_id)
            .expect("bound child thread remains live");
        assert_eq!(child.parent_thread_id(), Some("hosted-canonical-binding"));
        assert_eq!(
            child
                .snapshot()
                .expect("child transcript snapshot")
                .session_id(),
            Some(child_thread_id.as_str())
        );
        host.shutdown().expect("shutdown runtime host");
    }

    /// Runs one hosted Sync child through the subagent tool, as a parent
    /// turn does with this controller and config, and gives back the tool's
    /// result and the child's thread id as the launch bound it.
    fn launch_hosted_sync_child_with(
        controller: crate::agent_controller::AgentController,
        config: RunConfig,
        cwd: &std::path::Path,
        label: &str,
        prompt: &str,
    ) -> (tool_types::ToolResult, String) {
        let mut events = EventFactory::new(label.to_string());
        let mut sink = EventSink::new(Vec::new(), OutputFormat::Jsonl);
        let request = hosted_request(label, "delegated child", prompt);
        let instructions = ProjectInstructions::default();
        let memory = MemoryBlock::default();
        let mcp_registry = McpRegistry::default();
        let hooks = HookRunner::default();
        let mut cost_tracker = CostTracker::new(None);
        let cancel = CancelToken::new();
        let task_registry = TaskRegistry::new(label.to_string());
        let controller = Arc::new(controller);
        let activity_ingress = Arc::new(CapturingActivityIngress::default());
        let mut event_error = None;

        let (result, _receipt) = super::execute_subagent_tool_with_activity_ingress(
            None,
            &config,
            cwd,
            &mut events,
            &mut sink,
            &request,
            0,
            &instructions,
            &memory,
            &mcp_registry,
            &hooks,
            false,
            &mut cost_tracker,
            &cancel,
            &task_registry,
            None,
            None,
            unexpected_child_executor::<io::Sink>,
            None,
            Some(activity_ingress),
            Some(controller),
            &mut event_error,
            None,
            None,
        )
        .expect("hosted sync child result");
        assert!(event_error.is_none(), "{event_error:?}");
        // The child's thread shares this registry: a main-session record made
        // for its turn would be a second record here, never settled.
        let tasks = task_registry.list();
        assert_eq!(tasks.len(), 1, "one child, one task record: {tasks:?}");
        // What lets a person's stop reach it before its row names its thread.
        assert!(
            task_registry
                .get(&tasks[0].id)
                .expect("the child's record")
                .control
                .runs_on_its_own_thread()
        );
        let child_thread_id = tasks[0]
            .subagent_child_thread_id
            .clone()
            .expect("the launch bound the child's thread to its task");
        (result, child_thread_id)
    }

    /// What a view of the child reads: the child thread resolved from the
    /// host by its id, and a fresh attachment's snapshot of its surface, as
    /// the TUI's child bridge takes it.
    fn child_surface_snapshot(
        host: &crate::runtime_host::RuntimeHostHandle,
        child_thread_id: &str,
    ) -> Arc<crate::surface::SurfaceSnapshot> {
        let child = host
            .resolve_live_thread(child_thread_id)
            .expect("the child thread is live");
        match child
            .surface()
            .attach_fresh(crate::surface::FreshAttachRequest {
                request_id: crate::surface::SurfaceRequestId::new(),
                role: crate::surface::SurfaceAttachmentRole::Tui,
                requested_capabilities: std::collections::BTreeSet::from([
                    crate::surface::SurfaceCapability::ReadSnapshot,
                ]),
                interaction_capabilities: std::collections::BTreeSet::new(),
            }) {
            crate::surface::AttachResult::FreshAttached { attachment } => {
                attachment.baseline.snapshot
            }
            _ => panic!("a fresh attachment to the child's surface failed"),
        }
    }

    fn surface_operations(
        snapshot: &crate::surface::SurfaceSnapshot,
    ) -> Vec<&crate::surface::OperationRecord> {
        snapshot
            .foreground_operation
            .iter()
            .chain(&snapshot.queued_operations)
            .chain(&snapshot.operation_history)
            .collect()
    }

    fn surface_user_texts(snapshot: &crate::surface::SurfaceSnapshot) -> Vec<&str> {
        snapshot
            .items
            .iter()
            .filter_map(|item| match item {
                crate::surface::SurfaceItem::UserMessage {
                    input:
                        crate::surface::SurfaceUserInputState::Resolved {
                            fact: crate::surface::SurfaceResolvedInputFact::Replayable { input, .. },
                        },
                    ..
                } => Some(input.canonical_text.as_str()),
                _ => None,
            })
            .collect()
    }

    fn surface_assistant_texts(snapshot: &crate::surface::SurfaceSnapshot) -> Vec<&str> {
        snapshot
            .items
            .iter()
            .filter_map(|item| match item {
                crate::surface::SurfaceItem::AssistantMessage { text, .. } => Some(text.as_str()),
                _ => None,
            })
            .collect()
    }

    /// The record types of the session the child's thread recorded under
    /// `home`, in the order they were written.
    fn child_session_record_types(home: &std::path::Path, child_thread_id: &str) -> Vec<String> {
        let suffix = format!("-{child_thread_id}.jsonl");
        let mut directories = vec![home.join("sessions")];
        let mut session = None;
        while let Some(directory) = directories.pop() {
            for entry in std::fs::read_dir(&directory)
                .into_iter()
                .flatten()
                .flatten()
            {
                let path = entry.path();
                if path.is_dir() {
                    directories.push(path);
                } else if path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.ends_with(&suffix))
                {
                    session = Some(path);
                }
            }
        }
        let session = session.unwrap_or_else(|| {
            panic!(
                "the child {child_thread_id} recorded a session under {}",
                home.display()
            )
        });
        std::fs::read_to_string(&session)
            .expect("read the child's session")
            .lines()
            .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
            .filter_map(|record| record["type"].as_str().map(str::to_string))
            .collect()
    }

    /// Under a host that was not asked to keep its subagents, a delegated
    /// turn starts as it did before the child had a surface to go to: the
    /// child's surface has no operation and its session no surface commit.
    #[test]
    fn a_delegated_turn_of_a_host_that_did_not_ask_is_not_on_the_childs_surface() {
        let home = tempfile::tempdir().expect("temp home");
        let _home = crate::history::redirect_test_orca_home(home.path());
        let cwd = tempfile::tempdir().expect("temp cwd");
        let host = crate::runtime_host::RuntimeHost::start().expect("start runtime host");
        let host_handle = host.handle();
        let label = "delegated-turn-not-kept";
        let prompt = "mock_stream_delay_ms 1";
        let reply = "Mock slow stream started.Mock slow stream completed.";

        let (result, child_thread_id) = launch_hosted_sync_child_with(
            parent_controller(&host_handle, label, false),
            config_in(cwd.path(), SubagentConfig::default()),
            cwd.path(),
            label,
            prompt,
        );

        assert_eq!(
            result.status,
            tool_types::ToolStatus::Completed,
            "{:?}",
            result.error
        );
        assert_eq!(result.output.as_deref(), Some(reply));
        let snapshot = child_surface_snapshot(&host_handle, &child_thread_id);
        assert!(
            surface_operations(&snapshot).is_empty(),
            "the child's turn is not an operation of its surface: {:?}",
            surface_operations(&snapshot)
        );
        assert!(surface_user_texts(&snapshot).is_empty());
        host.shutdown().expect("shutdown runtime host");
        let records = child_session_record_types(home.path(), &child_thread_id);
        assert!(
            records
                .iter()
                .any(|record| record == "conversation.message"),
            "the child recorded its conversation: {records:?}"
        );
        assert!(
            !records
                .iter()
                .any(|record| record.starts_with("runtime.surface_commit")),
            "the child's session has no surface commit: {records:?}"
        );
    }

    /// Under a host that keeps its subagents, a delegated turn is an
    /// operation of the child's surface, so a view of the child reads the
    /// conversation the child had while and after it ran.
    #[test]
    fn a_delegated_turn_is_recorded_on_the_childs_surface() {
        let home = tempfile::tempdir().expect("temp home");
        let _home = crate::history::redirect_test_orca_home(home.path());
        let cwd = tempfile::tempdir().expect("temp cwd");
        let host = crate::runtime_host::RuntimeHost::start().expect("start runtime host");
        let host_handle = host.handle();
        let label = "delegated-turn-surface";
        // The mock answers this prompt with two text deltas.
        let prompt = "mock_stream_delay_ms 1";
        let reply = "Mock slow stream started.Mock slow stream completed.";

        let (result, child_thread_id) = launch_hosted_sync_child_with(
            parent_controller(&host_handle, label, true),
            config_in(cwd.path(), SubagentConfig::default()),
            cwd.path(),
            label,
            prompt,
        );

        assert_eq!(
            result.status,
            tool_types::ToolStatus::Completed,
            "{:?}",
            result.error
        );
        assert_eq!(result.output.as_deref(), Some(reply));
        let snapshot = child_surface_snapshot(&host_handle, &child_thread_id);
        let operations = surface_operations(&snapshot);
        assert_eq!(
            operations.len(),
            1,
            "the delegated turn is the child surface's one operation: {operations:?}"
        );
        let operation = operations[0];
        assert_eq!(
            operation.intent.kind,
            crate::surface::OperationKind::UserTurn
        );
        assert!(
            matches!(
                operation.terminal.as_ref().map(|record| &record.terminal),
                Some(crate::surface::OperationTerminal::Succeeded { .. })
            ),
            "the delegated turn ended on the child's surface: {:?}",
            operation.terminal
        );
        assert_eq!(surface_user_texts(&snapshot), vec![prompt]);
        assert_eq!(surface_assistant_texts(&snapshot), vec![reply]);
        host.shutdown().expect("shutdown runtime host");
        let records = child_session_record_types(home.path(), &child_thread_id);
        assert!(
            records
                .iter()
                .any(|record| record == "runtime.surface_commit.committed"),
            "the child's session has the commits of its surface: {records:?}"
        );
    }

    /// A kept child whose surface does not take the delegated turn still
    /// does its work: the turn starts raw, as it does under a host that does
    /// not keep its subagents, and only the child's conversation is missing
    /// from that surface.
    #[test]
    fn a_delegated_turn_that_the_surface_refuses_still_runs() {
        let cwd = tempfile::tempdir().expect("temp cwd");
        let host = crate::runtime_host::RuntimeHost::start().expect("start runtime host");
        let host_handle = host.handle();
        let label = "delegated-turn-refused";
        let prompt = crate::runtime_host::REFUSE_DELEGATED_SURFACE_TURN_FOR_TEST;

        let (result, child_thread_id) = launch_hosted_sync_child_with(
            parent_controller(&host_handle, label, true),
            config_in(cwd.path(), SubagentConfig::default()),
            cwd.path(),
            label,
            prompt,
        );

        assert_eq!(
            result.status,
            tool_types::ToolStatus::Completed,
            "{:?}",
            result.error
        );
        assert!(result.error.is_none(), "{:?}", result.error);
        assert_eq!(
            result.output.as_deref(),
            Some("Mock runtime completed the headless harness contract.")
        );
        let snapshot = child_surface_snapshot(&host_handle, &child_thread_id);
        assert!(
            surface_operations(&snapshot).is_empty(),
            "a refused turn leaves nothing of itself on the child's surface: {:?}",
            surface_operations(&snapshot)
        );
        assert!(surface_user_texts(&snapshot).is_empty());
        host.shutdown().expect("shutdown runtime host");
    }

    /// A stdio MCP server that lists no tools and writes its process id to
    /// `<dir>/<name>.pid` as it starts.
    #[cfg(unix)]
    fn pid_writing_mcp_server(
        name: &str,
        dir: &std::path::Path,
    ) -> orca_core::mcp_types::McpServerConfig {
        let script = dir.join(format!("{name}-mcp.sh"));
        std::fs::write(
            &script,
            r#"#!/bin/sh
echo $$ > "$1"
while IFS= read -r line; do
  case "$line" in
    *'"method":"initialize"'*)
      printf '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":"2024-11-05","capabilities":{},"serverInfo":{"name":"pid","version":"1"}}}\n'
      ;;
    *'"method":"notifications/initialized"'*)
      ;;
    *'"method":"tools/list"'*)
      printf '{"jsonrpc":"2.0","id":2,"result":{"tools":[]}}\n'
      ;;
  esac
done
"#,
        )
        .expect("write the MCP fixture");
        orca_core::mcp_types::McpServerConfig {
            name: name.to_string(),
            command: Some("/bin/sh".to_string()),
            args: vec![
                script.to_string_lossy().into_owned(),
                dir.join(format!("{name}.pid"))
                    .to_string_lossy()
                    .into_owned(),
            ],
            startup_timeout_ms: Some(15_000),
            tool_timeout_ms: Some(15_000),
            ..Default::default()
        }
    }

    /// Runs one hosted Sync child, of a host asked to keep its subagents or
    /// not, whose config has one MCP server, `docs`. Gives back how the
    /// child's thread, which stays, holds that server once the launch has
    /// returned, and whether the server's process still runs.
    #[cfg(unix)]
    fn mcp_server_after_a_hosted_child(
        keep: bool,
        label: &str,
    ) -> (orca_mcp::McpServerState, bool) {
        let home = tempfile::tempdir().expect("temp home");
        let _home = crate::history::redirect_test_orca_home(home.path());
        let cwd = tempfile::tempdir().expect("temp cwd");
        let host = crate::runtime_host::RuntimeHost::start().expect("start runtime host");
        let host_handle = host.handle();
        let mut config = config_in(cwd.path(), SubagentConfig::default());
        config.mcp_servers = vec![pid_writing_mcp_server("docs", cwd.path())];

        let (result, child_thread_id) = launch_hosted_sync_child_with(
            parent_controller(&host_handle, label, keep),
            config,
            cwd.path(),
            label,
            "mock_stream_delay_ms 1",
        );

        assert_eq!(
            result.status,
            tool_types::ToolStatus::Completed,
            "{:?}",
            result.error
        );
        let pid = std::fs::read_to_string(cwd.path().join("docs.pid"))
            .expect("the child started the server of its config");
        let statuses = host_handle
            .resolve_live_thread(&child_thread_id)
            .expect("the child's thread stays")
            .mcp_registry()
            .server_statuses();
        assert_eq!(statuses.len(), 1, "{statuses:?}");
        let running = Command::new("kill")
            .args(["-0", pid.trim()])
            .status()
            .expect("ask whether the server's process runs")
            .success();
        host.shutdown().expect("shutdown runtime host");
        (statuses[0].state.clone(), running)
    }

    /// Under a host that keeps its subagents, a child's thread stays for its
    /// conversation once its task has ended, and the MCP servers it started
    /// for that task are stopped then.
    #[cfg(unix)]
    #[test]
    fn a_kept_childs_mcp_servers_stop_once_its_task_has_ended() {
        let (state, running) = mcp_server_after_a_hosted_child(true, "kept-child-mcp");

        assert_eq!(
            state,
            orca_mcp::McpServerState::Failed {
                message: "MCP server 'docs' was stopped".to_string()
            }
        );
        assert!(!running, "the server's process still runs");
    }

    /// Under a host that was not asked, a hosted child's MCP servers are
    /// left to its thread, as before.
    #[cfg(unix)]
    #[test]
    fn a_childs_mcp_servers_under_a_host_that_did_not_ask_are_left_to_its_thread() {
        let (state, running) = mcp_server_after_a_hosted_child(false, "not-kept-child-mcp");

        assert_eq!(state, orca_mcp::McpServerState::Ready);
        assert!(running, "the server's process has ended");
    }

    /// The mock's reply once a call of the turn has its result.
    const MOCK_REPLY_AFTER_A_TOOL: &str = "Mock completed after tool execution.";

    /// A parent's controller made from the host's registry, as the host makes
    /// one; with `keep`, the host was first asked to keep its subagents.
    fn parent_controller(
        host: &crate::runtime_host::RuntimeHostHandle,
        label: &str,
        keep: bool,
    ) -> crate::agent_controller::AgentController {
        if keep {
            host.keep_subagents_in_process();
        }
        crate::agent_controller::AgentController::new_with_registry(
            host.clone(),
            host.agent_registry_for_test(),
            label.to_string(),
            label.to_string(),
            0,
        )
    }

    /// A parent in suggest whose events are JSONL, so a child that resolves
    /// an approval from its own config is denied instead of reading stdin.
    fn suggest_config_in(cwd: &std::path::Path) -> RunConfig {
        let mut config = config_in(cwd, SubagentConfig::default());
        config.approval_mode = orca_core::approval_types::ApprovalMode::Suggest;
        config.output_format = OutputFormat::Jsonl;
        config
    }

    fn child_messages(
        host: &crate::runtime_host::RuntimeHostHandle,
        child_thread_id: &str,
    ) -> Vec<orca_core::conversation::Message> {
        host.resolve_live_thread(child_thread_id)
            .expect("the child thread is live")
            .snapshot()
            .expect("the child's snapshot")
            .messages()
            .to_vec()
    }

    /// The context pinned ahead of the child's task.
    fn pinned_child_context(messages: &[orca_core::conversation::Message]) -> &str {
        messages
            .iter()
            .find_map(|message| match message {
                orca_core::conversation::Message::User {
                    content,
                    pinned: true,
                    ..
                } => Some(content.as_str()),
                _ => None,
            })
            .unwrap_or_else(|| panic!("the child has its pinned context: {messages:?}"))
    }

    /// The result the provider was sent for one call, and where it is.
    fn tool_result_sent(
        messages: &[orca_core::conversation::Message],
        tool_call_id: &str,
    ) -> (usize, String) {
        messages
            .iter()
            .enumerate()
            .find_map(|(index, message)| match message {
                orca_core::conversation::Message::Tool {
                    tool_call_id: id,
                    content,
                    ..
                } if id == tool_call_id => Some((index, content.clone())),
                _ => None,
            })
            .unwrap_or_else(|| panic!("no result for {tool_call_id}: {messages:?}"))
    }

    /// The child's reply: its last assistant text, and where it is.
    fn last_reply(messages: &[orca_core::conversation::Message]) -> (usize, &str) {
        messages
            .iter()
            .enumerate()
            .rev()
            .find_map(|(index, message)| match message {
                orca_core::conversation::Message::Assistant {
                    content: Some(content),
                    ..
                } => Some((index, content.as_str())),
                _ => None,
            })
            .unwrap_or_else(|| panic!("the child replied: {messages:?}"))
    }

    /// A child the host keeps asks nobody: its call that needs an approval
    /// is refused, it is told so, and it still replies to its parent.
    #[test]
    fn a_kept_child_in_suggest_is_refused_and_still_replies() {
        let cwd = tempfile::tempdir().expect("temp cwd");
        let host = crate::runtime_host::RuntimeHost::start().expect("start runtime host");
        let host_handle = host.handle();
        let label = "kept-child-refused";
        // The mock calls bash `echo hi` and, once the call has a result,
        // replies with MOCK_REPLY_AFTER_A_TOOL.
        let (result, child_thread_id) = launch_hosted_sync_child_with(
            parent_controller(&host_handle, label, true),
            suggest_config_in(cwd.path()),
            cwd.path(),
            label,
            "bash echo hi",
        );

        assert_eq!(
            result.status,
            tool_types::ToolStatus::Completed,
            "{:?}",
            result.error
        );
        assert!(result.error.is_none(), "{:?}", result.error);
        assert_eq!(result.output.as_deref(), Some(MOCK_REPLY_AFTER_A_TOOL));
        let messages = child_messages(&host_handle, &child_thread_id);
        let (result_at, sent) = tool_result_sent(&messages, "mock-tool-1");
        assert!(
            sent.contains(crate::child_refusal::APPROVAL_REFUSED),
            "the provider was told the call was refused: {sent}"
        );
        let (reply_at, reply) = last_reply(&messages);
        assert_eq!(reply, MOCK_REPLY_AFTER_A_TOOL);
        assert!(result_at < reply_at, "the reply came after the refusal");
        let context = pinned_child_context(&messages);
        assert!(
            context.starts_with(crate::agent_controller::DELEGATED_CHILD_CONTEXT),
            "{context}"
        );
        assert!(
            context.contains(crate::child_refusal::UNATTENDED_CHILD_CONTEXT),
            "{context}"
        );
        host.shutdown().expect("shutdown runtime host");
    }

    /// A host that did not ask to keep its subagents gives a child what it
    /// gave before: approvals resolved from the child's config, and no word
    /// of refusals in its context.
    #[test]
    fn a_child_of_a_host_that_did_not_ask_keeps_todays_handlers() {
        let cwd = tempfile::tempdir().expect("temp cwd");
        let host = crate::runtime_host::RuntimeHost::start().expect("start runtime host");
        let host_handle = host.handle();
        let label = "unkept-child-today";
        let (result, child_thread_id) = launch_hosted_sync_child_with(
            parent_controller(&host_handle, label, false),
            suggest_config_in(cwd.path()),
            cwd.path(),
            label,
            "bash echo hi",
        );

        assert!(!host_handle.keeps_subagents_in_process());
        let messages = child_messages(&host_handle, &child_thread_id);
        let context = pinned_child_context(&messages);
        assert!(
            context.starts_with(crate::agent_controller::DELEGATED_CHILD_CONTEXT),
            "{context}"
        );
        assert!(
            !context.contains(crate::child_refusal::UNATTENDED_CHILD_CONTEXT),
            "{context}"
        );
        // Today's handler: the child's config, which denies in JSONL mode
        // and stops the child for an approval.
        let (_, sent) = tool_result_sent(&messages, "mock-tool-1");
        assert!(
            sent.contains("interactive confirmation unavailable in jsonl mode"),
            "{sent}"
        );
        assert!(
            !sent.contains(crate::child_refusal::APPROVAL_REFUSED),
            "{sent}"
        );
        assert_eq!(result.status, tool_types::ToolStatus::Failed);
        assert_eq!(result.error.as_deref(), Some("agent requires permission"));
        host.shutdown().expect("shutdown runtime host");
    }

    /// A child the host keeps is a built-in role, and no role offers a way
    /// to put a question to the user: not `ask_user_question`, not an MCP
    /// tool (whose server could ask). It is offered its role's tools only.
    #[test]
    fn a_kept_child_is_offered_no_way_to_ask_the_user() {
        let cwd = tempfile::tempdir().expect("temp cwd");
        let host = crate::runtime_host::RuntimeHost::start().expect("start runtime host");
        let host_handle = host.handle();
        let label = "kept-child-tools";
        let config = suggest_config_in(cwd.path());
        // Not a headless run: a parent here would be offered the question.
        assert!(!config.tools.headless_exec);
        let (result, _child_thread_id) = launch_hosted_sync_child_with(
            parent_controller(&host_handle, label, true),
            config,
            cwd.path(),
            label,
            "mock_offered_tools",
        );

        let output = result.output.as_deref().unwrap_or_default();
        let offered = output
            .strip_prefix("Mock offered tools: ")
            .unwrap_or_else(|| panic!("the child named its tools: {output}"))
            .split(", ")
            .collect::<Vec<_>>();
        assert!(!offered.is_empty(), "{output}");
        assert!(!offered.contains(&"ask_user_question"), "{output}");
        assert!(!offered.contains(&"list_mcp_resources"), "{output}");
        assert!(!offered.contains(&"read_mcp_resource"), "{output}");
        // The role names some tools by an alias (`list_files` is `glob`).
        let registry = orca_tools::registry::tool_registry_with_mcp_and_external(None, &[]);
        let role = crate::child_agent_entrypoints::role_tool_ceiling(
            &orca_core::subagent_types::SubagentType::General,
        )
        .iter()
        .filter_map(|tool| {
            registry
                .resolve(tool)
                .map(|resolved| resolved.tool.name().to_string())
        })
        .collect::<Vec<_>>();
        for tool in &offered {
            assert!(
                role.iter().any(|allowed| allowed == tool),
                "{tool} is not one of the role's tools: {output}"
            );
        }
        host.shutdown().expect("shutdown runtime host");
    }

    /// Should the model of a kept child call for a question anyway, nobody
    /// is asked: the role refuses the call it was not offered, the model is
    /// sent why, and the child's turn ends there, as it does for any child
    /// that calls a tool outside its role.
    #[test]
    fn a_kept_childs_question_ends_its_turn_without_asking() {
        let cwd = tempfile::tempdir().expect("temp cwd");
        let host = crate::runtime_host::RuntimeHost::start().expect("start runtime host");
        let host_handle = host.handle();
        let label = "kept-child-question";
        // The mock calls ask_user_question with this question.
        let (result, child_thread_id) = launch_hosted_sync_child_with(
            parent_controller(&host_handle, label, true),
            suggest_config_in(cwd.path()),
            cwd.path(),
            label,
            "ask Go on?",
        );

        let refusal = "role 'general' tool policy disallows tool 'ask_user_question'";
        assert_eq!(result.status, tool_types::ToolStatus::Failed);
        assert_eq!(result.error.as_deref(), Some(refusal));
        let messages = child_messages(&host_handle, &child_thread_id);
        let (_, sent) = tool_result_sent(&messages, "mock-tool-1");
        assert!(sent.contains(refusal), "{sent}");
        host.shutdown().expect("shutdown runtime host");
    }

    /// Records what a kept child reports to its parent. Told to, it refuses
    /// the child's end as the parent's thread does once the turn that
    /// started the child is over.
    #[derive(Debug, Default)]
    struct KeptChildActivity {
        refuses_the_end: bool,
        events: Mutex<Vec<SubagentActivityEvent>>,
    }

    impl RuntimeSubagentActivityIngress for KeptChildActivity {
        fn owner(&self) -> SubagentActivityOwner {
            SubagentActivityOwner::DetachedTask {
                task_id: SurfaceTaskId::try_new("kept-child-owner").unwrap(),
                task_revision: TaskRevision::try_new(1).unwrap(),
                authority_digest: Sha256Digest::new([5; 32]),
            }
        }

        fn commit_activity(
            &self,
            event: SubagentActivityEvent,
        ) -> io::Result<SubagentActivityReceipt> {
            if self.refuses_the_end
                && matches!(event.payload, SubagentActivityPayload::Completed { .. })
            {
                return Err(io::Error::new(
                    io::ErrorKind::NotConnected,
                    "runtime generation is not active",
                ));
            }
            self.events.lock().unwrap().push(event);
            Ok(SubagentActivityReceipt::Committed)
        }
    }

    #[derive(Debug)]
    struct ForkPlacementIngress {
        fence: crate::runtime_surface::SurfaceOperationFence,
        started: std::sync::mpsc::Sender<SubagentActivityEvent>,
    }

    impl RuntimeSubagentActivityIngress for ForkPlacementIngress {
        fn owner(&self) -> SubagentActivityOwner {
            SubagentActivityOwner::Generation {
                operation_id: self.fence.operation_id.clone(),
            }
        }

        fn parent_fence(&self) -> Option<crate::runtime_surface::SurfaceOperationFence> {
            Some(self.fence.clone())
        }

        fn commit_activity(
            &self,
            event: SubagentActivityEvent,
        ) -> io::Result<SubagentActivityReceipt> {
            assert!(matches!(
                event.payload,
                SubagentActivityPayload::Started { .. }
            ));
            self.started.send(event).unwrap();
            Err(io::Error::other("fixture stops before starting a worker"))
        }
    }

    #[test]
    fn accepted_async_fork_uses_the_detached_launcher_under_a_keeping_host() {
        use crate::runtime_surface::{
            SurfaceGenerationId, SurfaceOperationFence, SurfaceOperationId, SurfaceThreadId,
            ThreadOwnerEpoch,
        };
        use orca_core::conversation::{
            CapturedProviderMessage, CapturedProviderRequest, Conversation,
        };

        let cwd = tempfile::tempdir().unwrap();
        let registry_dir = tempfile::tempdir().unwrap();
        let host = crate::runtime_host::RuntimeHost::start().unwrap();
        let controller = Arc::new(parent_controller(&host.handle(), "fork-placement", true));
        let mut config = config_in(cwd.path(), SubagentConfig::default());
        config.provider = ProviderKind::DeepSeek;
        let endpoint = "https://fixture.invalid";
        config.base_url = Some(endpoint.into());
        let parent = Conversation::new();
        let inherited = r#"{"role":"user","content":"completed parent history"}"#;
        parent.record_provider_request(CapturedProviderRequest {
            source_messages: vec![],
            summary: Default::default(),
            model: orca_core::model::PRO_MODEL.into(),
            endpoint: endpoint.into(),
            reasoning_effort: config.reasoning_effort,
            messages: vec![CapturedProviderMessage {
                json: serde_json::value::RawValue::from_string(inherited.into()).unwrap(),
                estimated_tokens: 5,
                has_images: false,
                has_tool_images: false,
            }],
            tools: vec![],
            fork_cut: Ok(1),
            fork_turn_id: None,
            fork_system_messages: vec![],
        });

        for (scenario, context, conversation) in [
            ("accepted", "fork", Some(&parent)),
            ("plain", "fresh", Some(&parent)),
            ("fallback", "fork", None),
        ] {
            let registry =
                TaskRegistry::new_persistent(scenario.into(), registry_dir.path().to_owned())
                    .unwrap();
            let request = tool_types::ToolRequest {
                raw_arguments: Some(
                    serde_json::json!({"description":scenario,"prompt":"do the task","mode":"async","context":context})
                        .to_string(),
                ),
                ..subagent_request(scenario)
            };
            let (started, events) = std::sync::mpsc::channel();
            let ingress = Arc::new(ForkPlacementIngress {
                fence: SurfaceOperationFence {
                    thread_id: SurfaceThreadId::try_from_bytes(*uuid::Uuid::now_v7().as_bytes())
                        .unwrap(),
                    thread_owner_epoch: ThreadOwnerEpoch::new(1),
                    operation_id: SurfaceOperationId::try_from_bytes(
                        *uuid::Uuid::now_v7().as_bytes(),
                    )
                    .unwrap(),
                    generation_id: SurfaceGenerationId::new(1),
                },
                started,
            });
            let (result, _) = super::execute_subagent_tool_with_activity_ingress(
                None,
                &config,
                cwd.path(),
                &mut EventFactory::new(scenario.into()),
                &mut EventSink::new(Vec::new(), OutputFormat::Jsonl),
                &request,
                0,
                &ProjectInstructions::default(),
                &MemoryBlock::default(),
                &McpRegistry::default(),
                &HookRunner::default(),
                false,
                &mut CostTracker::new(None),
                &CancelToken::new(),
                &registry,
                None,
                None,
                silent_child_executor::<io::Sink>,
                None,
                Some(ingress),
                Some(controller.clone()),
                &mut None,
                None,
                conversation,
            )
            .unwrap();
            let event = events
                .recv_timeout(Duration::from_secs(10))
                .unwrap_or_else(|error| {
                    panic!("no Started for {scenario}: {error}; {:?}", result.error)
                });
            let task = settled_task(&registry, event.task_id.as_str());
            assert_eq!(
                matches!(event.owner, SubagentActivityOwner::DetachedTask { .. }),
                scenario == "accepted",
                "{scenario}: {:?}",
                event.owner,
            );
            if scenario == "accepted" {
                let store = registry.continuation_store().unwrap();
                let records = store.list_parent_records().unwrap();
                assert_eq!(records.len(), 1);
                assert_eq!(records[0].latest_task_id, task.id);
                let prefix = store
                    .load_fork_prefix(records[0].fork_prefix_ref.unwrap())
                    .unwrap();
                assert_eq!(prefix.messages, [inherited]);
            } else if scenario == "fallback" {
                assert!(result.output.as_deref().unwrap().contains("Started fresh."));
            }
        }
        host.shutdown().unwrap();
    }

    /// Submits an async child of `controller`'s parent as the model's
    /// `subagent` call does, and gives back its task id.
    fn submit_async_child(
        controller: crate::agent_controller::AgentController,
        cwd: &std::path::Path,
        task_registry: &TaskRegistry,
        label: &str,
        prompt: &str,
        activity: Arc<KeptChildActivity>,
    ) -> String {
        let config = config_in(cwd, SubagentConfig::default());
        let mut events = EventFactory::new(label.to_string());
        let mut sink = EventSink::new(Vec::new(), OutputFormat::Jsonl);
        let request = tool_types::ToolRequest {
            raw_arguments: Some(
                serde_json::json!({
                    "description": label,
                    "prompt": prompt,
                    "mode": "async"
                })
                .to_string(),
            ),
            ..subagent_request(label)
        };
        let instructions = ProjectInstructions::default();
        let memory = MemoryBlock::default();
        let mcp_registry = McpRegistry::default();
        let hooks = HookRunner::default();
        let mut cost_tracker = CostTracker::new(None);
        let cancel = CancelToken::new();
        let mut event_error = None;

        let (result, _receipt) = super::execute_subagent_tool_with_activity_ingress(
            None,
            &config,
            cwd,
            &mut events,
            &mut sink,
            &request,
            0,
            &instructions,
            &memory,
            &mcp_registry,
            &hooks,
            false,
            &mut cost_tracker,
            &cancel,
            task_registry,
            None,
            None,
            fake_child_executor::<io::Sink>,
            None,
            Some(activity),
            Some(Arc::new(controller)),
            &mut event_error,
            None,
            None,
        )
        .expect("async child accepted");
        assert_eq!(
            result.status,
            tool_types::ToolStatus::Running,
            "{:?}",
            result.error
        );
        let handle: serde_json::Value =
            serde_json::from_str(result.output.as_deref().expect("the child's handle"))
                .expect("a JSON handle");
        handle["task_id"]
            .as_str()
            .expect("the child's task id")
            .to_string()
    }

    /// Starts an async child of `controller`'s parent as the model's
    /// `subagent` call does, with a task the mock keeps streaming for 30 s
    /// unless it is stopped. Gives back the child's task id and its thread
    /// id once that thread is up.
    fn start_streaming_async_child(
        controller: crate::agent_controller::AgentController,
        cwd: &std::path::Path,
        task_registry: &TaskRegistry,
        label: &str,
    ) -> (String, String) {
        start_streaming_async_child_reporting_to(
            controller,
            cwd,
            task_registry,
            label,
            Arc::new(KeptChildActivity::default()),
        )
    }

    /// `start_streaming_async_child`, with the child reporting to `activity`.
    fn start_streaming_async_child_reporting_to(
        controller: crate::agent_controller::AgentController,
        cwd: &std::path::Path,
        task_registry: &TaskRegistry,
        label: &str,
        activity: Arc<KeptChildActivity>,
    ) -> (String, String) {
        let task_id = submit_async_child(
            controller,
            cwd,
            task_registry,
            label,
            "mock_stream_delay_ms 30000",
            activity.clone(),
        );
        // The child's turn is under way once it reports a phase: a stop that
        // came before would end a turn that never ran.
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let (bound, thinking) = {
                let events = activity.events.lock().expect("surface activity");
                let bound = events.iter().find_map(|event| match &event.payload {
                    SubagentActivityPayload::ChildThreadBound { thread_id } => {
                        Some(uuid::Uuid::from_bytes(*thread_id.as_bytes()).to_string())
                    }
                    _ => None,
                });
                let thinking = events.iter().any(|event| {
                    matches!(event.payload, SubagentActivityPayload::PhaseChanged { .. })
                });
                (bound, thinking)
            };
            if let Some(thread_id) = bound
                && thinking
                && task_registry
                    .get(&task_id)
                    .is_some_and(|task| task.status == orca_core::task_types::TaskStatus::Running)
            {
                return (task_id, thread_id);
            }
            assert!(
                Instant::now() < deadline,
                "the child's turn never got under way: {:?}",
                task_registry.get(&task_id)
            );
            thread::sleep(Duration::from_millis(10));
        }
    }

    /// The child's task once it has ended.
    fn settled_task(task_registry: &TaskRegistry, task_id: &str) -> crate::tasks::TaskRecord {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let task = task_registry.get(task_id).expect("the child's task");
            if !task.status.is_active() {
                return task;
            }
            assert!(
                Instant::now() < deadline,
                "the child's task never ended: {:?}",
                task.status
            );
            thread::sleep(Duration::from_millis(10));
        }
    }

    /// An async child in this process stopped through the registry call a
    /// person's stop of an agent ends in is recorded as stopped, with what
    /// it used, not as failed.
    #[test]
    fn a_stopped_async_child_is_recorded_as_stopped() {
        let cwd = tempfile::tempdir().expect("temp cwd");
        let host = crate::runtime_host::RuntimeHost::start().expect("start runtime host");
        let host_handle = host.handle();
        let label = "async-child-stopped";
        let task_registry = TaskRegistry::new(label.to_string());
        let (task_id, _) = start_streaming_async_child(
            parent_controller(&host_handle, label, true),
            cwd.path(),
            &task_registry,
            label,
        );

        // The registry call a person's stop of an agent (`StopTask`) ends in.
        task_registry
            .request_stop_detached(&task_id)
            .expect("stop the child");

        let task = settled_task(&task_registry, &task_id);
        assert_eq!(
            task.status,
            orca_core::task_types::TaskStatus::Stopped,
            "{:?}",
            task.error
        );
        assert!(task.stop_requested);
        assert_eq!(task.error, None);
        assert!(task.usage.is_some(), "the child's usage is kept");
        host.shutdown().expect("shutdown runtime host");
    }

    /// When the turn that started a kept child is over, its parent refuses
    /// the child's end. The child stopped at quit is still recorded as
    /// stopped: the parent not hearing of it does not make the stop fail.
    #[test]
    fn a_stopped_async_child_whose_parent_turn_is_over_is_recorded_as_stopped() {
        let cwd = tempfile::tempdir().expect("temp cwd");
        let host = crate::runtime_host::RuntimeHost::start().expect("start runtime host");
        let host_handle = host.handle();
        let label = "async-child-parent-over";
        let task_registry = TaskRegistry::new(label.to_string());
        let activity = Arc::new(KeptChildActivity {
            refuses_the_end: true,
            ..KeptChildActivity::default()
        });
        let (task_id, _) = start_streaming_async_child_reporting_to(
            parent_controller(&host_handle, label, true),
            cwd.path(),
            &task_registry,
            label,
            activity.clone(),
        );

        let left = host_handle.stop_kept_subagents(Duration::from_secs(5));

        assert_eq!(left, 0, "no kept child is still running");
        let task = task_registry.get(&task_id).expect("the child's task");
        assert_eq!(
            task.status,
            orca_core::task_types::TaskStatus::Stopped,
            "{:?}",
            task.error
        );
        assert_eq!(task.error, None);
        // A quit is not a person's stop of this one child.
        assert_eq!(
            task.result.as_deref(),
            Some(crate::agent_controller::AGENT_CANCELLED)
        );
        assert!(task.usage.is_some(), "the child's usage is kept");
        assert!(
            !activity
                .events
                .lock()
                .unwrap()
                .iter()
                .any(|event| matches!(event.payload, SubagentActivityPayload::Completed { .. })),
            "the parent refused the child's end"
        );
        host.shutdown().expect("shutdown runtime host");
    }

    /// An async child whose run fails is still recorded as failed.
    #[test]
    fn a_failed_async_child_is_still_recorded_failed() {
        let cwd = tempfile::tempdir().expect("temp cwd");
        let host = crate::runtime_host::RuntimeHost::start().expect("start runtime host");
        let host_handle = host.handle();
        let label = "async-child-failed";
        let task_registry = TaskRegistry::new(label.to_string());
        let task_id = submit_async_child(
            parent_controller(&host_handle, label, true),
            cwd.path(),
            &task_registry,
            label,
            "mock_fail",
            Arc::new(KeptChildActivity::default()),
        );

        let task = settled_task(&task_registry, &task_id);
        assert_eq!(
            task.status,
            orca_core::task_types::TaskStatus::Failed,
            "{:?}",
            task.result
        );
        assert!(!task.stop_requested);
        assert!(
            task.error
                .as_deref()
                .is_some_and(|error| error.contains("mock child failure requested")),
            "{:?}",
            task.error
        );
        host.shutdown().expect("shutdown runtime host");
    }

    /// The agents a TUI keeps end with it. Asked to stop, a kept child's
    /// turn is interrupted, as an interrupted parent turn interrupts it, and
    /// its task is recorded as stopped, not left running.
    #[test]
    fn stopping_kept_subagents_leaves_none_running() {
        let cwd = tempfile::tempdir().expect("temp cwd");
        let host = crate::runtime_host::RuntimeHost::start().expect("start runtime host");
        let host_handle = host.handle();
        let label = "kept-children-stopped";
        let task_registry = TaskRegistry::new(label.to_string());
        let (task_id, child_thread_id) = start_streaming_async_child(
            parent_controller(&host_handle, label, true),
            cwd.path(),
            &task_registry,
            label,
        );

        let left = host_handle.stop_kept_subagents(Duration::from_secs(5));

        assert_eq!(left, 0, "no kept child is still running");
        let task = task_registry.get(&task_id).expect("the child's task");
        // What `request_stop` leaves for a child in this process, the stop
        // an interrupted parent turn and `task_stop` ask for: stopped, with
        // nothing left to reconcile.
        assert_eq!(
            task.status,
            orca_core::task_types::TaskStatus::Stopped,
            "{:?}",
            task.error
        );
        assert!(task.stop_requested);
        assert!(task.completed_at_ms.is_some());
        assert_eq!(task.error, None);
        // The child's own conversation records its turn as cancelled: it
        // was ended, not cut off where it stood.
        let snapshot = child_surface_snapshot(&host_handle, &child_thread_id);
        let operations = surface_operations(&snapshot);
        assert_eq!(operations.len(), 1, "{operations:?}");
        assert!(
            matches!(
                operations[0]
                    .terminal
                    .as_ref()
                    .map(|record| &record.terminal),
                Some(crate::surface::OperationTerminal::Cancelled { .. })
            ),
            "the child's turn ended cancelled: {:?}",
            operations[0].terminal
        );
        host.shutdown().expect("shutdown runtime host");
    }

    /// A kept child that does not stop within the wait is left to end with
    /// the process: the call returns when the wait is over and counts it.
    #[test]
    fn stopping_kept_subagents_gives_up_when_the_wait_is_over() {
        let cwd = tempfile::tempdir().expect("temp cwd");
        let host = crate::runtime_host::RuntimeHost::start().expect("start runtime host");
        let host_handle = host.handle();
        host_handle.keep_subagents_in_process();
        let label = "kept-child-never-settles";
        let task_registry = TaskRegistry::new(label.to_string());
        let task = task_registry.create_subagent("never settles".to_string(), None);
        task_registry
            .mark_running(&task.id)
            .expect("the child's task is running");
        // A kept child's thread on which nothing runs: nothing settles its
        // task once it is asked to stop.
        let child = host_handle
            .start_agent_thread(
                label,
                label,
                1,
                orca_core::subagent_types::SubagentType::General,
                task.id.clone(),
                task_registry.clone(),
                config_in(cwd.path(), SubagentConfig::default()),
                "never settles",
                None,
            )
            .expect("start the child's thread");
        let wait = Duration::from_millis(300);

        let started = Instant::now();
        let left = host_handle.stop_kept_subagents(wait);
        let elapsed = started.elapsed();

        assert_eq!(left, 1, "the child is still running when the wait is over");
        assert!(
            elapsed >= wait,
            "it waited as long as it was given: {elapsed:?}"
        );
        assert!(
            elapsed < wait + Duration::from_secs(2),
            "it gave up when the wait was over: {elapsed:?}"
        );
        let record = task_registry.get(&task.id).expect("the child's task");
        assert!(record.stop_requested, "the child was asked to stop");
        assert_eq!(record.status, orca_core::task_types::TaskStatus::Stopping);
        task_registry
            .stop(&task.id, "test cleanup".to_string())
            .expect("settle the child's task");
        let _ = child.shutdown();
        host.shutdown().expect("shutdown runtime host");
    }

    /// An agent continued after its first task ended runs its later turn
    /// as a task bound to the same thread: that task is asked to stop too.
    #[test]
    fn stopping_kept_subagents_asks_a_continued_agents_task_too() {
        let cwd = tempfile::tempdir().expect("temp cwd");
        let host = crate::runtime_host::RuntimeHost::start().expect("start runtime host");
        let host_handle = host.handle();
        host_handle.keep_subagents_in_process();
        let label = "kept-child-continued";
        let task_registry = TaskRegistry::new(label.to_string());
        let first = task_registry.create_subagent("first turn".to_string(), None);
        task_registry
            .mark_running(&first.id)
            .expect("the first task is running");
        let child = host_handle
            .start_agent_thread(
                label,
                label,
                1,
                orca_core::subagent_types::SubagentType::General,
                first.id.clone(),
                task_registry.clone(),
                config_in(cwd.path(), SubagentConfig::default()),
                "continued",
                None,
            )
            .expect("start the child's thread");
        task_registry
            .complete(&first.id, "first turn done".to_string())
            .expect("the first task ends");
        let later = task_registry.create_subagent("later turn".to_string(), None);
        task_registry
            .mark_running(&later.id)
            .expect("the later task is running");
        task_registry
            .bind_subagent_thread(&later.id, child.thread_id())
            .expect("the later task runs on the same thread");

        let left = host_handle.stop_kept_subagents(Duration::from_millis(200));

        assert_eq!(left, 1, "nothing settles the later task here");
        let later_record = task_registry.get(&later.id).expect("the later task");
        assert!(
            later_record.stop_requested,
            "the later task was asked to stop"
        );
        assert_eq!(
            later_record.status,
            orca_core::task_types::TaskStatus::Stopping
        );
        let first_record = task_registry.get(&first.id).expect("the first task");
        assert_eq!(
            first_record.status,
            orca_core::task_types::TaskStatus::Completed,
            "an ended task is left as it ended"
        );
        assert!(!first_record.stop_requested);
        task_registry
            .stop(&later.id, "test cleanup".to_string())
            .expect("settle the later task");
        let _ = child.shutdown();
        host.shutdown().expect("shutdown runtime host");
    }

    /// Only subagents are stopped: a workflow's task and a command's task
    /// in the same registry as a kept child go on.
    #[test]
    fn stopping_kept_subagents_leaves_workflow_and_shell_tasks_alone() {
        let cwd = tempfile::tempdir().expect("temp cwd");
        let host = crate::runtime_host::RuntimeHost::start().expect("start runtime host");
        let host_handle = host.handle();
        let label = "kept-child-beside-other-tasks";
        let task_registry = TaskRegistry::new(label.to_string());
        let (task_id, _) = start_streaming_async_child(
            parent_controller(&host_handle, label, true),
            cwd.path(),
            &task_registry,
            label,
        );
        let workflow = task_registry.create_workflow(
            "workflow-run".to_string(),
            "workflow".to_string(),
            "a workflow".to_string(),
            1,
        );
        let shell = task_registry.create_shell("a command".to_string(), "sleep 30".to_string());
        for id in [&workflow.id, &shell.id] {
            if task_registry
                .get(id)
                .is_some_and(|task| task.status != orca_core::task_types::TaskStatus::Running)
            {
                task_registry.mark_running(id).expect("the task is running");
            }
        }

        let left = host_handle.stop_kept_subagents(Duration::from_secs(5));

        assert_eq!(left, 0);
        assert_eq!(
            task_registry
                .get(&task_id)
                .expect("the child's task")
                .status,
            orca_core::task_types::TaskStatus::Stopped
        );
        for id in [&workflow.id, &shell.id] {
            let task = task_registry.get(id).expect("the task");
            assert_eq!(task.status, orca_core::task_types::TaskStatus::Running);
            assert!(
                !task.stop_requested,
                "{:?} was asked to stop",
                task.task_type
            );
            assert!(!task.control.cancel.is_cancelled());
            task_registry
                .stop(id, "test cleanup".to_string())
                .expect("settle the task");
        }
        host.shutdown().expect("shutdown runtime host");
    }

    /// A detached worker is meant to outlive the TUI: one in the same
    /// registry as a kept child is not asked to stop, and its process is
    /// left to it.
    #[cfg(unix)]
    #[test]
    fn stopping_kept_subagents_leaves_a_detached_worker_alone() {
        let cwd = tempfile::tempdir().expect("temp cwd");
        let host = crate::runtime_host::RuntimeHost::start().expect("start runtime host");
        let host_handle = host.handle();
        let label = "kept-child-beside-a-worker";
        let task_registry = TaskRegistry::new(label.to_string());
        let (task_id, _) = start_streaming_async_child(
            parent_controller(&host_handle, label, true),
            cwd.path(),
            &task_registry,
            label,
        );
        let detached = task_registry.create_subagent("detached worker".to_string(), None);
        let worker = Command::new("sh")
            .arg("-c")
            .arg("sleep 30")
            .spawn()
            .expect("spawn the worker's process");
        let worker_pid = worker.id();
        task_registry
            .adopt_subagent_worker(&detached.id, worker)
            .expect("the task owns its worker");

        let left = host_handle.stop_kept_subagents(Duration::from_secs(5));

        assert_eq!(left, 0);
        assert_eq!(
            task_registry
                .get(&task_id)
                .expect("the child's task")
                .status,
            orca_core::task_types::TaskStatus::Stopped
        );
        let worker_task = task_registry.get(&detached.id).expect("the worker's task");
        assert_eq!(
            worker_task.status,
            orca_core::task_types::TaskStatus::Running
        );
        assert!(!worker_task.stop_requested);
        assert!(!worker_task.control.cancel.is_cancelled());
        assert_eq!(worker_task.worker_pid, Some(worker_pid));
        task_registry
            .request_stop_detached(&detached.id)
            .expect("stop the worker");
        host.shutdown().expect("shutdown runtime host");
    }

    /// A host that was not asked to keep its subagents stops none of them,
    /// not even a child that runs on one of its threads.
    #[test]
    fn a_host_that_does_not_keep_its_subagents_stops_none() {
        let cwd = tempfile::tempdir().expect("temp cwd");
        let host = crate::runtime_host::RuntimeHost::start().expect("start runtime host");
        let host_handle = host.handle();
        let label = "unkept-child-goes-on";
        let task_registry = TaskRegistry::new(label.to_string());
        let (task_id, _) = start_streaming_async_child(
            parent_controller(&host_handle, label, false),
            cwd.path(),
            &task_registry,
            label,
        );
        assert!(!host_handle.keeps_subagents_in_process());

        let left = host_handle.stop_kept_subagents(Duration::from_secs(5));

        assert_eq!(left, 0);
        let task = task_registry.get(&task_id).expect("the child's task");
        assert_eq!(task.status, orca_core::task_types::TaskStatus::Running);
        assert!(!task.stop_requested);
        task_registry
            .request_stop(&task_id)
            .expect("stop the child");
        let deadline = Instant::now() + Duration::from_secs(10);
        while task_registry
            .get(&task_id)
            .is_some_and(|task| task.status.is_active())
        {
            assert!(Instant::now() < deadline, "the child never settled");
            thread::sleep(Duration::from_millis(10));
        }
        host.shutdown().expect("shutdown runtime host");
    }

    #[test]
    fn sync_subagent_cancelled_before_admission_never_starts_child_or_lifecycle() {
        let cwd = tempfile::tempdir().expect("temp cwd");
        let config = config(SubagentConfig::default());
        let mut events = EventFactory::new("subagent-pre-cancelled".to_string());
        let mut sink = EventSink::new(Vec::new(), OutputFormat::Jsonl);
        let request = subagent_request("pre-cancelled");
        let instructions = ProjectInstructions::default();
        let memory = MemoryBlock::default();
        let mcp_registry = McpRegistry::default();
        let hooks = HookRunner::default();
        let mut cost_tracker = CostTracker::new(None);
        let cancel = CancelToken::new();
        cancel.cancel();
        let task_registry = TaskRegistry::new("subagent-pre-cancelled".to_string());
        let mut event_error = None;

        let (result, _receipt) = super::execute_subagent_tool(
            &config,
            cwd.path(),
            &mut events,
            &mut sink,
            &request,
            0,
            &instructions,
            &memory,
            &mcp_registry,
            &hooks,
            true,
            &mut cost_tracker,
            &cancel,
            &task_registry,
            None,
            None,
            unexpected_child_executor::<io::Sink>,
            &mut event_error,
            None,
        )
        .expect("pre-cancelled subagent tool");

        assert_eq!(result.status, tool_types::ToolStatus::Cancelled);
        assert_eq!(
            result.terminal().started,
            tool_types::ToolInvocationStarted::No
        );
        let emitted = String::from_utf8(sink.writer_mut().clone()).expect("jsonl events");
        assert!(
            !emitted.lines().any(|line| {
                let event: serde_json::Value = serde_json::from_str(line).unwrap();
                matches!(
                    event["type"].as_str(),
                    Some("subagent.started" | "subagent.completed")
                )
            }),
            "a child cancelled before admission must not publish a subagent lifecycle"
        );
    }

    #[test]
    fn sync_subagent_worker_panic_becomes_indeterminate_terminal() {
        let cwd = tempfile::tempdir().expect("temp cwd");
        let config = config(SubagentConfig::default());
        let mut events = EventFactory::new("subagent-single-panic".to_string());
        let mut sink = EventSink::new(Vec::new(), OutputFormat::Jsonl);
        let request = subagent_request("panic");
        let instructions = ProjectInstructions::default();
        let memory = MemoryBlock::default();
        let mcp_registry = McpRegistry::default();
        let hooks = HookRunner::default();
        let mut cost_tracker = CostTracker::new(None);
        let cancel = CancelToken::new();
        let task_registry = TaskRegistry::new("subagent-single-panic".to_string());
        let mut event_error = None;

        let (result, _receipt) = super::execute_subagent_tool(
            &config,
            cwd.path(),
            &mut events,
            &mut sink,
            &request,
            0,
            &instructions,
            &memory,
            &mcp_registry,
            &hooks,
            true,
            &mut cost_tracker,
            &cancel,
            &task_registry,
            None,
            None,
            panic_child_executor::<io::Sink>,
            &mut event_error,
            None,
        )
        .expect("panicking subagent must return a terminal");

        assert_eq!(result.status, tool_types::ToolStatus::Indeterminate);
        assert_eq!(
            result.terminal().started,
            tool_types::ToolInvocationStarted::Yes
        );
        assert!(
            result
                .error
                .as_deref()
                .is_some_and(|error| error.contains("Inspect external state before retrying"))
        );
        let emitted = String::from_utf8(sink.writer_mut().clone()).expect("jsonl events");
        assert_eq!(
            emitted
                .lines()
                .filter(|line| {
                    let event: serde_json::Value = serde_json::from_str(line).unwrap();
                    event["type"] == "subagent.completed"
                })
                .count(),
            1
        );
    }

    #[test]
    fn finite_async_budget_requires_durable_parent_reservation() {
        let cwd = tempfile::tempdir().expect("temp cwd");
        let mut config = config(SubagentConfig::default());
        config.budget.max_cost_usd_micros = Some(1_000_000);
        let mut events = EventFactory::new("subagent-budget-async".to_string());
        let mut sink = EventSink::new(Vec::new(), OutputFormat::Jsonl);
        let request = tool_types::ToolRequest {
            raw_arguments: Some(
                serde_json::json!({
                    "description": "inspect later",
                    "prompt": "inspect later",
                    "mode": "async"
                })
                .to_string(),
            ),
            ..subagent_request("budget-async")
        };
        let instructions = ProjectInstructions::default();
        let memory = MemoryBlock::default();
        let mcp_registry = McpRegistry::default();
        let hooks = HookRunner::default();
        let mut cost_tracker = CostTracker::new(None);
        let cancel = CancelToken::new();
        let task_registry = TaskRegistry::new("subagent-budget-async".to_string());
        let mut event_error = None;

        let (result, _receipt) = super::execute_subagent_tool(
            &config,
            cwd.path(),
            &mut events,
            &mut sink,
            &request,
            0,
            &instructions,
            &memory,
            &mcp_registry,
            &hooks,
            true,
            &mut cost_tracker,
            &cancel,
            &task_registry,
            None,
            None,
            unexpected_child_executor::<io::Sink>,
            &mut event_error,
            None,
        )
        .expect("budget-rejected subagent tool");

        assert_eq!(result.status, tool_types::ToolStatus::Failed);
        assert!(
            result
                .error
                .as_deref()
                .is_some_and(|error| error.contains("durable parent reservation"))
        );
        assert!(task_registry.list().is_empty());
        assert_eq!(cost_tracker.totals(), Default::default());
    }

    #[test]
    fn finite_async_child_settles_durable_budget_before_publishing_completion() {
        let cwd = tempfile::tempdir().expect("temp cwd");
        let mut config = config(SubagentConfig::default());
        config.budget.max_cost_usd_micros = Some(1_000_000);
        let mut events = EventFactory::new("subagent-budget-async".to_string());
        let mut sink = EventSink::new(Vec::new(), OutputFormat::Jsonl);
        let request = tool_types::ToolRequest {
            raw_arguments: Some(
                serde_json::json!({
                    "description": "inspect later",
                    "prompt": "inspect later",
                    "mode": "async"
                })
                .to_string(),
            ),
            ..subagent_request("budget-async")
        };
        let instructions = ProjectInstructions::default();
        let memory = MemoryBlock::default();
        let mcp_registry = McpRegistry::default();
        let hooks = HookRunner::default();
        let mut cost_tracker = CostTracker::new(None);
        let cancel = CancelToken::new();
        let task_registry = TaskRegistry::new("subagent-budget-async".to_string());
        let mut operation = crate::operation_context::OperationContext::for_tests(
            config.budget.to_spec(),
            "async-budget-receipt",
        );
        let lease = operation
            .background_child_lease(Default::default(), 1, &request.id)
            .unwrap()
            .unwrap();
        task_registry.set_child_budget(
            None,
            &request.id,
            lease.durable_reservation().unwrap().clone(),
        );
        let mut event_error = None;

        let (result, _receipt) = super::execute_subagent_tool(
            &config,
            cwd.path(),
            &mut events,
            &mut sink,
            &request,
            0,
            &instructions,
            &memory,
            &mcp_registry,
            &hooks,
            true,
            &mut cost_tracker,
            &cancel,
            &task_registry,
            None,
            None,
            receipt_child_executor::<io::Sink>,
            &mut event_error,
            Some(lease.spec()),
        )
        .expect("budget-rejected subagent tool");

        assert_eq!(result.status, tool_types::ToolStatus::Running);
        assert!(_receipt.is_none(), "submission is not a completed bill");
        let payload: serde_json::Value =
            serde_json::from_str(result.output.as_deref().unwrap()).unwrap();
        let id = payload["task_id"].as_str().unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            let record = task_registry.get(id).unwrap();
            if !record.status.is_active() {
                assert_eq!(
                    record.status,
                    orca_core::task_types::TaskStatus::Completed,
                    "{:?}",
                    record.error
                );
                break;
            }
            assert!(std::time::Instant::now() < deadline, "child did not finish");
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        operation.refresh_child_budgets().unwrap();
        assert_eq!(operation.controller.usage().cost_usd_micros, 700);
        assert_eq!(operation.controller.usage().tool_calls, 3);
        assert_eq!(operation.controller.usage().turns, 2);
        operation.refresh_child_budgets().unwrap();
        assert_eq!(operation.controller.usage().cost_usd_micros, 700);
        task_registry.set_child_budget(
            None,
            &request.id,
            lease.durable_reservation().unwrap().clone(),
        );
        let (replayed, _) = super::execute_subagent_tool(
            &config,
            cwd.path(),
            &mut events,
            &mut sink,
            &request,
            0,
            &instructions,
            &memory,
            &mcp_registry,
            &hooks,
            true,
            &mut cost_tracker,
            &cancel,
            &task_registry,
            None,
            None,
            unexpected_child_executor::<io::Sink>,
            &mut event_error,
            Some(lease.spec()),
        )
        .expect("replayed accepted child");
        assert_eq!(replayed.status, tool_types::ToolStatus::Completed);
        let replayed: serde_json::Value =
            serde_json::from_str(replayed.output.as_deref().unwrap()).unwrap();
        assert_eq!(replayed["task_id"], id);
        assert_eq!(replayed["replayed"], true);
        assert_eq!(task_registry.list().len(), 1);
    }

    #[test]
    fn sync_subagent_preserves_cancelled_child_terminal() {
        let cwd = tempfile::tempdir().expect("temp cwd");
        let config = config(SubagentConfig::default());
        let mut events = EventFactory::new("subagent-cancelled".to_string());
        let mut sink = EventSink::new(Vec::new(), OutputFormat::Jsonl);
        let request = subagent_request("cancelled");
        let instructions = ProjectInstructions::default();
        let memory = MemoryBlock::default();
        let mcp_registry = McpRegistry::default();
        let hooks = HookRunner::default();
        let mut cost_tracker = CostTracker::new(None);
        let cancel = CancelToken::new();
        let task_registry = TaskRegistry::new("subagent-cancelled".to_string());
        let mut event_error = None;

        let (result, _receipt) = super::execute_subagent_tool(
            &config,
            cwd.path(),
            &mut events,
            &mut sink,
            &request,
            0,
            &instructions,
            &memory,
            &mcp_registry,
            &hooks,
            true,
            &mut cost_tracker,
            &cancel,
            &task_registry,
            None,
            None,
            cancelled_child_executor::<io::Sink>,
            &mut event_error,
            None,
        )
        .expect("cancelled subagent tool");

        assert_eq!(result.status, tool_types::ToolStatus::Cancelled);
        assert_eq!(
            result.terminal().started,
            tool_types::ToolInvocationStarted::Yes
        );
        let error = result.error.as_deref().expect("cancelled child error");
        assert!(error.starts_with("Subagent status: Cancelled\n\nchild turn cancelled"));
        assert!(error.contains("[agent_continuation]"));
        assert!(error.contains("resume_from="));
    }

    fn frozen_custom_child_executor<W: io::Write>(
        config: &RunConfig,
        request: &ChildAgentRequest,
        runtime: &mut ChildAgentRuntime<'_, W>,
        _cost: &mut CostTracker,
    ) -> io::Result<ChildAgentResult> {
        let definition = config
            .subagents
            .effective_definition
            .as_ref()
            .expect("frozen definition");
        assert_eq!(definition.name, "audit");
        assert_eq!(definition.allowed_tools, vec!["read_file"]);
        assert_eq!(
            request.allowed_tools.as_ref().unwrap(),
            &vec!["read_file".to_string()]
        );
        assert_eq!(config.model.as_deref(), Some("deepseek-flash"));
        assert!(
            definition
                .system_prompt
                .ends_with("Original immutable instructions.")
        );
        let setup = crate::child_agent_loop_setup::try_prepare_child_agent_loop(
            config,
            request,
            runtime.cwd,
            runtime.instructions,
            runtime.memory,
        )
        .expect("child setup");
        let mut conversation = setup.conversation;
        assert!(matches!(&conversation.messages[0],
            orca_core::conversation::Message::System { content, .. }
                if content.contains("Original immutable instructions.")));
        if request.continuation.is_some() {
            assert!(conversation.messages.iter().any(|message| matches!(message,
                orca_core::conversation::Message::Assistant { content: Some(text), .. }
                    if text == "checkpoint response")));
        }
        conversation.add_assistant(Some("checkpoint response".into()), None, Vec::new());
        runtime
            .checkpoint_observer
            .expect("durable checkpoint sink")
            .checkpoint(crate::child_agent_types::ChildAgentCheckpointObservation {
                conversation: &conversation,
                turn: 1,
                usage: Default::default(),
                last_tool_boundary: None,
            })
            .expect("commit checkpoint");
        Ok(ChildAgentResult {
            status: RunStatus::Success,
            final_message: Some("checkpoint response".into()),
            error: None,
            budget_usage: None,
        })
    }

    fn execute_custom_fixture(
        config: &RunConfig,
        cwd: &std::path::Path,
        registry: &TaskRegistry,
        arguments: serde_json::Value,
    ) -> tool_types::ToolResult {
        let request = tool_types::ToolRequest {
            raw_arguments: Some(arguments.to_string()),
            ..subagent_request("custom-fixture")
        };
        let mut events = EventFactory::new("custom-fixture".into());
        let mut sink = EventSink::new(Vec::new(), OutputFormat::Jsonl);
        let mut cost = CostTracker::new(None);
        let mut error = None;
        super::execute_subagent_tool(
            config,
            cwd,
            &mut events,
            &mut sink,
            &request,
            0,
            &ProjectInstructions::default(),
            &MemoryBlock::default(),
            &McpRegistry::default(),
            &HookRunner::default(),
            false,
            &mut cost,
            &CancelToken::new(),
            registry,
            None,
            None,
            frozen_custom_child_executor::<io::Sink>,
            &mut error,
            None,
        )
        .expect("custom fixture call")
        .0
    }

    #[test]
    fn custom_agent_discovery_launch_and_restart_resume_freeze_changed_and_deleted_files() {
        let home = tempfile::tempdir().unwrap();
        let cwd = tempfile::tempdir().unwrap();
        let storage = tempfile::tempdir().unwrap();
        let _home = crate::history::redirect_test_orca_home(home.path());
        let agents = home.path().join("agents");
        std::fs::create_dir_all(&agents).unwrap();
        let path = agents.join("audit.md");
        std::fs::write(&path, "---\nname: audit\ndescription: Inspect source\nextends: code_reviewer\ntools: [read_file, grep, bash]\nmodel: deepseek-flash\n---\nOriginal immutable instructions.\n").unwrap();
        let mut config = config(SubagentConfig::default());
        config.subagents.inherited_tools = Some(vec!["read_file".into(), "subagent".into()]);
        let registry =
            TaskRegistry::new_persistent("custom-resume".into(), storage.path().to_path_buf())
                .unwrap();
        let result = execute_custom_fixture(
            &config,
            cwd.path(),
            &registry,
            serde_json::json!({"mode": "sync",
                "description": "inspect", "prompt": "First request", "subagent_type": "audit"
            }),
        );
        assert_eq!(
            result.status,
            tool_types::ToolStatus::Completed,
            "{:?}",
            result.error
        );
        let task_id = registry.list()[0].id.clone();
        let coordinator =
            crate::agent_continuation::ChildAgentCoordinator::new(registry.clone()).unwrap();
        let frozen = coordinator.prepared(&task_id).unwrap();
        assert!(frozen.compatibility.frozen_agent.is_some());
        assert_eq!(
            frozen.compatibility.isolation,
            crate::subagent::SubagentIsolation::None
        );
        let selector = frozen.continuation_id.to_string();
        drop(coordinator);
        drop(registry);

        for delete in [false, true] {
            if delete {
                std::fs::remove_file(&path).unwrap();
            } else {
                std::fs::write(&path, "---\nname: audit\ndescription: Changed\ntools: [bash]\nmodel: deepseek-v4-pro\n---\nChanged instructions.\n").unwrap();
            }
            let registry =
                TaskRegistry::new_persistent("custom-resume".into(), storage.path().to_path_buf())
                    .unwrap();
            let result = execute_custom_fixture(
                &config,
                cwd.path(),
                &registry,
                serde_json::json!({"mode": "sync",
                    "description": "continue", "prompt": "Continue the same conversation", "resume_from": selector
                }),
            );
            assert_eq!(
                result.status,
                tool_types::ToolStatus::Completed,
                "{:?}",
                result.error
            );
            let coordinator =
                crate::agent_continuation::ChildAgentCoordinator::new(registry).unwrap();
            assert_eq!(
                coordinator.prepared(&selector).unwrap().compatibility,
                frozen.compatibility
            );
        }

        let registry =
            TaskRegistry::new_persistent("custom-resume".into(), storage.path().to_path_buf())
                .unwrap();
        let result = execute_custom_fixture(
            &config,
            cwd.path(),
            &registry,
            serde_json::json!({"mode": "sync",
                "description": "conflict", "prompt": "Continue", "resume_from": selector,
                "model": "deepseek-v4-pro"
            }),
        );
        assert_eq!(result.status, tool_types::ToolStatus::Failed);
        assert!(
            result
                .error
                .as_deref()
                .unwrap()
                .contains("explicit model conflicts")
        );
        config.subagents.inherited_tools = Some(Vec::new());
        let result = execute_custom_fixture(
            &config,
            cwd.path(),
            &registry,
            serde_json::json!({"mode": "sync",
                "description": "narrowed", "prompt": "Continue", "resume_from": selector
            }),
        );
        assert_eq!(result.status, tool_types::ToolStatus::Failed);
        assert!(
            result
                .error
                .as_deref()
                .unwrap()
                .contains("parent tool policy narrowed")
        );
    }

    #[test]
    fn custom_agent_unknown_or_untrusted_is_rejected_before_execution() {
        let home = tempfile::tempdir().unwrap();
        let cwd = tempfile::tempdir().unwrap();
        let _home = crate::history::redirect_test_orca_home(home.path());
        let directory = cwd.path().join(".orca/agents");
        std::fs::create_dir_all(&directory).unwrap();
        std::fs::write(
            directory.join("audit.md"),
            "---\nname: audit\ndescription: Inspect\n---\nUntrusted.",
        )
        .unwrap();
        let config = config(SubagentConfig::default());
        let registry = TaskRegistry::new("custom-untrusted".into());
        for name in ["audit", "unknown", "../escape"] {
            let result = execute_custom_fixture(
                &config,
                cwd.path(),
                &registry,
                serde_json::json!({"mode": "sync",
                    "description": "inspect", "prompt": "Inspect", "subagent_type": name
                }),
            );
            assert_eq!(result.status, tool_types::ToolStatus::Failed);
            assert_eq!(
                result.terminal().started,
                tool_types::ToolInvocationStarted::No
            );
        }
        assert!(registry.list().is_empty());
    }

    fn receipt_child_executor<W: io::Write>(
        _config: &RunConfig,
        _request: &ChildAgentRequest,
        _runtime: &mut ChildAgentRuntime<'_, W>,
        _child_cost_tracker: &mut CostTracker,
    ) -> io::Result<ChildAgentResult> {
        Ok(ChildAgentResult {
            status: RunStatus::Success,
            final_message: Some("finished".to_string()),
            error: None,
            budget_usage: Some(orca_core::budget::BudgetUsage {
                turns: 2,
                tool_calls: 3,
                cost_usd_micros: 700,
                wall_time_ms: 0,
            }),
        })
    }

    #[test]
    fn batch_persistence_failure_preserves_completed_child_receipts() {
        let cwd = tempfile::tempdir().expect("temp cwd");
        let mut subagents = SubagentConfig::default();
        subagents.limits.max_running = 2;
        let config = config(subagents);
        let mut events = EventFactory::new("subagent-batch-receipt-survival".to_string());
        let mut sink = EventSink::new(FailThirdFlush::default(), OutputFormat::Text);
        let requests = vec![subagent_request("first"), subagent_request("second")];
        let instructions = ProjectInstructions::default();
        let memory = MemoryBlock::default();
        let mcp_registry = McpRegistry::default();
        let hooks = HookRunner::default();
        let mut cost_tracker = CostTracker::new(None);
        let cancel = CancelToken::new();
        let task_registry = TaskRegistry::new("subagent-batch-receipt-survival".to_string());
        let mut conversation = orca_core::conversation::Conversation::new();

        let (batch_result, receipts) =
            super::run_subagent_batch_tool_turn(super::RuntimeSubagentBatchToolTurnContext {
                request: super::RuntimeSubagentBatchToolTurnRequest {
                    config: &config,
                    cwd: cwd.path(),
                    tool_requests: &requests,
                    subagent_depth: 0,
                    child_budgets: Vec::new(),
                    emit_deltas: true,
                },
                io: super::RuntimeSubagentBatchToolTurnIo {
                    events: &mut events,
                    sink: &mut sink,
                    conversation: &mut conversation,
                    history_writer: None,
                    cost_tracker: &mut cost_tracker,
                },
                services: super::RuntimeSubagentBatchToolTurnServices {
                    instructions: &instructions,
                    memory: &memory,
                    mcp_registry: &mcp_registry,
                    hooks: &hooks,
                },
                runtime: super::RuntimeSubagentBatchToolTurnRuntime {
                    agent_catalog: None,
                    cancel: &cancel,
                    task_registry: &task_registry,
                    root_task_id: None,
                    parent_task_id: None,
                    workflow_ipc: None,
                    activity_ingress: None,
                    permission_handler: None,
                    agent_controller: None,
                },
                child_executor: receipt_child_executor::<std::io::Sink>,
            });
        let error = match batch_result {
            Err(error) => error,
            Ok(_) => panic!("third event flush should fail after recording terminals"),
        };
        assert!(error.to_string().contains("event consumer disconnected"));
        assert_eq!(
            receipts.len(),
            2,
            "the receipt vector survives the persistence failure"
        );
        assert_eq!(
            receipts[0],
            Some(orca_core::budget::BudgetUsage {
                turns: 2,
                tool_calls: 3,
                cost_usd_micros: 700,
                wall_time_ms: 0,
            }),
            "the completed child's consumed usage reaches the parent even when persistence fails"
        );
        assert_eq!(
            receipts[1], None,
            "a child that never started has no receipt"
        );
        assert!(matches!(
            &conversation.messages[0],
            orca_core::conversation::Message::Tool {
                terminal: Some(terminal),
                ..
            } if terminal.status == tool_types::ToolStatus::Completed
        ));
        assert!(matches!(
            &conversation.messages[1],
            orca_core::conversation::Message::Tool {
                terminal: Some(terminal),
                ..
            } if terminal.status == tool_types::ToolStatus::Failed
                && terminal.started == tool_types::ToolInvocationStarted::No
        ));
    }
}
