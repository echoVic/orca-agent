use std::io;
use std::path::Path;
use std::sync::Arc;

use orca_approval::ApprovalPolicy;
use orca_core::cancel::CancelToken;
use orca_core::config::RunConfig;
use orca_core::conversation::Conversation;
use orca_core::conversation::Message;
use orca_core::event_schema::{EventFactory, RunStatus};
use orca_core::event_sink::EventSink;
use orca_core::tool_types::{ToolRequest, ToolResult, ToolServiceUsage};
use orca_mcp::{McpElicitationHandler, McpRegistry};

use crate::agent_child::ChildAgentExecutor;
use crate::cost::CostTracker;
use crate::extension::RuntimeExtensionContext;
use crate::goal_actor::GoalRuntimeBinding;
use crate::hooks::HookRunner;
use crate::instructions::ProjectInstructions;
use crate::lifecycle::{
    RuntimeApprovalHandler, RuntimePermissionRequestHandler, RuntimeTaskActor,
    RuntimeUserInputHandler,
};
use crate::memory::MemoryBlock;
use crate::operation_context::OperationContext;
#[cfg(test)]
use crate::runtime_readonly_tool_turn::record_readonly_batch_results;
use crate::runtime_readonly_tool_turn::{
    RuntimeNetworkBatchContext, RuntimeReadonlyToolTurnContext, RuntimeReadonlyToolTurnIo,
    RuntimeReadonlyToolTurnRequest, RuntimeReadonlyToolTurnServices, run_readonly_tool_turn,
};
use crate::runtime_surface::{RuntimeProviderResponseIngress, RuntimeWorkflowLifecycleIngress};
use crate::runtime_tool_scheduler::{
    NetworkReadScheduling, RuntimeToolDispatch, RuntimeToolDispatchScheduler,
};
use crate::session::record_tool_result_for_agent;
use crate::step_context::{
    RuntimeSamplingRequestState, RuntimeStepContext, RuntimeToolResultRecordOutcome,
};
use crate::subagent_execution::{
    RuntimeSubagentBatchToolTurnContext, RuntimeSubagentBatchToolTurnIo,
    RuntimeSubagentBatchToolTurnRequest, RuntimeSubagentBatchToolTurnRuntime,
    RuntimeSubagentBatchToolTurnServices, run_subagent_batch_tool_turn,
};
use crate::tasks::TaskRegistry;
use crate::thread_store::SessionWriter;
use crate::tool_execution::{
    ToolExecutionContext, execute_tool_with_approval, is_semantic_commit_failure,
    semantic_commit_failure,
};
use crate::tool_invocation::reject_disallowed_child_tool;
use crate::tool_router::RuntimeToolTurnDisposition;
use crate::workflow::ipc::WorkflowIpcContext;
use crate::workflow::runner::SharedEventBuffer;
use crate::workflow_execution::BackgroundWorkflowRun;

pub(crate) enum ToolTurnOutcome {
    Continue,
    Return {
        status: RunStatus,
        error: Option<String>,
        /// Typed operation terminal when this turn ended in a budget stop
        /// (already committed to the journal by the operation context).
        terminal: Option<orca_core::budget::OperationTerminal>,
    },
}

pub(crate) struct RuntimeToolTurnsContext<'a, W: io::Write> {
    pub(crate) step_context: RuntimeStepContext<'a>,
    pub(crate) sampling_state: &'a mut RuntimeSamplingRequestState,
    pub(crate) operation: Option<&'a mut OperationContext>,
    pub(crate) io: RuntimeToolTurnsIo<'a, W>,
    pub(crate) tool_requests: &'a [ToolRequest],
    pub(crate) checkpoint_observer:
        Option<&'a dyn crate::child_agent_types::ChildAgentCheckpointSink>,
    pub(crate) executors: RuntimeToolTurnsExecutors,
}

pub(crate) struct RuntimeToolTurnsIo<'a, W: io::Write> {
    pub(crate) events: &'a mut EventFactory,
    pub(crate) sink: &'a mut EventSink<W>,
    pub(crate) conversation: &'a mut Conversation,
    pub(crate) history_writer: Option<&'a mut SessionWriter>,
    pub(crate) cost_tracker: &'a mut CostTracker,
    pub(crate) background_workflows: &'a mut Vec<BackgroundWorkflowRun>,
}

pub(crate) struct RuntimeToolTurnsExecutors {
    pub(crate) workflow_child_executor: ChildAgentExecutor<SharedEventBuffer>,
    pub(crate) batch_child_executor: ChildAgentExecutor<io::Sink>,
}

pub(crate) struct RuntimeNormalToolTurnContext<'a, W: io::Write> {
    pub(crate) sampling_state: &'a mut RuntimeSamplingRequestState,
    pub(crate) request: RuntimeNormalToolTurnRequest<'a>,
    pub(crate) io: RuntimeNormalToolTurnIo<'a, W>,
    pub(crate) services: RuntimeNormalToolTurnServices<'a>,
    pub(crate) runtime: RuntimeNormalToolTurnRuntime<'a>,
    pub(crate) interactions: RuntimeNormalToolTurnInteractions<'a>,
    pub(crate) extensions: Option<RuntimeExtensionContext<'a>>,
    pub(crate) executors: RuntimeNormalToolTurnExecutors,
}

pub(crate) struct RuntimeNormalToolTurnExecution {
    outcome: ToolTurnOutcome,
    event_error: Option<io::Error>,
    /// The subagent child's consumed budget receipt, when this tool ran a
    /// child agent that reported one.
    child_budget_usage: Option<orca_core::budget::BudgetUsage>,
    /// What the call paid a service for, apart from tokens, for the caller
    /// to charge.
    service_usage: ToolServiceUsage,
}

#[derive(Debug)]
pub(crate) struct RuntimeNormalToolTurnFailure {
    error: io::Error,
    child_budget_usage: Option<orca_core::budget::BudgetUsage>,
    /// What the call paid for when it ran before the failure; it is billed
    /// whatever happened afterwards.
    service_usage: ToolServiceUsage,
}

impl From<io::Error> for RuntimeNormalToolTurnFailure {
    fn from(error: io::Error) -> Self {
        Self {
            error,
            child_budget_usage: None,
            service_usage: ToolServiceUsage::default(),
        }
    }
}

pub(crate) struct RuntimeNormalToolTurnRequest<'a> {
    pub(crate) config: &'a RunConfig,
    pub(crate) cwd: &'a Path,
    pub(crate) tool_request: &'a ToolRequest,
    pub(crate) subagent_depth: u32,
    pub(crate) emit_deltas: bool,
    pub(crate) goal_mode: bool,
    pub(crate) headless: bool,
    pub(crate) policy: &'a ApprovalPolicy,
    pub(crate) root_task_id: Option<&'a str>,
    pub(crate) task_id: Option<&'a str>,
    /// Lease-derived budget bound for subagent children of this tool call.
    pub(crate) child_budget: Option<orca_core::budget::BudgetSpec>,
}

pub(crate) struct RuntimeNormalToolTurnIo<'a, W: io::Write> {
    pub(crate) events: &'a mut EventFactory,
    pub(crate) sink: &'a mut EventSink<W>,
    pub(crate) conversation: &'a mut Conversation,
    pub(crate) history_writer: Option<&'a mut SessionWriter>,
    pub(crate) cost_tracker: &'a mut CostTracker,
    pub(crate) background_workflows: &'a mut Vec<BackgroundWorkflowRun>,
}

pub(crate) struct RuntimeNormalToolTurnExecutors {
    pub(crate) subagent_child_executor: ChildAgentExecutor<io::Sink>,
    pub(crate) workflow_child_executor: ChildAgentExecutor<SharedEventBuffer>,
}

pub(crate) struct RuntimeNormalToolTurnServices<'a> {
    pub(crate) instructions: &'a ProjectInstructions,
    pub(crate) memory: &'a MemoryBlock,
    pub(crate) mcp_registry: &'a McpRegistry,
    pub(crate) hooks: &'a HookRunner,
}

pub(crate) struct RuntimeNormalToolTurnRuntime<'a> {
    pub(crate) cancel: &'a CancelToken,
    pub(crate) steer_handle: Option<&'a crate::lifecycle::ThreadSteerHandle>,
    pub(crate) task_registry: &'a TaskRegistry,
    pub(crate) workflow_ipc: Option<&'a WorkflowIpcContext>,
    pub(crate) workflow_lifecycle_ingress: Option<&'a dyn RuntimeWorkflowLifecycleIngress>,
    pub(crate) wait_for_background_workflows: bool,
}

pub(crate) struct RuntimeNormalToolTurnInteractions<'a> {
    pub(crate) approval_handler: Option<&'a (dyn RuntimeApprovalHandler + Send + Sync)>,
    pub(crate) permission_handler: Option<&'a (dyn RuntimePermissionRequestHandler + Send + Sync)>,
    pub(crate) permission_handler_owned:
        Option<Arc<dyn RuntimePermissionRequestHandler + Send + Sync>>,
    pub(crate) user_input_handler: Option<&'a dyn RuntimeUserInputHandler>,
    pub(crate) mcp_elicitation_handler: Option<&'a (dyn McpElicitationHandler + Send + Sync)>,
    pub(crate) provider_response_ingress: Option<&'a dyn RuntimeProviderResponseIngress>,
}

impl ToolTurnOutcome {
    #[cfg(test)]
    pub(crate) fn from_terminal(status: RunStatus, error: Option<String>) -> Self {
        Self::Return {
            status,
            error,
            terminal: None,
        }
    }

    pub(crate) fn from_record_outcome(outcome: RuntimeToolResultRecordOutcome) -> Self {
        match outcome {
            RuntimeToolResultRecordOutcome::Continue => Self::Continue,
            RuntimeToolResultRecordOutcome::Return { status, error } => Self::Return {
                status,
                error,
                terminal: None,
            },
        }
    }
}

fn subagent_budget_exhaustion_error(
    config: &RunConfig,
    tool_request: &ToolRequest,
    cost_tracker: &CostTracker,
) -> Option<String> {
    if tool_request.name != orca_core::tool_types::ToolName::Subagent {
        return None;
    }
    let max_cost_usd_micros = config.budget.max_cost_usd_micros?;
    let spent_usd_micros = crate::cost::usd_to_micros(cost_tracker.totals().estimated_cost_usd);
    (spent_usd_micros > max_cost_usd_micros).then(|| {
        format!(
            "budget stopped: estimated cost ${:.6} exceeded limit ${:.6}",
            spent_usd_micros as f64 / 1_000_000.0,
            max_cost_usd_micros as f64 / 1_000_000.0
        )
    })
}

/// Rejects a new child launch when the effective delegation policy is `off`.
///
/// Sibling tools that never started are settled by the normal rejection path.
/// Resuming an existing child stays allowed so results already produced remain
/// reachable, and `task_list` / `task_wait` / `task_stop` are unaffected.
fn reject_delegation_off(
    tool_request: &ToolRequest,
    delegation: orca_core::subagent_config::DelegationPolicy,
    subagent_depth: u32,
    max_depth: u32,
) -> Option<ToolResult> {
    if tool_request.name != orca_core::tool_types::ToolName::Subagent {
        return None;
    }
    let effective = delegation.for_child(subagent_depth, max_depth);
    if effective.allows_new_children() {
        return None;
    }
    let resuming = crate::subagent::extract_subagent_field(tool_request, "resume_from")
        .is_some_and(|selector| !selector.trim().is_empty());
    if resuming {
        return None;
    }
    // Say which rule stopped it. The depth limit and an explicitly disabled
    // policy are different facts, and only the first one is negotiable by
    // restructuring the work.
    let message = if subagent_depth >= max_depth {
        format!(
            "subagent max depth {max_depth} reached: this agent is already the deepest allowed \
             child and cannot start another; continue locally, ask the user, or resume an \
             existing child by id"
        )
    } else {
        "delegation policy is off: no new child agent may be started; continue locally, ask the \
         user, or resume an existing child by id"
            .to_string()
    };
    Some(ToolResult::invalid_input(tool_request, message))
}

#[cfg(test)]
pub(crate) fn terminal_tool_turn(status: RunStatus, error: Option<String>) -> ToolTurnOutcome {
    ToolTurnOutcome::from_terminal(status, error)
}

pub(crate) fn tool_start_boundary(
    config: &RunConfig,
    mcp_registry: &orca_mcp::McpRegistry,
    request: &ToolRequest,
) -> crate::agent_continuation::ToolBoundary {
    use orca_core::tool_types::ReplaySemantics;

    let registry = orca_tools::registry::tool_registry_for_session(
        Some(mcp_registry),
        &config.external_tools,
        config.tools.apply_patch,
        config.alarms,
    );
    let replay = registry
        .control_semantics(&request.name)
        .map(|control| control.replay)
        .unwrap_or(ReplaySemantics::IndeterminateAfterStart);
    match replay {
        ReplaySemantics::SafeToRetry => crate::agent_continuation::ToolBoundary::SafeToRetry {
            tool_call_id: Some(request.id.clone()),
        },
        ReplaySemantics::IdempotentWithKey => {
            let idempotency_key = request
                .raw_arguments
                .as_deref()
                .and_then(|raw| serde_json::from_str::<serde_json::Value>(raw).ok())
                .and_then(|arguments| {
                    [
                        "idempotency_key",
                        "idempotencyKey",
                        "request_id",
                        "requestId",
                    ]
                    .into_iter()
                    .find_map(|field| {
                        arguments
                            .get(field)
                            .and_then(serde_json::Value::as_str)
                            .filter(|value| !value.trim().is_empty())
                            .map(str::to_string)
                    })
                });
            match idempotency_key {
                Some(idempotency_key) => {
                    crate::agent_continuation::ToolBoundary::IdempotentWithKey {
                        tool_call_id: request.id.clone(),
                        idempotency_key,
                    }
                }
                None => crate::agent_continuation::ToolBoundary::Indeterminate {
                    tool_call_id: Some(request.id.clone()),
                    reason: "tool requires an idempotency key but none was persisted".to_string(),
                },
            }
        }
        ReplaySemantics::IndeterminateAfterStart => {
            crate::agent_continuation::ToolBoundary::Indeterminate {
                tool_call_id: Some(request.id.clone()),
                reason: format!(
                    "tool '{}' may have external side effects after start",
                    request.name.as_str()
                ),
            }
        }
    }
}

pub(crate) fn run_tool_turns<W: io::Write>(
    context: RuntimeToolTurnsContext<'_, W>,
) -> io::Result<ToolTurnOutcome> {
    let RuntimeToolTurnsContext {
        step_context,
        sampling_state,
        mut operation,
        io,
        tool_requests,
        checkpoint_observer,
        executors,
    } = context;
    let RuntimeToolTurnsExecutors {
        workflow_child_executor,
        batch_child_executor,
    } = executors;
    let RuntimeToolTurnsIo {
        events,
        sink,
        conversation,
        mut history_writer,
        cost_tracker,
        background_workflows,
    } = io;
    let (step_snapshot, extensions) = step_context.into_parts();
    let base_config = step_snapshot.config;
    let cwd = step_snapshot.turn_context.cwd;
    let tool_policy = step_snapshot.tool_policy;
    let execution_policy = step_snapshot.turn_context.execution_policy.cloned();
    let subagent_depth = step_snapshot.turn_context.subagent_depth;
    let subagent_type = step_snapshot.turn_context.subagent_type;
    let root_task_id = step_snapshot.turn_context.root_task_id;
    let parent_task_id = step_snapshot.turn_context.task_id.as_deref();
    let emit_deltas = step_snapshot.turn_context.emit_deltas;
    let turn_id = step_snapshot.turn_context.turn_id.as_str();
    let provider_response_ingress = step_snapshot.turn_context.provider_response_ingress();
    let workflow_lifecycle_ingress = step_snapshot.turn_context.workflow_lifecycle_ingress();
    let wait_for_background_workflows = step_snapshot.turn_context.wait_for_background_workflows;
    let initial_policy = step_snapshot.policy;
    let capabilities = step_snapshot.capabilities();
    let instructions = capabilities.instructions;
    let memory = capabilities.memory;
    let mcp_registry = capabilities.mcp_registry;
    let hooks = capabilities.hooks;
    let cancel = capabilities.cancel;
    let task_registry = capabilities.task_registry;
    let workflow_ipc = capabilities.workflow_ipc;
    let approval_handler = capabilities.approval_handler;
    let permission_handler = capabilities.permission_handler;
    let permission_handler_owned = step_snapshot.turn_context.permission_handler_owned();
    let user_input_handler = capabilities.user_input_handler;
    let mcp_elicitation_handler = capabilities.mcp_elicitation_handler;
    let mut sequential_read_window_end = 0;
    while let Some(tool_request) = sampling_state.current_tool_request(tool_requests) {
        // Capture one immutable execution-policy revision per dispatch. A user
        // confirmed policy change therefore affects the next tool admission,
        // while a tool that has already started keeps its original authority.
        let policy_snapshot = execution_policy
            .as_ref()
            .map(crate::runtime_execution_policy::RuntimeExecutionPolicyHandle::snapshot);
        let _policy_revision = policy_snapshot
            .as_ref()
            .map(crate::runtime_execution_policy::RuntimeExecutionPolicySnapshot::revision);
        let policy_config = policy_snapshot
            .as_ref()
            .map(crate::runtime_execution_policy::RuntimeExecutionPolicySnapshot::config)
            .unwrap_or(base_config);
        // Carry the root policy through both sync batches and detached workers.
        // Goal and workflow children must never inherit the exec capability.
        let headless_root = tool_policy.is_headless() && !tool_policy.is_goal_mode();
        let delegation_config = (tool_policy.allowed_tools().is_some()
            || policy_config.tools.headless_exec != headless_root)
            .then(|| {
                let mut config = policy_config.clone();
                if let Some(allowed) = tool_policy.allowed_tools() {
                    config.subagents.inherited_tools = Some(allowed.to_vec());
                }
                config.tools.headless_exec = headless_root;
                config
            });
        let config = delegation_config.as_ref().unwrap_or(policy_config);
        let current_policy = policy_snapshot
            .as_ref()
            .map(|_| crate::tool_execution::policy_for_tool_execution(config));
        let policy = current_policy.as_ref().unwrap_or(initial_policy);
        let event_registry = orca_tools::registry::tool_registry_for_session(
            Some(mcp_registry),
            &config.external_tools,
            config.tools.apply_patch,
            config.alarms,
        );

        if cancel.is_cancelled() {
            close_unstarted_tool_requests(
                sampling_state,
                tool_requests,
                &event_registry,
                events,
                sink,
                conversation,
                history_writer.as_deref_mut(),
                emit_deltas,
                provider_response_ingress,
                "the tool turn was cancelled before dispatch",
            )?;
            return Ok(ToolTurnOutcome::Return {
                status: RunStatus::Cancelled,
                error: Some("tool turn cancelled".to_string()),
                terminal: None,
            });
        }
        if !config.alarms.scheduled_run
            && let Some(result) = reject_delegation_off(
                tool_request,
                config.subagents.delegation,
                subagent_depth,
                config.subagents.max_depth,
            )
        {
            let event_error = emit_tool_terminal_events(
                events,
                sink,
                tool_request,
                &event_registry,
                &result,
                emit_deltas,
                provider_response_ingress,
            )
            .err();
            if let Some(error) = event_error.as_ref()
                && is_semantic_commit_failure(error)
            {
                return Err(io::Error::new(error.kind(), error.to_string()));
            }
            record_tool_result_for_agent(
                conversation,
                history_writer.as_deref_mut(),
                &result,
                emit_deltas,
            )?;
            sampling_state.advance_tool_cursor_one(tool_requests.len());
            if let Some(error) = event_error {
                return Err(error);
            }
            continue;
        }
        if let Some(result) = reject_disallowed_child_tool(
            tool_request,
            tool_policy,
            subagent_type,
            mcp_registry,
            config,
        ) {
            let error = result.error.clone();
            let event_error = emit_tool_terminal_events(
                events,
                sink,
                tool_request,
                &event_registry,
                &result,
                emit_deltas,
                provider_response_ingress,
            )
            .err();
            if let Some(error) = event_error.as_ref()
                && is_semantic_commit_failure(error)
            {
                return Err(io::Error::new(error.kind(), error.to_string()));
            }
            record_tool_result_for_agent(
                conversation,
                history_writer.as_deref_mut(),
                &result,
                emit_deltas,
            )?;
            sampling_state.advance_tool_cursor_one(tool_requests.len());
            if let Some(error) = event_error {
                return Err(error);
            }
            // A fork may show the parent's tools even under a narrower child role.
            if conversation.fork_prefix.is_some() {
                continue;
            }
            close_unstarted_tool_requests(
                sampling_state,
                tool_requests,
                &event_registry,
                events,
                sink,
                conversation,
                history_writer.as_deref_mut(),
                emit_deltas,
                provider_response_ingress,
                "an earlier sibling was rejected by the child tool policy",
            )?;
            return Ok(ToolTurnOutcome::Return {
                status: RunStatus::Failed,
                error,
                terminal: None,
            });
        }

        let remaining_tool_calls = remaining_tool_call_allowance(operation.as_deref());
        let operation_has_budget = operation
            .as_ref()
            .is_some_and(|operation| !operation.controller.spec().is_unlimited());
        let Some(dispatch) = RuntimeToolDispatchScheduler::new(config, subagent_depth)
            .with_parallel_limit(remaining_tool_calls)
            .with_network_sequential(
                operation_has_budget || !config.budget.to_spec().is_unlimited(),
            )
            .next_dispatch(
                sampling_state,
                tool_requests,
                Some(NetworkReadScheduling {
                    policy,
                    mcp_registry,
                    sequential_until: &mut sequential_read_window_end,
                    tool_allowed: &|request| {
                        reject_disallowed_child_tool(
                            request,
                            tool_policy,
                            subagent_type,
                            mcp_registry,
                            config,
                        )
                        .is_none()
                    },
                }),
            )
        else {
            break;
        };

        let dispatch_len = match &dispatch {
            RuntimeToolDispatch::Normal(_) => 1,
            RuntimeToolDispatch::SubagentBatch(window)
            | RuntimeToolDispatch::NetworkReadBatch(window)
            | RuntimeToolDispatch::ReadonlyBatch(window) => window.tool_requests().len(),
        };
        if crate::investigation_convergence::summary_prompt_present(conversation) {
            close_unstarted_tool_requests(
                sampling_state,
                tool_requests,
                &event_registry,
                events,
                sink,
                conversation,
                history_writer.as_deref_mut(),
                emit_deltas,
                provider_response_ingress,
                "the provider returned tool calls after the runtime disabled tools for the final report",
            )?;
            return Ok(ToolTurnOutcome::Return {
                status: RunStatus::Failed,
                error: Some(
                    "read-only investigation summary turn returned tool calls after tools were disabled"
                        .to_string(),
                ),
                terminal: None,
            });
        }
        if crate::investigation_convergence::applies(subagent_type)
            && operation.as_ref().is_some_and(|operation| {
                operation
                    .controller
                    .usage()
                    .tool_calls
                    .saturating_add(u32::try_from(dispatch_len).unwrap_or(u32::MAX))
                    > config.subagents.max_investigation_tool_calls.max(1)
            })
        {
            close_unstarted_tool_requests(
                sampling_state,
                tool_requests,
                &event_registry,
                events,
                sink,
                conversation,
                history_writer.as_deref_mut(),
                emit_deltas,
                provider_response_ingress,
                "the read-only investigation reached its evidence-gathering limit",
            )?;
            crate::investigation_convergence::ensure_summary_prompt(conversation);
            return Ok(ToolTurnOutcome::Continue);
        }

        // Admit every tool in this dispatch window against the operation
        // budget before any of them runs. Already-admitted calls are settled
        // as cancelled and the stop commits a real checkpoint + terminal to
        // the journal before surfacing.
        if let Some(operation) = operation.as_deref_mut() {
            let window_requests: Vec<&ToolRequest> = match &dispatch {
                RuntimeToolDispatch::Normal(request) => vec![*request],
                RuntimeToolDispatch::SubagentBatch(window)
                | RuntimeToolDispatch::NetworkReadBatch(window)
                | RuntimeToolDispatch::ReadonlyBatch(window) => {
                    window.tool_requests().iter().collect()
                }
            };
            let mut admitted_ids: Vec<String> = Vec::new();
            let mut stop = None;
            for request in window_requests {
                match operation.admit_tool_call(turn_id, &request.id, request.name.as_str()) {
                    Ok(Ok(())) => admitted_ids.push(request.id.clone()),
                    Ok(Err(s)) => {
                        stop = Some(s);
                        break;
                    }
                    Err(error) => return Err(error),
                }
            }
            if let Some(stop) = stop {
                for id in &admitted_ids {
                    operation.record_tool_completed(
                        turn_id,
                        id,
                        "cancelled",
                        Some("budget stopped before dispatch".to_string()),
                    )?;
                }
                // Settle every unstarted tool first (their conversation
                // results are the resume boundary), then commit the real
                // session boundary + journal checkpoint + terminal.
                close_unstarted_tool_requests(
                    sampling_state,
                    tool_requests,
                    &event_registry,
                    events,
                    sink,
                    conversation,
                    history_writer.as_deref_mut(),
                    emit_deltas,
                    provider_response_ingress,
                    "an earlier tool dispatch was stopped by the operation budget",
                )?;
                let terminal = operation.commit_budget_stop_with_boundary(
                    turn_id,
                    events.run_id(),
                    history_writer.as_deref_mut(),
                    &cost_tracker.totals(),
                    None,
                    stop,
                )?;
                return Ok(ToolTurnOutcome::Return {
                    status: RunStatus::Failed,
                    error: Some(format!(
                        "budget stopped: {} (turns={}, tool_calls={})",
                        stop.reason.as_str(),
                        stop.usage.turns,
                        stop.usage.tool_calls
                    )),
                    terminal: Some(terminal),
                });
            }
        }

        if let Some(observer) = checkpoint_observer {
            let window_requests: Vec<&ToolRequest> = match &dispatch {
                RuntimeToolDispatch::Normal(request) => vec![*request],
                RuntimeToolDispatch::SubagentBatch(window)
                | RuntimeToolDispatch::NetworkReadBatch(window)
                | RuntimeToolDispatch::ReadonlyBatch(window) => {
                    window.tool_requests().iter().collect()
                }
            };
            for request in window_requests {
                observer
                    .tool_boundary(tool_start_boundary(config, mcp_registry, request))
                    .map_err(|error| {
                        io::Error::other(format!(
                            "child tool boundary persistence failed [{}]: {error}",
                            error.contract_code()
                        ))
                    })?;
            }
        }

        if let RuntimeToolDispatch::SubagentBatch(dispatch_window) = dispatch {
            // Reserve ONE lease per batch child from the parent operation so
            // concurrent children can never double-spend it. The parent's
            // remaining capacity is partitioned evenly across the children
            // first, so the first child can never monopolize the whole
            // remainder; each child's effective spec still accounts for
            // every earlier child's outstanding reservation.
            let window_requests = dispatch_window.tool_requests();
            let mut child_leases: Vec<Option<crate::budget_controller::BudgetLease>> = Vec::new();
            let mut child_budgets: Vec<Option<orca_core::budget::BudgetSpec>> = Vec::new();
            if let Some(operation) = operation.as_deref_mut() {
                match operation
                    .controller
                    .child_leases(config.budget.to_spec(), window_requests.len())
                {
                    Ok(leases) => {
                        for lease in leases {
                            child_budgets.push(Some(*lease.spec()));
                            child_leases.push(Some(lease));
                        }
                    }
                    Err(stop) => {
                        // The parent has no capacity left for another
                        // child. Settle in journal order FIRST: granted
                        // leases, then every batch tool (all were admitted
                        // with committed tool.started) as cancelled, then
                        // the conversation, and only then the session
                        // boundary + operation terminal — a checkpoint can
                        // never precede open tool settlement.
                        for request in window_requests {
                            operation.record_tool_completed(
                                turn_id,
                                &request.id,
                                "cancelled",
                                Some("budget stopped before dispatch".to_string()),
                            )?;
                        }
                        close_unstarted_tool_requests(
                            sampling_state,
                            tool_requests,
                            &event_registry,
                            events,
                            sink,
                            conversation,
                            history_writer.as_deref_mut(),
                            emit_deltas,
                            provider_response_ingress,
                            "an earlier subagent dispatch was stopped by the operation budget",
                        )?;
                        let terminal = operation.commit_budget_stop_with_boundary(
                            turn_id,
                            events.run_id(),
                            history_writer.as_deref_mut(),
                            &cost_tracker.totals(),
                            None,
                            stop,
                        )?;
                        return Ok(ToolTurnOutcome::Return {
                            status: RunStatus::Failed,
                            error: Some(format!(
                                "budget stopped: {} (turns={}, tool_calls={})",
                                stop.reason.as_str(),
                                stop.usage.turns,
                                stop.usage.tool_calls
                            )),
                            terminal: Some(terminal),
                        });
                    }
                }
            }
            let batch_result = run_subagent_batch_tool_turn(RuntimeSubagentBatchToolTurnContext {
                request: RuntimeSubagentBatchToolTurnRequest {
                    config,
                    cwd,
                    tool_requests: dispatch_window.tool_requests(),
                    subagent_depth,
                    emit_deltas,
                    child_budgets,
                },
                io: RuntimeSubagentBatchToolTurnIo {
                    events,
                    sink,
                    conversation,
                    history_writer: history_writer.as_deref_mut(),
                    cost_tracker,
                },
                services: RuntimeSubagentBatchToolTurnServices {
                    instructions,
                    memory,
                    mcp_registry,
                    hooks,
                },
                runtime: RuntimeSubagentBatchToolTurnRuntime {
                    agent_catalog: extensions.map(|context| {
                        crate::subagent::session_agent_catalog(
                            config,
                            cwd,
                            mcp_registry,
                            context.stores().thread_store(),
                        )
                    }),
                    cancel,
                    task_registry,
                    root_task_id,
                    parent_task_id,
                    workflow_ipc,
                    permission_handler: permission_handler_owned.clone(),
                    activity_ingress: workflow_lifecycle_ingress
                        .and_then(|ingress| ingress.subagent_activity_ingress()),
                    agent_controller: extensions.and_then(|context| {
                        context
                            .stores()
                            .thread_store()
                            .get::<crate::agent_controller::AgentController>()
                    }),
                },
                child_executor: batch_child_executor,
            });
            // The cursor advances past the whole window before error
            // handling, so the unstarted-close below never double-records
            // children the batch already settled.
            sampling_state.advance_tool_cursor_to_window_end(&dispatch_window);
            let (batch_result, batch_receipts) = batch_result;
            let outcome = match batch_result {
                Ok(outcome) => outcome,
                Err(error) => {
                    // The batch failed; every granted lease still settles
                    // with its child's receipt so the parent charges exactly
                    // what each child consumed before the failure.
                    for (lease, receipt) in child_leases
                        .drain(..)
                        .flatten()
                        .zip(batch_receipts.into_iter())
                    {
                        settle_child_lease(&mut Some(lease), receipt, &mut operation)?;
                    }
                    close_unstarted_tool_requests(
                        sampling_state,
                        tool_requests,
                        &event_registry,
                        events,
                        sink,
                        conversation,
                        history_writer.as_deref_mut(),
                        emit_deltas,
                        provider_response_ingress,
                        "an earlier subagent batch ended after an event I/O error",
                    )?;
                    return Err(error);
                }
            };
            if let Some(operation) = operation.as_deref_mut() {
                for request in dispatch_window.tool_requests() {
                    operation.record_tool_completed(
                        turn_id,
                        &request.id,
                        conversation_tool_settlement(conversation, &request.id).0,
                        conversation_tool_settlement(conversation, &request.id).1,
                    )?;
                }
            }
            if matches!(outcome, ToolTurnOutcome::Return { .. }) {
                for (lease, receipt) in child_leases
                    .drain(..)
                    .flatten()
                    .zip(batch_receipts.into_iter())
                {
                    settle_child_lease(&mut Some(lease), receipt, &mut operation)?;
                }
                close_unstarted_tool_requests(
                    sampling_state,
                    tool_requests,
                    &event_registry,
                    events,
                    sink,
                    conversation,
                    history_writer.as_deref_mut(),
                    emit_deltas,
                    provider_response_ingress,
                    "an earlier sibling ended the tool turn",
                )?;
                return Ok(outcome);
            }
            for (lease, receipt) in child_leases
                .drain(..)
                .flatten()
                .zip(batch_receipts.into_iter())
            {
                settle_child_lease(&mut Some(lease), receipt, &mut operation)?;
            }
            continue;
        }

        let has_network_reads = matches!(dispatch, RuntimeToolDispatch::NetworkReadBatch(_));
        if let RuntimeToolDispatch::ReadonlyBatch(dispatch_window)
        | RuntimeToolDispatch::NetworkReadBatch(dispatch_window) = dispatch
        {
            let mut service_usage = Vec::new();
            let outcome = run_readonly_tool_turn(RuntimeReadonlyToolTurnContext {
                request: RuntimeReadonlyToolTurnRequest {
                    cwd,
                    workspace_read_root: config.tools.workspace_read_root.as_deref(),
                    tool_requests: dispatch_window.tool_requests(),
                    emit_deltas,
                    cancel,
                    output_truncation: config.tools.output_truncation,
                    max_parallel: config.tools.max_read_parallel,
                    network: has_network_reads.then_some(RuntimeNetworkBatchContext {
                        task_registry: Some(task_registry),
                        config,
                        policy,
                        permission_overlay: &sampling_state.permission_overlay,
                        service_usage: &mut service_usage,
                    }),
                },
                io: RuntimeReadonlyToolTurnIo {
                    events,
                    sink,
                    conversation,
                    history_writer: history_writer.as_deref_mut(),
                },
                services: RuntimeReadonlyToolTurnServices {
                    mcp_registry,
                    hooks,
                    provider_response_ingress,
                    task_registry: Some(task_registry),
                    root_task_id: parent_task_id.or(root_task_id),
                },
            });
            let mut usage_error = None;
            for (call_id, usage) in service_usage {
                let report_usage = emit_deltas && outcome.is_ok() && usage_error.is_none();
                if let Err(error) = charge_tool_service_usage(
                    usage,
                    &call_id,
                    cost_tracker,
                    operation.as_deref_mut(),
                    events,
                    sink,
                    history_writer.as_deref_mut(),
                    report_usage,
                ) && usage_error.is_none()
                {
                    usage_error = Some(error);
                }
            }
            let outcome = match outcome {
                Ok(outcome) => {
                    sampling_state.advance_tool_cursor_to_window_end(&dispatch_window);
                    outcome
                }
                Err(error) if is_semantic_commit_failure(&error) => return Err(error),
                Err(error) => {
                    sampling_state.advance_tool_cursor_to_window_end(&dispatch_window);
                    close_unstarted_tool_requests(
                        sampling_state,
                        tool_requests,
                        &event_registry,
                        events,
                        sink,
                        conversation,
                        history_writer.as_deref_mut(),
                        emit_deltas,
                        provider_response_ingress,
                        "an earlier read-only batch completed before an event I/O error",
                    )?;
                    return Err(error);
                }
            };
            if let Some(operation) = operation.as_deref_mut() {
                for request in dispatch_window.tool_requests() {
                    operation.record_tool_completed(
                        turn_id,
                        &request.id,
                        conversation_tool_settlement(conversation, &request.id).0,
                        conversation_tool_settlement(conversation, &request.id).1,
                    )?;
                }
            }
            if let Some(error) = usage_error {
                close_unstarted_tool_requests(
                    sampling_state,
                    tool_requests,
                    &event_registry,
                    events,
                    sink,
                    conversation,
                    history_writer.as_deref_mut(),
                    emit_deltas,
                    provider_response_ingress,
                    "an earlier tool batch completed before its fees could be reported",
                )?;
                return Err(error);
            }
            if matches!(outcome, ToolTurnOutcome::Return { .. }) {
                close_unstarted_tool_requests(
                    sampling_state,
                    tool_requests,
                    &event_registry,
                    events,
                    sink,
                    conversation,
                    history_writer.as_deref_mut(),
                    emit_deltas,
                    provider_response_ingress,
                    "an earlier sibling ended the tool turn",
                )?;
                return Ok(outcome);
            }
            continue;
        }

        let RuntimeToolDispatch::Normal(tool_request) = dispatch else {
            unreachable!("batch dispatches are handled before normal tool dispatch");
        };

        // Reserve the child budget from the parent operation for subagent
        // children of this tool call; the effective spec bounds the child and
        // settles back (RAII) once the tool settles. A refused lease is a
        // budget stop, never a silent fallback to an unbounded child.
        let budgeted_child = matches!(
            tool_request.name,
            orca_core::tool_types::ToolName::Subagent
                | orca_core::tool_types::ToolName::Workflow
                | orca_core::tool_types::ToolName::WorkflowDraftAction
        );
        let mut child_lease = if budgeted_child {
            let background = tool_request.name != orca_core::tool_types::ToolName::Subagent
                || crate::subagent::create_subagent_request(tool_request).mode
                    == crate::subagent::SubagentMode::Async;
            let siblings = tool_requests
                .iter()
                .skip_while(|request| request.id != tool_request.id)
                .filter(|request| {
                    matches!(
                        request.name,
                        orca_core::tool_types::ToolName::Subagent
                            | orca_core::tool_types::ToolName::Workflow
                            | orca_core::tool_types::ToolName::WorkflowDraftAction
                    )
                })
                .count()
                .max(1);
            let granted = match operation.as_deref_mut() {
                Some(operation) if background => Some(operation.background_child_lease(
                    config.budget.to_spec(),
                    siblings,
                    &tool_request.id,
                )?),
                Some(operation) => Some(operation.controller.child_lease(config.budget.to_spec())),
                None => None,
            };
            match granted {
                Some(Ok(lease)) => Some(lease),
                Some(Err(stop)) => {
                    // Settle in journal order: the admitted tool (committed
                    // tool.started) as cancelled, then the conversation, then
                    // the session boundary + terminal.
                    if let Some(operation) = operation.as_deref_mut() {
                        operation.record_tool_completed(
                            turn_id,
                            &tool_request.id,
                            "cancelled",
                            Some("budget stopped before dispatch".to_string()),
                        )?;
                    }
                    close_unstarted_tool_requests(
                        sampling_state,
                        tool_requests,
                        &event_registry,
                        events,
                        sink,
                        conversation,
                        history_writer.as_deref_mut(),
                        emit_deltas,
                        provider_response_ingress,
                        "an earlier subagent dispatch was stopped by the operation budget",
                    )?;
                    let terminal = if let Some(operation) = operation.as_deref_mut() {
                        operation.commit_budget_stop_with_boundary(
                            turn_id,
                            events.run_id(),
                            history_writer.as_deref_mut(),
                            &cost_tracker.totals(),
                            None,
                            stop,
                        )?
                    } else {
                        return Ok(ToolTurnOutcome::Return {
                            status: RunStatus::Failed,
                            error: Some(format!(
                                "budget stopped: {} (turns={}, tool_calls={})",
                                stop.reason.as_str(),
                                stop.usage.turns,
                                stop.usage.tool_calls
                            )),
                            terminal: None,
                        });
                    };
                    return Ok(ToolTurnOutcome::Return {
                        status: RunStatus::Failed,
                        error: Some(format!(
                            "budget stopped: {} (turns={}, tool_calls={})",
                            stop.reason.as_str(),
                            stop.usage.turns,
                            stop.usage.tool_calls
                        )),
                        terminal: Some(terminal),
                    });
                }
                None => None,
            }
        } else {
            None
        };

        if let Some(reservation) = child_lease
            .as_ref()
            .and_then(|lease| lease.durable_reservation())
        {
            task_registry.set_child_budget(
                parent_task_id.or(root_task_id),
                &tool_request.id,
                reservation.clone(),
            );
        }
        let execution = run_normal_tool_turn(RuntimeNormalToolTurnContext {
            sampling_state,
            request: RuntimeNormalToolTurnRequest {
                config,
                cwd,
                tool_request,
                subagent_depth,
                emit_deltas,
                goal_mode: tool_policy.is_goal_mode(),
                headless: tool_policy.is_headless(),
                policy,
                root_task_id: parent_task_id.or(root_task_id),
                task_id: parent_task_id,
                child_budget: child_lease.as_ref().map(|lease| *lease.spec()),
            },
            io: RuntimeNormalToolTurnIo {
                events,
                sink,
                conversation,
                history_writer: history_writer.as_deref_mut(),
                cost_tracker,
                background_workflows,
            },
            services: RuntimeNormalToolTurnServices {
                instructions,
                memory,
                mcp_registry,
                hooks,
            },
            runtime: RuntimeNormalToolTurnRuntime {
                cancel,
                steer_handle: step_snapshot.turn_context.steer_handle,
                task_registry,
                workflow_ipc,
                workflow_lifecycle_ingress,
                wait_for_background_workflows,
            },
            interactions: RuntimeNormalToolTurnInteractions {
                approval_handler,
                permission_handler,
                permission_handler_owned: permission_handler_owned.clone(),
                user_input_handler,
                mcp_elicitation_handler,
                provider_response_ingress,
            },
            extensions,
            executors: RuntimeNormalToolTurnExecutors {
                subagent_child_executor: batch_child_executor,
                workflow_child_executor,
            },
        });
        // Validation may reject before the submission consumes this trusted binding.
        task_registry.take_child_budget(parent_task_id.or(root_task_id), &tool_request.id);
        let execution = match execution {
            Ok(execution) => execution,
            Err(failure) => {
                settle_child_lease(&mut child_lease, failure.child_budget_usage, &mut operation)?;
                // The call ran before the failure, so what it paid for is
                // billed; the usage stream is skipped, since this path is
                // already leaving with an error.
                let _ = charge_tool_service_usage(
                    failure.service_usage,
                    &tool_request.id,
                    cost_tracker,
                    operation.as_deref_mut(),
                    events,
                    sink,
                    None,
                    false,
                );
                let error = failure.error;
                if is_semantic_commit_failure(&error) {
                    return Err(error);
                }
                if conversation_has_tool_result(conversation, &tool_request.id) {
                    sampling_state.advance_tool_cursor_one(tool_requests.len());
                    close_unstarted_tool_requests(
                        sampling_state,
                        tool_requests,
                        &event_registry,
                        events,
                        sink,
                        conversation,
                        history_writer.as_deref_mut(),
                        emit_deltas,
                        provider_response_ingress,
                        "an earlier tool result was recorded before persistence failed",
                    )?;
                    return Err(error);
                }
                let result = ToolResult::indeterminate(
                    tool_request,
                    format!(
                        "Tool invocation outcome is indeterminate after runtime I/O error: {error}. Inspect external state before retrying."
                    ),
                );
                emit_tool_terminal_events(
                    events,
                    sink,
                    tool_request,
                    &event_registry,
                    &result,
                    emit_deltas,
                    provider_response_ingress,
                )?;
                record_tool_result_for_agent(
                    conversation,
                    history_writer.as_deref_mut(),
                    &result,
                    emit_deltas,
                )?;
                if let Some(operation) = operation.as_deref_mut() {
                    operation.record_tool_completed(
                        turn_id,
                        &tool_request.id,
                        "indeterminate",
                        Some(result.error.clone().unwrap_or_default()),
                    )?;
                }
                sampling_state.advance_tool_cursor_one(tool_requests.len());
                close_unstarted_tool_requests(
                    sampling_state,
                    tool_requests,
                    &event_registry,
                    events,
                    sink,
                    conversation,
                    history_writer.as_deref_mut(),
                    emit_deltas,
                    provider_response_ingress,
                    "an earlier tool invocation ended after a runtime I/O error",
                )?;
                return Err(error);
            }
        };
        sampling_state.advance_tool_cursor_one(tool_requests.len());
        if let Some(error) = execution.event_error {
            settle_child_lease(
                &mut child_lease,
                execution.child_budget_usage,
                &mut operation,
            )?;
            let _ = charge_tool_service_usage(
                execution.service_usage,
                &tool_request.id,
                cost_tracker,
                operation.as_deref_mut(),
                events,
                sink,
                None,
                false,
            );
            close_unstarted_tool_requests(
                sampling_state,
                tool_requests,
                &event_registry,
                events,
                sink,
                conversation,
                history_writer.as_deref_mut(),
                emit_deltas,
                provider_response_ingress,
                "an earlier tool invocation completed before an event I/O error",
            )?;
            return Err(error);
        }
        let outcome = execution.outcome;
        if let Some(operation) = operation.as_deref_mut() {
            operation.record_tool_completed(
                turn_id,
                &tool_request.id,
                conversation_tool_settlement(conversation, &tool_request.id).0,
                conversation_tool_settlement(conversation, &tool_request.id).1,
            )?;
        }
        if let Err(error) = charge_tool_service_usage(
            execution.service_usage,
            &tool_request.id,
            cost_tracker,
            operation.as_deref_mut(),
            events,
            sink,
            history_writer.as_deref_mut(),
            emit_deltas,
        ) {
            // The fee is in the tracker and the journal; only reporting it
            // failed. As for any event I/O error, the calls that never
            // started still get a terminal result before the error returns.
            settle_child_lease(
                &mut child_lease,
                execution.child_budget_usage,
                &mut operation,
            )?;
            close_unstarted_tool_requests(
                sampling_state,
                tool_requests,
                &event_registry,
                events,
                sink,
                conversation,
                history_writer.as_deref_mut(),
                emit_deltas,
                provider_response_ingress,
                "an earlier tool invocation completed before its fee could be reported",
            )?;
            return Err(error);
        }
        if matches!(outcome, ToolTurnOutcome::Return { .. }) {
            settle_child_lease(
                &mut child_lease,
                execution.child_budget_usage,
                &mut operation,
            )?;
            close_unstarted_tool_requests(
                sampling_state,
                tool_requests,
                &event_registry,
                events,
                sink,
                conversation,
                history_writer.as_deref_mut(),
                emit_deltas,
                provider_response_ingress,
                "an earlier sibling ended the tool turn",
            )?;
            return Ok(outcome);
        }
        settle_child_lease(
            &mut child_lease,
            execution.child_budget_usage,
            &mut operation,
        )?;
    }

    Ok(ToolTurnOutcome::Continue)
}

pub(crate) fn remaining_tool_call_allowance(operation: Option<&OperationContext>) -> Option<usize> {
    operation.and_then(|operation| {
        operation.controller.spec().max_tool_calls.map(|limit| {
            usize::try_from(limit.saturating_sub(operation.controller.usage().tool_calls))
                .unwrap_or(usize::MAX)
        })
    })
}

/// Settles a child budget lease exactly once: the child's consumed usage
/// receipt (when the child reported one) merges into the parent operation and
/// the reservation returns to its pool. Safe to call repeatedly on every
/// branch exit; only the first call settles.
fn settle_child_lease(
    child_lease: &mut Option<crate::budget_controller::BudgetLease>,
    child_usage: Option<orca_core::budget::BudgetUsage>,
    operation: &mut Option<&mut OperationContext>,
) -> io::Result<()> {
    let Some(lease) = child_lease.take() else {
        return Ok(());
    };
    if let Some(reservation) = lease.durable_reservation() {
        reservation.refund_unsubmitted()?;
        if let Some(operation) = operation.as_deref_mut() {
            operation.refresh_child_budgets()?;
        }
        return Ok(());
    }
    let consumed = child_usage.unwrap_or_else(|| lease.finish());
    if let Some(operation) = operation.as_deref_mut() {
        // Merging past the parent's ceiling latches the parent stop; the
        // next turn admission surfaces it as a typed terminal.
        let _ = operation.merge_child_usage(consumed)?;
    }
    Ok(())
}

/// The final settlement label for a tool from the committed conversation
/// (the same source the tool events and recovery read), so the journal never
/// disagrees with the conversation about a tool's outcome.
fn conversation_tool_settlement(
    conversation: &Conversation,
    tool_call_id: &str,
) -> (&'static str, Option<String>) {
    conversation
        .messages
        .iter()
        .rev()
        .find_map(|message| match message {
            Message::Tool {
                tool_call_id: id,
                terminal: Some(terminal),
                ..
            } if id == tool_call_id => {
                Some((tool_status_label(&terminal.status), terminal.error.clone()))
            }
            _ => None,
        })
        .unwrap_or(("completed", None))
}

fn tool_status_label(status: &orca_core::tool_types::ToolStatus) -> &'static str {
    use orca_core::tool_types::ToolStatus;
    match status {
        ToolStatus::Completed => "completed",
        ToolStatus::Failed => "failed",
        ToolStatus::Indeterminate => "indeterminate",
        ToolStatus::Running => "running",
        ToolStatus::Denied => "denied",
        ToolStatus::Cancelled => "cancelled",
        ToolStatus::NotImplemented => "not_implemented",
    }
}

fn close_unstarted_tool_requests<W: io::Write>(
    sampling_state: &mut RuntimeSamplingRequestState,
    tool_requests: &[ToolRequest],
    event_registry: &orca_tools::registry::ToolRegistry,
    events: &mut EventFactory,
    sink: &mut EventSink<W>,
    conversation: &mut Conversation,
    mut history_writer: Option<&mut SessionWriter>,
    emit_deltas: bool,
    provider_response_ingress: Option<&dyn RuntimeProviderResponseIngress>,
    reason: &str,
) -> io::Result<()> {
    let pending_window =
        sampling_state.tool_dispatch_window(tool_requests, |requests, _| requests.len());
    let pending = pending_window.tool_requests();
    let results = pending
        .iter()
        .map(|tool_request| ToolResult::cancelled_before_start(tool_request, reason))
        .collect::<Vec<_>>();
    if results.is_empty() {
        return Ok(());
    }
    if let Some(ingress) = provider_response_ingress {
        ingress
            .commit_tool_results(&results)
            .map_err(semantic_commit_failure)?;
    }
    let mut first_error = None;
    for (tool_request, result) in pending.iter().zip(results.iter()) {
        if let Err(error) = emit_tool_terminal_events(
            events,
            sink,
            tool_request,
            event_registry,
            result,
            emit_deltas,
            None,
        ) && first_error.is_none()
        {
            first_error = Some(error);
        }
        if let Err(error) = record_tool_result_for_agent(
            conversation,
            history_writer.as_deref_mut(),
            result,
            emit_deltas,
        ) && first_error.is_none()
        {
            first_error = Some(error);
        }
        sampling_state.advance_tool_cursor_one(tool_requests.len());
    }
    match first_error {
        Some(error) => Err(error),
        None => Ok(()),
    }
}

fn conversation_has_tool_result(conversation: &Conversation, tool_call_id: &str) -> bool {
    conversation.messages.iter().rev().any(|message| {
        matches!(
            message,
            orca_core::conversation::Message::Tool {
                tool_call_id: recorded_id,
                ..
            } if recorded_id == tool_call_id
        )
    })
}

fn emit_tool_terminal_events<W: io::Write>(
    events: &mut EventFactory,
    sink: &mut EventSink<W>,
    request: &ToolRequest,
    event_registry: &orca_tools::registry::ToolRegistry,
    result: &ToolResult,
    emit_deltas: bool,
    provider_response_ingress: Option<&dyn RuntimeProviderResponseIngress>,
) -> io::Result<()> {
    if let Some(ingress) = provider_response_ingress {
        ingress
            .commit_tool_result(result)
            .map_err(semantic_commit_failure)?;
    }
    if !emit_deltas {
        return Ok(());
    }
    let requested = sink.emit(
        RuntimeTaskActor::tool_call_requested_event_with_registry_for(
            events,
            request,
            event_registry,
        ),
    );
    let completed = sink.emit(RuntimeTaskActor::tool_call_completed_event_for(
        events, request, result,
    ));
    requested.and(completed)
}

pub(crate) fn run_normal_tool_turn<W: io::Write>(
    context: RuntimeNormalToolTurnContext<'_, W>,
) -> Result<RuntimeNormalToolTurnExecution, RuntimeNormalToolTurnFailure> {
    let RuntimeNormalToolTurnContext {
        sampling_state,
        request,
        io,
        services,
        runtime,
        interactions,
        extensions,
        executors,
    } = context;
    let RuntimeNormalToolTurnRequest {
        config,
        cwd,
        tool_request,
        subagent_depth,
        emit_deltas,
        goal_mode,
        headless,
        policy,
        root_task_id,
        task_id,
        child_budget,
    } = request;
    let RuntimeNormalToolTurnExecutors {
        subagent_child_executor,
        workflow_child_executor,
    } = executors;
    let RuntimeNormalToolTurnIo {
        events,
        sink,
        conversation,
        mut history_writer,
        cost_tracker,
        background_workflows,
    } = io;
    let RuntimeNormalToolTurnServices {
        instructions,
        memory,
        mcp_registry,
        hooks,
    } = services;
    let RuntimeNormalToolTurnRuntime {
        cancel,
        steer_handle,
        task_registry,
        workflow_ipc,
        workflow_lifecycle_ingress,
        wait_for_background_workflows,
    } = runtime;
    let RuntimeNormalToolTurnInteractions {
        approval_handler,
        permission_handler,
        permission_handler_owned,
        user_input_handler,
        mcp_elicitation_handler,
        provider_response_ingress,
    } = interactions;
    if let Some(error) = subagent_budget_exhaustion_error(config, tool_request, cost_tracker) {
        let event_registry = orca_tools::registry::tool_registry_for_session(
            Some(mcp_registry),
            &config.external_tools,
            config.tools.apply_patch,
            config.alarms,
        );
        let result = ToolResult::failed_before_start(tool_request, error.clone(), None);
        let event_error = emit_tool_terminal_events(
            events,
            sink,
            tool_request,
            &event_registry,
            &result,
            emit_deltas,
            provider_response_ingress,
        )
        .err();
        sampling_state.record_normal_tool_result(
            conversation,
            history_writer.as_deref_mut(),
            tool_request,
            &result,
            RunStatus::Failed,
            emit_deltas,
        )?;
        return Ok(RuntimeNormalToolTurnExecution {
            outcome: ToolTurnOutcome::Return {
                status: RunStatus::Failed,
                error: Some(error),
                terminal: None,
            },
            event_error,
            child_budget_usage: None,
            service_usage: ToolServiceUsage::default(),
        });
    }
    let mut execution_context = ToolExecutionContext::new(cwd, subagent_depth, emit_deltas, policy)
        .with_parent_conversation(conversation)
        .with_goal_mode(goal_mode)
        .with_headless(headless)
        .with_root_task_id(root_task_id)
        .with_task_id(task_id)
        .with_steer_handle(steer_handle)
        .with_child_budget(child_budget)
        .with_services(instructions, memory, mcp_registry, hooks)
        .with_runtime(
            cost_tracker,
            cancel,
            task_registry,
            background_workflows,
            workflow_ipc,
        )
        .with_workflow_lifecycle(workflow_lifecycle_ingress, wait_for_background_workflows)
        .with_permission_overlay(sampling_state.permission_overlay_mut())
        .with_approval_handler(approval_handler)
        .with_permission_handler(permission_handler)
        .with_owned_permission_handler(permission_handler_owned)
        .with_user_input_handler(user_input_handler)
        .with_mcp_elicitation_handler(mcp_elicitation_handler)
        .with_provider_response_ingress(provider_response_ingress);
    if let Some(extensions) = extensions {
        execution_context =
            execution_context.with_extensions(extensions.registry(), extensions.stores());
        if let Some(binding) = extensions
            .stores()
            .thread_store()
            .get::<GoalRuntimeBinding>()
        {
            execution_context = execution_context.with_goal_runtime_binding((*binding).clone());
        }
    }
    let mut execution = execute_tool_with_approval(
        config,
        events,
        sink,
        tool_request,
        execution_context,
        subagent_child_executor,
        workflow_child_executor,
    )?;
    let child_budget_usage = execution.child_budget_usage;
    let service_usage = execution.result.service_usage;
    if execution
        .event_error
        .as_ref()
        .is_some_and(is_semantic_commit_failure)
    {
        return Err(RuntimeNormalToolTurnFailure {
            error: execution
                .event_error
                .take()
                .expect("semantic commit failure remains available"),
            child_budget_usage,
            service_usage,
        });
    }

    let budget_exhaustion = subagent_budget_exhaustion_error(config, tool_request, cost_tracker);
    let mut event_error = execution.event_error;
    let (record_outcome, committed) = sampling_state
        .record_normal_tool_result(
            conversation,
            history_writer.as_deref_mut(),
            tool_request,
            &execution.result,
            execution.status.clone(),
            emit_deltas,
        )
        .map_err(|error| RuntimeNormalToolTurnFailure {
            error,
            child_budget_usage,
            service_usage,
        })?;
    if committed
        && !execution.result.observed_shell_completions.is_empty()
        && let Some(service) = extensions.and_then(|extensions| {
            extensions
                .stores()
                .thread_store()
                .get::<crate::terminal_service::TerminalService>()
        })
    {
        service.observe_completions(execution.result.observed_shell_completions.clone());
    }
    if budget_exhaustion.is_some() {
        let totals = cost_tracker.totals();
        if emit_deltas {
            if let Err(error) = sink.emit(events.usage_updated(totals))
                && event_error.is_none()
            {
                event_error = Some(error);
            }
            if let Some(writer) = history_writer.as_deref_mut()
                && let Err(error) = writer.append_usage(totals)
                && event_error.is_none()
            {
                event_error = Some(error);
            }
        }
    }

    let outcome = if let Some(error) = budget_exhaustion {
        ToolTurnOutcome::Return {
            status: RunStatus::Failed,
            error: Some(error),
            terminal: None,
        }
    } else {
        if execution.disposition == RuntimeToolTurnDisposition::StopTurn {
            ToolTurnOutcome::Return {
                status: execution.status,
                error: execution.result.error.clone(),
                terminal: None,
            }
        } else {
            ToolTurnOutcome::from_record_outcome(record_outcome)
        }
    };
    record_root_task_output_truncation(
        task_registry,
        root_task_id,
        execution.result.truncated,
        events,
        sink,
    )
    .map_err(|error| RuntimeNormalToolTurnFailure {
        error,
        child_budget_usage,
        service_usage,
    })?;
    Ok(RuntimeNormalToolTurnExecution {
        outcome,
        event_error,
        child_budget_usage,
        service_usage,
    })
}

/// Prices what a tool call paid a service for, apart from tokens: the cost
/// goes into the tracker, the operation's cost budget and the usage stream.
/// The call has already run, so a budget the fee passes stops the run at the
/// next turn or tool admission, as a provider response's cost does.
#[allow(clippy::too_many_arguments)]
pub(crate) fn charge_tool_service_usage<W: io::Write>(
    usage: ToolServiceUsage,
    tool_call_id: &str,
    cost_tracker: &mut CostTracker,
    operation: Option<&mut OperationContext>,
    events: &mut EventFactory,
    sink: &mut EventSink<W>,
    history_writer: Option<&mut SessionWriter>,
    emit_deltas: bool,
) -> io::Result<()> {
    if usage.is_empty() {
        return Ok(());
    }
    let spent_before = crate::cost::usd_to_micros(cost_tracker.totals().estimated_cost_usd);
    let totals = cost_tracker.add_service_usage(usage);
    let delta = crate::cost::usd_to_micros(totals.estimated_cost_usd).saturating_sub(spent_before);
    if delta > 0
        && let Some(operation) = operation
    {
        // Every call is a bill of its own, as every image analysis is.
        let accounting_id = format!(
            "tool-service:{tool_call_id}:{}",
            orca_core::thread_identity::ConversationItemId::new()
        );
        // A stop latches in the controller; the next admission reports it.
        let _ = operation.record_cost_usd_micros(delta, &accounting_id)?;
    }
    if emit_deltas {
        sink.emit(events.usage_updated(totals))?;
        if let Some(writer) = history_writer {
            writer.append_usage(totals)?;
        }
    }
    Ok(())
}

pub(crate) fn record_root_task_output_truncation<W: io::Write>(
    task_registry: &TaskRegistry,
    root_task_id: Option<&str>,
    truncated: bool,
    events: &mut EventFactory,
    sink: &mut EventSink<W>,
) -> io::Result<()> {
    if !truncated {
        return Ok(());
    }
    let Some(task_id) = root_task_id else {
        return Ok(());
    };
    task_registry
        .mark_output_truncated(task_id)
        .map_err(io::Error::other)?;
    let task = task_registry.summary(task_id).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::NotFound,
            format!("root task '{task_id}' disappeared after recording output truncation"),
        )
    })?;
    sink.emit(events.task_status_updated(&task))
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::io;
    use std::time::{Duration, Instant};

    use orca_core::approval_rules::PermissionRules;
    use orca_core::approval_types::{ActionKind, ApprovalMode};
    use orca_core::config::{
        HistoryMode, ModelRuntimeConfig, OutputFormat, ProviderKind, RunConfig, ThemeName,
        ToolConfig, WorkflowConfig,
    };
    use orca_core::conversation::{Conversation, Message};
    use orca_core::event_schema::{EventFactory, RunStatus};
    use orca_core::event_sink::EventSink;
    use orca_core::external_config::ExternalToolConfig;
    use orca_core::hook_types::{HookConfig, HookEvent};
    use orca_core::model::ModelSelection;
    use orca_core::provider_types::Usage;
    use orca_core::subagent_config::SubagentConfig;
    use orca_core::tool_types::{
        ToolInvocationStarted, ToolName, ToolRequest, ToolResult, ToolStatus,
    };
    use serde_json::json;

    use super::*;
    use crate::agent_child::{ChildAgentRequest, ChildAgentResult, ChildAgentRuntime};
    use crate::hooks::HookRunner;
    use crate::tool_execution::policy_for_tool_execution;
    use crate::tool_invocation::AgentToolPolicyContext;

    #[derive(Debug)]
    struct FailingToolResultIngress;

    impl RuntimeProviderResponseIngress for FailingToolResultIngress {
        fn commit_response(
            &self,
            _response: &mut crate::model_response::RuntimeModelResponse,
        ) -> io::Result<()> {
            Ok(())
        }

        fn commit_provider_step(
            &self,
            _identity: &orca_core::thread_item_projection::ModelResponseIdentity,
            _step: &orca_core::provider_types::ProviderStep,
        ) -> io::Result<()> {
            Ok(())
        }

        fn commit_tool_results(&self, _results: &[ToolResult]) -> io::Result<()> {
            Err(io::Error::other("semantic ledger unavailable"))
        }
    }

    #[test]
    fn semantic_commit_failure_precedes_closed_sibling_history_recording() {
        let request = ToolRequest {
            id: "pending-1".to_string(),
            name: ToolName::Bash,
            action: ActionKind::Shell,
            target: Some("printf pending".to_string()),
            raw_arguments: Some(r#"{"command":"printf pending"}"#.to_string()),
        };
        let mut sampling_state = RuntimeSamplingRequestState::new();
        let mut events = EventFactory::new("semantic-before-history".to_string());
        let mut sink = EventSink::new(Vec::new(), OutputFormat::Jsonl);
        let mut conversation = Conversation::new();

        let error = close_unstarted_tool_requests(
            &mut sampling_state,
            std::slice::from_ref(&request),
            orca_tools::registry::default_tool_registry(),
            &mut events,
            &mut sink,
            &mut conversation,
            None,
            true,
            Some(&FailingToolResultIngress),
            "test terminalization",
        )
        .expect_err("semantic failure must stop before history recording");

        assert!(is_semantic_commit_failure(&error));
        assert_eq!(sampling_state.tool_cursor_position(), 0);
        assert!(!conversation_has_tool_result(&conversation, &request.id));
    }

    #[test]
    fn closing_zero_siblings_skips_semantic_commit() {
        let request = ToolRequest {
            id: "already-finished".to_string(),
            name: ToolName::Bash,
            action: ActionKind::Shell,
            target: Some("printf done".to_string()),
            raw_arguments: Some(r#"{"command":"printf done"}"#.to_string()),
        };
        let mut sampling_state = RuntimeSamplingRequestState::new();
        sampling_state.advance_tool_cursor_one(1);
        let mut events = EventFactory::new("zero-sibling-close".to_string());
        let mut sink = EventSink::new(Vec::new(), OutputFormat::Jsonl);
        let mut conversation = Conversation::new();

        close_unstarted_tool_requests(
            &mut sampling_state,
            std::slice::from_ref(&request),
            orca_tools::registry::default_tool_registry(),
            &mut events,
            &mut sink,
            &mut conversation,
            None,
            true,
            Some(&FailingToolResultIngress),
            "nothing remains",
        )
        .expect("an empty sibling set must not reach semantic ingress");

        assert_eq!(sampling_state.tool_cursor_position(), 1);
        assert!(conversation.messages.is_empty());
    }

    #[test]
    fn truncated_tool_output_marks_root_task_and_emits_visible_summary() {
        let registry = TaskRegistry::new("truncation-root".to_string());
        let task = registry.create_main_session("read a large file".to_string());
        registry.mark_running(&task.id).expect("root task running");
        let mut events = EventFactory::new("truncation-root".to_string());
        let mut output = Vec::new();
        let mut sink = EventSink::new(&mut output, OutputFormat::Jsonl);

        record_root_task_output_truncation(&registry, Some(&task.id), true, &mut events, &mut sink)
            .expect("record truncation");

        let summary = registry.summary(&task.id).expect("root task summary");
        assert!(summary.output_truncated);
        drop(sink);
        assert!(
            String::from_utf8(output)
                .expect("event output")
                .contains("outputTruncated")
        );
    }

    fn parsed_events(output: Vec<u8>) -> Vec<serde_json::Value> {
        String::from_utf8(output)
            .expect("event output")
            .lines()
            .map(|line| serde_json::from_str(line).expect("a JSON event"))
            .collect()
    }

    /// $0.0045 of DeepSeek tool fees.
    fn a_searches_fetch_and_ocr_fee() -> orca_core::tool_types::ToolServiceUsage {
        orca_core::tool_types::ToolServiceUsage {
            deepseek_searches: 2,
            deepseek_fetches: 1,
            deepseek_ocr_pages: 10,
        }
    }

    fn tool_service_accounting_ids(operation: &OperationContext) -> Vec<String> {
        operation
            .journal
            .committed()
            .iter()
            .filter_map(|record| match record {
                crate::execution_journal::JournalRecord::BudgetUsage {
                    accounting_id: Some(id),
                    ..
                } if id.starts_with("tool-service:") => Some(id.clone()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn tool_service_usage_is_charged_to_tracker_budget_and_usage_stream() {
        let mut operation = OperationContext::for_tests(
            orca_core::budget::BudgetSpec {
                max_cost_usd_micros: Some(1_000_000),
                ..orca_core::budget::BudgetSpec::default()
            },
            "op-tool-service",
        );
        let mut cost_tracker = CostTracker::new(None);
        let mut events = EventFactory::new("tool-service".to_string());
        let mut output = Vec::new();
        let mut sink = EventSink::new(&mut output, OutputFormat::Jsonl);

        charge_tool_service_usage(
            a_searches_fetch_and_ocr_fee(),
            "call-1",
            &mut cost_tracker,
            Some(&mut operation),
            &mut events,
            &mut sink,
            None,
            true,
        )
        .expect("charge the fee");
        drop(sink);

        let total = cost_tracker.totals().estimated_cost_usd;
        assert!((total - 0.0045).abs() < 1e-12, "{total}");
        assert_eq!(operation.controller.usage().cost_usd_micros, 4_500);
        let usage_events = parsed_events(output)
            .into_iter()
            .filter(|event| event["type"] == "usage.updated")
            .collect::<Vec<_>>();
        assert_eq!(usage_events.len(), 1, "{usage_events:?}");
        let reported = usage_events[0]["payload"]["estimated_cost_usd"]
            .as_f64()
            .expect("a cost");
        assert!((reported - 0.0045).abs() < 1e-12, "{reported}");
        let ids = tool_service_accounting_ids(&operation);
        assert_eq!(ids.len(), 1, "{ids:?}");
        assert!(ids[0].starts_with("tool-service:call-1:"), "{ids:?}");
    }

    #[test]
    fn the_usage_stream_lists_tool_fees_apart_from_the_total() {
        let mut cost_tracker = CostTracker::new(None);
        let mut events = EventFactory::new("tool-service".to_string());
        let mut output = Vec::new();
        let mut sink = EventSink::new(&mut output, OutputFormat::Jsonl);

        charge_tool_service_usage(
            a_searches_fetch_and_ocr_fee(),
            "call-1",
            &mut cost_tracker,
            None,
            &mut events,
            &mut sink,
            None,
            true,
        )
        .expect("charge the fee");
        drop(sink);

        let usage_events = parsed_events(output)
            .into_iter()
            .filter(|event| event["type"] == "usage.updated")
            .collect::<Vec<_>>();
        assert_eq!(usage_events.len(), 1, "{usage_events:?}");
        let payload = &usage_events[0]["payload"];
        let fees = payload["service_cost_usd"].as_f64().expect("the fees");
        assert!((fees - 0.0045).abs() < 1e-12, "{payload}");
        assert_eq!(
            payload["service_usage"]["deepseek_searches"], 2,
            "{payload}"
        );
        assert_eq!(payload["service_usage"]["deepseek_fetches"], 1, "{payload}");
        assert_eq!(
            payload["service_usage"]["deepseek_ocr_pages"], 10,
            "{payload}"
        );
    }

    #[test]
    fn empty_service_usage_charges_nothing() {
        let mut operation = OperationContext::for_tests(
            orca_core::budget::BudgetSpec::default(),
            "op-no-tool-service",
        );
        let mut cost_tracker = CostTracker::new(None);
        let mut events = EventFactory::new("no-tool-service".to_string());
        let mut output = Vec::new();
        let mut sink = EventSink::new(&mut output, OutputFormat::Jsonl);

        charge_tool_service_usage(
            orca_core::tool_types::ToolServiceUsage::default(),
            "call-1",
            &mut cost_tracker,
            Some(&mut operation),
            &mut events,
            &mut sink,
            None,
            true,
        )
        .expect("nothing to charge");
        drop(sink);

        assert_eq!(cost_tracker.totals().estimated_cost_usd, 0.0);
        assert!(parsed_events(output).is_empty());
        assert!(tool_service_accounting_ids(&operation).is_empty());
    }

    #[test]
    fn a_service_fee_over_the_budget_stops_the_next_tool_admission() {
        let mut operation = OperationContext::for_tests(
            orca_core::budget::BudgetSpec {
                max_cost_usd_micros: Some(1_000),
                ..orca_core::budget::BudgetSpec::default()
            },
            "op-tool-service-over-budget",
        );
        let mut cost_tracker = CostTracker::new(None);
        let mut events = EventFactory::new("tool-service-over-budget".to_string());
        let mut sink = EventSink::new(Vec::new(), OutputFormat::Jsonl);

        // The call already ran, so its 4,500 micros are recorded even though
        // they pass the 1,000-micro budget.
        charge_tool_service_usage(
            a_searches_fetch_and_ocr_fee(),
            "call-1",
            &mut cost_tracker,
            Some(&mut operation),
            &mut events,
            &mut sink,
            None,
            true,
        )
        .expect("charge the fee");

        let admission = operation
            .admit_tool_call("turn-1", "call-2", "web_search")
            .expect("journal ok");
        let stop = admission.expect_err("the fee used up the budget");
        assert!(
            matches!(
                stop.reason,
                orca_core::budget::StopReason::CostBudget {
                    max_cost_usd_micros: 1_000
                }
            ),
            "{:?}",
            stop.reason
        );
    }

    /// A normal-tool handler that answers every call as a DeepSeek search
    /// that returned results, so DeepSeek billed it.
    struct BilledSearchHandler;

    impl crate::runtime_tool_call::RuntimeNormalToolHandler for BilledSearchHandler {
        fn execute(
            &self,
            invocation: &crate::runtime_tool_call::RuntimeNormalToolInvocation,
            _context: &mut crate::runtime_tool_call::RuntimeNormalToolWorkerContext<'_>,
        ) -> ToolResult {
            ToolResult::completed(
                &invocation.request,
                "1. T\nS\nhttps://example.com/".into(),
                false,
            )
            .with_service_usage(orca_core::tool_types::ToolServiceUsage {
                deepseek_searches: 1,
                ..orca_core::tool_types::ToolServiceUsage::default()
            })
        }
    }

    fn web_search_request(id: &str) -> ToolRequest {
        ToolRequest {
            id: id.to_string(),
            name: ToolName::WebSearch,
            action: ActionKind::Network,
            target: None,
            raw_arguments: Some(r#"{"query":"rust"}"#.to_string()),
        }
    }

    /// Runs one tool turn over `requests` as the provider turn does, with
    /// every normal tool answered by [`BilledSearchHandler`].
    fn run_billed_tool_turn<W: io::Write>(
        requests: &[ToolRequest],
        sink: &mut EventSink<W>,
        operation: Option<&mut OperationContext>,
        cost_tracker: &mut CostTracker,
        conversation: &mut Conversation,
    ) -> io::Result<ToolTurnOutcome> {
        let cwd = tempfile::tempdir().expect("cwd");
        let mut config = config_with_external(Vec::new());
        config.approval_mode = ApprovalMode::FullAuto;
        config.output_format = OutputFormat::Jsonl;
        config.tools.max_read_parallel = 1;
        let mut events = EventFactory::new("tool-turn-billed".to_string());
        let instructions = ProjectInstructions::default();
        let memory = MemoryBlock::default();
        let mcp_registry = McpRegistry::default();
        let hooks = HookRunner::default();
        let cancel = CancelToken::new();
        let task_registry = TaskRegistry::new("tool-turn-billed".to_string());
        let mut background_workflows = Vec::new();
        let mut sampling_state = RuntimeSamplingRequestState::new();
        let policy = policy_for_tool_execution(&config);
        let step_context = RuntimeStepContext::new(
            &config,
            cwd.path(),
            AgentToolPolicyContext::unrestricted(),
            0,
            true,
            &policy,
            &instructions,
            &memory,
            &mcp_registry,
            &hooks,
            &cancel,
            &task_registry,
            None,
            None,
            None,
            None,
            None,
        );
        crate::runtime_tool_call::with_test_normal_handler(Arc::new(BilledSearchHandler), || {
            run_tool_turns(RuntimeToolTurnsContext {
                step_context,
                sampling_state: &mut sampling_state,
                operation,
                io: RuntimeToolTurnsIo {
                    events: &mut events,
                    sink,
                    conversation,
                    history_writer: None,
                    cost_tracker,
                    background_workflows: &mut background_workflows,
                },
                tool_requests: requests,
                checkpoint_observer: None,
                executors: RuntimeToolTurnsExecutors {
                    workflow_child_executor: unused_child_executor::<SharedEventBuffer>,
                    batch_child_executor: unused_child_executor::<io::Sink>,
                },
            })
        })
    }

    mod scheduler_network {
        use super::*;
        use std::io::{BufRead, BufReader, Read, Write};
        use std::net::{TcpListener, TcpStream};
        use std::sync::Mutex;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::thread;

        use crate::runtime_tool_call::{
            RuntimeNormalToolHandler, RuntimeNormalToolInvocation, RuntimeNormalToolWorkerContext,
            with_test_normal_handler,
        };
        use orca_core::approval_types::{ApprovalDecision, ApprovalRequest, ApprovalResolution};

        const DELAY: Duration = Duration::from_millis(300);

        struct LocalFetch {
            address: std::net::SocketAddr,
        }

        impl RuntimeNormalToolHandler for LocalFetch {
            fn execute(
                &self,
                invocation: &RuntimeNormalToolInvocation,
                context: &mut RuntimeNormalToolWorkerContext<'_>,
            ) -> ToolResult {
                if invocation.request.name != ToolName::WebFetch {
                    return crate::runtime_normal_tool::execute_runtime_normal_tool(
                        invocation, context,
                    );
                }
                let request = &invocation.request;
                let mut stream = TcpStream::connect(self.address).unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                write!(
                    stream,
                    "GET /{} HTTP/1.1\r\nHost: {}\r\nConnection: close\r\n\r\n",
                    request.id, self.address
                )
                .unwrap();
                let mut response = String::new();
                stream.read_to_string(&mut response).unwrap();
                let (headers, body) = response.split_once("\r\n\r\n").unwrap();
                if request.id == "indeterminate" {
                    ToolResult::indeterminate(request, "fixture outcome unknown")
                } else if headers.starts_with("HTTP/1.1 200") {
                    ToolResult::completed(request, body.to_string(), false).with_service_usage(
                        ToolServiceUsage {
                            deepseek_fetches: 1,
                            ..Default::default()
                        },
                    )
                } else {
                    ToolResult::failed(request, body, None)
                }
            }
        }

        #[derive(Default)]
        struct Approvals(Mutex<Vec<String>>);

        impl RuntimeApprovalHandler for Approvals {
            fn resolve_interactive(
                &self,
                approval: &ApprovalRequest,
                request: &ToolRequest,
            ) -> io::Result<ApprovalResolution> {
                self.0.lock().unwrap().push(request.id.clone());
                Ok(ApprovalResolution {
                    id: approval.id.clone(),
                    decision: ApprovalDecision::Allow,
                    reason: "test approval".to_string(),
                })
            }
        }

        fn run_fetches(
            config: RunConfig,
            requests: &[ToolRequest],
            failed_id: Option<&'static str>,
        ) -> (Conversation, Duration, usize, Vec<String>) {
            let cwd = tempfile::tempdir().unwrap();
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let address = listener.local_addr().unwrap();
            listener.set_nonblocking(true).unwrap();
            let count = requests
                .iter()
                .filter(|request| request.name == ToolName::WebFetch)
                .count();
            let active = Arc::new(AtomicUsize::new(0));
            let peak = Arc::new(AtomicUsize::new(0));
            let server_peak = Arc::clone(&peak);
            let server = thread::spawn(move || {
                let deadline = Instant::now() + Duration::from_secs(5);
                thread::scope(|scope| {
                    let mut accepted = 0;
                    while accepted < count {
                        let mut stream = match listener.accept() {
                            Ok((stream, _)) => stream,
                            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                                assert!(
                                    Instant::now() < deadline,
                                    "fetch did not reach the fixture"
                                );
                                thread::sleep(Duration::from_millis(2));
                                continue;
                            }
                            Err(error) => panic!("fixture accept: {error}"),
                        };
                        stream
                            .set_nonblocking(false)
                            .expect("set fixture stream to blocking mode");
                        stream
                            .set_read_timeout(Some(Duration::from_secs(5)))
                            .expect("set fixture request read timeout");
                        accepted += 1;
                        let active = &active;
                        let peak = &server_peak;
                        scope.spawn(move || {
                            let mut reader = BufReader::new(&stream);
                            let mut line = String::new();
                            reader
                                .read_line(&mut line)
                                .expect("read fixture request line");
                            let id = line.split_whitespace().nth(1).unwrap().trim_start_matches('/').to_string();
                            loop {
                                line.clear();
                                if reader
                                    .read_line(&mut line)
                                    .expect("read fixture request header")
                                    == 0
                                    || line == "\r\n"
                                {
                                    break;
                                }
                            }
                            let now = active.fetch_add(1, Ordering::SeqCst) + 1;
                            peak.fetch_max(now, Ordering::SeqCst);
                            thread::sleep(if id == "a" { DELAY } else { DELAY - Duration::from_millis(50) });
                            active.fetch_sub(1, Ordering::SeqCst);
                            let status = if failed_id == Some(id.as_str()) { "404 Not Found" } else { "200 OK" };
                            write!(stream, "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{id}", id.len()).unwrap();
                        });
                    }
                });
            });

            let mut events = EventFactory::new("network-batch".to_string());
            let mut conversation = Conversation::new();
            let mut cost_tracker = CostTracker::new(None);
            let mut sink = EventSink::new(Vec::new(), OutputFormat::Jsonl);
            let policy = policy_for_tool_execution(&config);
            let approvals = Approvals::default();
            let instructions = ProjectInstructions::default();
            let memory = MemoryBlock::default();
            let registry = McpRegistry::default();
            let hooks = HookRunner::default();
            let cancel = CancelToken::new();
            let tasks = TaskRegistry::new("network-batch".to_string());
            let step = RuntimeStepContext::new(
                &config,
                cwd.path(),
                AgentToolPolicyContext::unrestricted(),
                0,
                true,
                &policy,
                &instructions,
                &memory,
                &registry,
                &hooks,
                &cancel,
                &tasks,
                None,
                Some(&approvals),
                None,
                None,
                None,
            );
            let start = Instant::now();
            let outcome = with_test_normal_handler(Arc::new(LocalFetch { address }), || {
                run_tool_turns(RuntimeToolTurnsContext {
                    step_context: step,
                    sampling_state: &mut RuntimeSamplingRequestState::new(),
                    operation: None,
                    io: RuntimeToolTurnsIo {
                        events: &mut events,
                        sink: &mut sink,
                        conversation: &mut conversation,
                        history_writer: None,
                        cost_tracker: &mut cost_tracker,
                        background_workflows: &mut Vec::new(),
                    },
                    tool_requests: requests,
                    checkpoint_observer: None,
                    executors: RuntimeToolTurnsExecutors {
                        workflow_child_executor: unused_child_executor::<SharedEventBuffer>,
                        batch_child_executor: unused_child_executor::<io::Sink>,
                    },
                })
            })
            .unwrap();
            let elapsed = start.elapsed();
            server.join().unwrap();
            if failed_id == Some("indeterminate") {
                assert!(matches!(
                    outcome,
                    ToolTurnOutcome::Return {
                        status: RunStatus::Failed,
                        ..
                    }
                ));
            } else {
                assert!(matches!(outcome, ToolTurnOutcome::Continue));
            }
            assert_eq!(
                cost_tracker.totals().service.deepseek_fetches as usize,
                count - usize::from(failed_id.is_some())
            );
            (
                conversation,
                elapsed,
                peak.load(Ordering::SeqCst),
                approvals.0.into_inner().unwrap(),
            )
        }

        fn fetch(id: &str) -> ToolRequest {
            ToolRequest {
                id: id.to_string(),
                name: ToolName::WebFetch,
                action: ActionKind::Network,
                target: None,
                raw_arguments: Some(
                    json!({"url": format!("https://example.com/{id}")}).to_string(),
                ),
            }
        }

        fn network_config(mode: ApprovalMode, limit: usize) -> RunConfig {
            let mut config = config_with_external(Vec::new());
            config.approval_mode = mode;
            config.tools.max_read_parallel = limit;
            config
        }

        fn tool_results(conversation: &Conversation) -> Vec<(&str, ToolStatus)> {
            conversation
                .messages
                .iter()
                .filter_map(|message| match message {
                    Message::Tool {
                        tool_call_id,
                        terminal: Some(terminal),
                        ..
                    } => Some((tool_call_id.as_str(), terminal.status)),
                    _ => None,
                })
                .collect()
        }

        #[test]
        fn consecutive_web_fetches_run_in_parallel_when_allowed() {
            let (conversation, elapsed, peak, approvals) = run_fetches(
                network_config(ApprovalMode::AutoEdit, 3),
                &[fetch("a"), fetch("b"), fetch("c")],
                None,
            );
            assert!(elapsed < DELAY * 2, "fetches took {elapsed:?}");
            assert_eq!(peak, 3);
            assert!(approvals.is_empty());
            assert_eq!(
                tool_results(&conversation),
                [
                    ("a", ToolStatus::Completed),
                    ("b", ToolStatus::Completed),
                    ("c", ToolStatus::Completed)
                ]
            );
        }

        #[test]
        fn network_reads_that_need_approval_run_one_by_one() {
            let requests = [fetch("a"), fetch("b"), fetch("c")];
            let (conversation, _, peak, approvals) =
                run_fetches(network_config(ApprovalMode::Suggest, 3), &requests, None);
            assert_eq!(peak, 1);
            assert_eq!(approvals, ["a", "b", "c"]);
            assert_eq!(
                tool_results(&conversation),
                [
                    ("a", ToolStatus::Completed),
                    ("b", ToolStatus::Completed),
                    ("c", ToolStatus::Completed)
                ]
            );
        }

        #[test]
        fn a_failing_fetch_does_not_disturb_the_others_order() {
            let (conversation, _, peak, _) = run_fetches(
                network_config(ApprovalMode::FullAuto, 3),
                &[fetch("a"), fetch("b"), fetch("c")],
                Some("b"),
            );
            assert_eq!(peak, 3);
            assert_eq!(
                tool_results(&conversation),
                [
                    ("a", ToolStatus::Completed),
                    ("b", ToolStatus::Failed),
                    ("c", ToolStatus::Completed)
                ]
            );
        }

        #[test]
        fn an_indeterminate_fetch_settles_the_batch_before_stopping_later_tools() {
            let requests = [
                fetch("a"),
                fetch("indeterminate"),
                fetch("c"),
                ToolRequest {
                    id: "write".to_string(),
                    name: ToolName::WriteFile,
                    action: ActionKind::Write,
                    target: None,
                    raw_arguments: Some(json!({"path": "a.txt", "content": "hello"}).to_string()),
                },
            ];
            let (conversation, _, peak, _) = run_fetches(
                network_config(ApprovalMode::FullAuto, 3),
                &requests,
                Some("indeterminate"),
            );
            assert_eq!(peak, 3);
            assert_eq!(
                tool_results(&conversation),
                [
                    ("a", ToolStatus::Completed),
                    ("indeterminate", ToolStatus::Indeterminate),
                    ("c", ToolStatus::Completed),
                    ("write", ToolStatus::Cancelled),
                ]
            );
        }

        #[test]
        fn a_write_ends_the_network_batch() {
            let requests = [
                fetch("a"),
                fetch("b"),
                ToolRequest {
                    id: "write".to_string(),
                    name: ToolName::WriteFile,
                    action: ActionKind::Write,
                    target: None,
                    raw_arguments: Some(json!({"path": "a.txt", "content": "hello"}).to_string()),
                },
                fetch("c"),
            ];
            let (conversation, _, peak, _) =
                run_fetches(network_config(ApprovalMode::FullAuto, 4), &requests, None);
            assert_eq!(peak, 2);
            assert_eq!(
                tool_results(&conversation),
                [
                    ("a", ToolStatus::Completed),
                    ("b", ToolStatus::Completed),
                    ("write", ToolStatus::Completed),
                    ("c", ToolStatus::Completed)
                ]
            );
        }

        #[test]
        fn the_batch_respects_max_read_parallel() {
            let (conversation, _, peak, _) = run_fetches(
                network_config(ApprovalMode::FullAuto, 2),
                &[fetch("a"), fetch("b"), fetch("c")],
                None,
            );
            assert_eq!(peak, 2);
            assert_eq!(tool_results(&conversation).len(), 3);
        }
    }

    #[test]
    fn run_tool_turns_charges_a_billed_tool_call() {
        let mut operation = OperationContext::for_tests(
            orca_core::budget::BudgetSpec {
                max_cost_usd_micros: Some(1_000_000),
                ..orca_core::budget::BudgetSpec::default()
            },
            "op-billed-call",
        );
        let mut cost_tracker = CostTracker::new(None);
        let mut conversation = Conversation::new();
        let mut output = Vec::new();
        let mut sink = EventSink::new(&mut output, OutputFormat::Jsonl);

        run_billed_tool_turn(
            &[web_search_request("search-1")],
            &mut sink,
            Some(&mut operation),
            &mut cost_tracker,
            &mut conversation,
        )
        .expect("tool turn");
        drop(sink);

        // One DeepSeek search: $0.75 per 1,000.
        let total = cost_tracker.totals().estimated_cost_usd;
        assert!((total - 0.00075).abs() < 1e-12, "{total}");
        assert_eq!(operation.controller.usage().cost_usd_micros, 750);
        let ids = tool_service_accounting_ids(&operation);
        assert!(
            ids.len() == 1 && ids[0].starts_with("tool-service:search-1:"),
            "{ids:?}"
        );
        assert!(
            parsed_events(output)
                .iter()
                .any(|event| event["type"] == "usage.updated"
                    && (event["payload"]["estimated_cost_usd"]
                        .as_f64()
                        .unwrap_or_default()
                        - 0.00075)
                        .abs()
                        < 1e-12),
            "the fee reaches the usage stream"
        );
    }

    /// Accepts every write except the `usage.updated` event.
    struct FailOnUsageUpdate;

    impl io::Write for FailOnUsageUpdate {
        fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
            if String::from_utf8_lossy(buffer).contains("usage.updated") {
                return Err(io::Error::other("usage consumer disconnected"));
            }
            Ok(buffer.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn run_tool_turns_closes_unstarted_siblings_when_a_fee_cannot_be_reported() {
        let mut cost_tracker = CostTracker::new(None);
        let mut conversation = Conversation::new();
        let mut sink = EventSink::new(FailOnUsageUpdate, OutputFormat::Jsonl);
        let requests = vec![
            web_search_request("search-1"),
            ToolRequest {
                id: "never-run".to_string(),
                name: ToolName::Bash,
                action: ActionKind::Shell,
                target: Some("printf never".to_string()),
                raw_arguments: Some(r#"{"command":"printf never"}"#.to_string()),
            },
        ];

        let error = match run_billed_tool_turn(
            &requests,
            &mut sink,
            None,
            &mut cost_tracker,
            &mut conversation,
        ) {
            Err(error) => error,
            Ok(_) => panic!("the fee's event I/O error must stay visible to the caller"),
        };

        assert!(
            error.to_string().contains("usage consumer disconnected"),
            "{error}"
        );
        let total = cost_tracker.totals().estimated_cost_usd;
        assert!(
            (total - 0.00075).abs() < 1e-12,
            "the billed call stays charged: {total}"
        );
        assert_eq!(
            conversation.messages.len(),
            2,
            "{:?}",
            conversation.messages
        );
        assert!(matches!(
            &conversation.messages[0],
            Message::Tool {
                terminal: Some(terminal),
                ..
            } if terminal.status == ToolStatus::Completed
        ));
        assert!(
            matches!(
                &conversation.messages[1],
                Message::Tool {
                    terminal: Some(terminal),
                    ..
                } if terminal.status == ToolStatus::Cancelled
                    && terminal.started == ToolInvocationStarted::No
            ),
            "the call that never started has a terminal result: {:?}",
            conversation.messages
        );
    }

    fn config_with_external(external_tools: Vec<ExternalToolConfig>) -> RunConfig {
        RunConfig {
            prompt: "test".to_string(),
            app_version: "test".to_string(),
            cwd: Some(std::env::current_dir().expect("cwd")),
            provider: ProviderKind::Mock,
            model: ModelSelection::from_unchecked(Some("mock".to_string())),
            model_runtime: ModelRuntimeConfig::default(),
            reasoning_effort: orca_core::config::ReasoningEffort::Max,
            api_key: None,
            base_url: None,
            approval_mode: ApprovalMode::Suggest,
            startup_approval_mode: None,
            execution_profile: orca_core::capability::ExecutionProfile::Workspace,
            output_format: OutputFormat::Jsonl,
            verifier: None,
            history_mode: HistoryMode::Disabled,
            show_session_picker: false,
            active_permission_profile: None,
            permission_profiles: Default::default(),
            runtime_workspace_roots: None,
            theme: ThemeName::Dark,
            mcp_servers: Vec::new(),
            mcp_credentials_path: None,
            permission_rules: PermissionRules::default(),
            additional_working_directories: Vec::new(),
            budget: Default::default(),
            hooks: Vec::new(),
            workflows: WorkflowConfig::default(),
            subagents: SubagentConfig {
                max_depth: 1,
                ..SubagentConfig::default()
            },
            computer_use: orca_core::config::ComputerUseConfig::default(),
            alarms: Default::default(),
            tools: ToolConfig::default(),
            external_tools,
            vim_mode: false,
            vim_insert_escape: None,
            update_check: false,
            pricing_refresh: false,
            desktop_notifications: false,
            terminal_notifications: false,
            auto_memory: false,
        }
    }

    fn request(
        name: ToolName,
        action: ActionKind,
        target: Option<&str>,
        raw: Option<&str>,
    ) -> ToolRequest {
        ToolRequest {
            id: "tool-1".to_string(),
            name,
            action,
            target: target.map(str::to_string),
            raw_arguments: raw.map(str::to_string),
        }
    }

    fn history_writer_that_fails_on_append(label: &str) -> (tempfile::TempDir, SessionWriter) {
        let history = tempfile::tempdir().expect("history tempdir");
        let history_path = history.path().join("session.jsonl");
        let meta = crate::history::create_meta(history.path(), "mock", None, label);
        let mut meta_record = serde_json::to_value(meta)
            .expect("serialize history metadata")
            .as_object()
            .cloned()
            .expect("history metadata object");
        meta_record.insert("type".to_string(), json!("session.meta"));
        std::fs::write(
            &history_path,
            format!("{}\n", serde_json::Value::Object(meta_record)),
        )
        .expect("seed history file");
        let mut writer =
            SessionWriter::append_to_existing(history_path.clone()).expect("open existing history");
        writer.enter_turn(orca_core::thread_identity::TurnId::new());
        std::fs::remove_file(&history_path).expect("remove history file");
        std::fs::create_dir(&history_path).expect("replace history file with directory");
        (history, writer)
    }

    fn unused_child_executor<W: io::Write>(
        _config: &RunConfig,
        _request: &ChildAgentRequest,
        _runtime: &mut ChildAgentRuntime<'_, W>,
        _child_cost_tracker: &mut CostTracker,
    ) -> io::Result<ChildAgentResult> {
        panic!("read_file turn must not execute child agents")
    }

    fn budget_crossing_child_executor<W: io::Write>(
        _config: &RunConfig,
        request: &ChildAgentRequest,
        _runtime: &mut ChildAgentRuntime<'_, W>,
        child_cost_tracker: &mut CostTracker,
    ) -> io::Result<ChildAgentResult> {
        assert_eq!(request.prompt, "first child");
        child_cost_tracker.add_usage(Usage {
            input_tokens: 10_000_000,
            output_tokens: 0,
            cache_tokens: 0,
        });
        Ok(ChildAgentResult {
            status: RunStatus::Success,
            final_message: Some("first child completed".to_string()),
            error: None,
            budget_usage: None,
        })
    }

    fn delayed_batch_child_executor<W: io::Write>(
        _config: &RunConfig,
        _request: &ChildAgentRequest,
        _runtime: &mut ChildAgentRuntime<'_, W>,
        _child_cost_tracker: &mut CostTracker,
    ) -> io::Result<ChildAgentResult> {
        std::thread::sleep(Duration::from_millis(100));
        Ok(ChildAgentResult {
            status: RunStatus::Success,
            final_message: Some("child finished".to_string()),
            error: None,
            budget_usage: None,
        })
    }

    fn scoped_cancellation_child_executor<W: io::Write>(
        _config: &RunConfig,
        _request: &ChildAgentRequest,
        runtime: &mut ChildAgentRuntime<'_, W>,
        _child_cost_tracker: &mut CostTracker,
    ) -> io::Result<ChildAgentResult> {
        let root_task_id = runtime
            .root_task_id
            .expect("subagent execution must preserve the parent root task id");
        let registry = runtime
            .task_registry
            .expect("subagent execution must preserve the task registry");
        let descendant = registry.create_subagent_with_parent(
            "root-scoped descendant".to_string(),
            Some("general".to_string()),
            Some(root_task_id.to_string()),
        );
        registry
            .mark_running(&descendant.id)
            .expect("start root-scoped descendant");
        let unrelated = registry
            .list()
            .into_iter()
            .find(|task| task.description == "unrelated branch")
            .expect("unrelated task fixture");

        let stopped = registry
            .signal_stop_tree(root_task_id)
            .expect("stop the selected task tree");

        assert!(stopped.iter().any(|task_id| task_id == root_task_id));
        assert!(stopped.contains(&descendant.id));
        assert!(!stopped.contains(&unrelated.id));
        assert_eq!(
            registry.get(&unrelated.id).expect("unrelated task").status,
            orca_core::task_types::TaskStatus::Running
        );
        Ok(ChildAgentResult {
            status: RunStatus::Cancelled,
            final_message: None,
            error: Some("root-scoped cancellation".to_string()),
            budget_usage: None,
        })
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

    #[derive(Default)]
    struct FailSecondFlush {
        flushes: usize,
    }

    impl io::Write for FailSecondFlush {
        fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
            Ok(buffer.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            self.flushes += 1;
            if self.flushes == 2 {
                return Err(io::Error::other("tool event consumer disconnected"));
            }
            Ok(())
        }
    }

    #[test]
    fn sampling_request_state_advances_over_single_and_batch_tool_requests() {
        let first = request(ToolName::ReadFile, ActionKind::Read, Some("one.txt"), None);
        let second = ToolRequest {
            id: "tool-2".to_string(),
            name: ToolName::ListFiles,
            action: ActionKind::Read,
            target: Some("src".to_string()),
            raw_arguments: None,
        };
        let third = ToolRequest {
            id: "tool-3".to_string(),
            name: ToolName::Bash,
            action: ActionKind::Shell,
            target: Some("echo hi".to_string()),
            raw_arguments: None,
        };
        let requests = vec![first, second, third];

        let mut sampling_state = RuntimeSamplingRequestState::new();

        assert_eq!(
            sampling_state
                .current_tool_request(&requests)
                .map(|request| request.id.as_str()),
            Some("tool-1")
        );
        sampling_state.advance_tool_cursor_one(requests.len());
        assert_eq!(sampling_state.tool_cursor_position(), 1);
        assert_eq!(
            sampling_state
                .current_tool_request(&requests)
                .map(|request| request.id.as_str()),
            Some("tool-2")
        );
        sampling_state.advance_tool_cursor_to(3, requests.len());
        assert_eq!(sampling_state.tool_cursor_position(), 3);
        assert!(sampling_state.current_tool_request(&requests).is_none());
        sampling_state.advance_tool_cursor_to(99, requests.len());
        assert_eq!(sampling_state.tool_cursor_position(), 3);
    }

    #[test]
    fn sampling_request_state_builds_and_advances_dispatch_windows() {
        let first = request(ToolName::ReadFile, ActionKind::Read, Some("one.txt"), None);
        let second = ToolRequest {
            id: "tool-2".to_string(),
            name: ToolName::ListFiles,
            action: ActionKind::Read,
            target: Some("src".to_string()),
            raw_arguments: None,
        };
        let third = ToolRequest {
            id: "tool-3".to_string(),
            name: ToolName::Bash,
            action: ActionKind::Shell,
            target: Some("echo hi".to_string()),
            raw_arguments: None,
        };
        let requests = vec![first, second, third];
        let mut sampling_state = RuntimeSamplingRequestState::new();

        sampling_state.advance_tool_cursor_one(requests.len());
        let dispatch_window = sampling_state
            .tool_dispatch_window(&requests, |_, start_index| start_index.saturating_add(99));

        assert_eq!(
            dispatch_window
                .tool_requests()
                .iter()
                .map(|request| request.id.as_str())
                .collect::<Vec<_>>(),
            vec!["tool-2", "tool-3"]
        );
        assert_eq!(dispatch_window.end_index(), 3);
        sampling_state.advance_tool_cursor_to_window_end(&dispatch_window);
        assert_eq!(sampling_state.tool_cursor_position(), 3);
        assert!(sampling_state.current_tool_request(&requests).is_none());

        let mut sampling_state = RuntimeSamplingRequestState::new();
        sampling_state.advance_tool_cursor_one(requests.len());
        let stalled_window =
            sampling_state.tool_dispatch_window(&requests, |_, start_index| start_index);

        assert_eq!(
            stalled_window
                .tool_requests()
                .iter()
                .map(|request| request.id.as_str())
                .collect::<Vec<_>>(),
            vec!["tool-2"]
        );
        assert_eq!(stalled_window.end_index(), 2);
    }

    #[test]
    fn sampling_request_state_records_approval_required_normal_tool_result() {
        let mut conversation = Conversation::new();
        let sampling_state = RuntimeSamplingRequestState::new();
        let request = request(
            ToolName::RequestPermissions,
            ActionKind::Read,
            Some("read"),
            None,
        );
        let result = ToolResult::denied(&request, "needs approval");

        let (outcome, _) = sampling_state
            .record_normal_tool_result(
                &mut conversation,
                None,
                &request,
                &result,
                RunStatus::ApprovalRequired,
                false,
            )
            .expect("record approval result");

        match outcome {
            RuntimeToolResultRecordOutcome::Return { status, error } => {
                assert_eq!(status, RunStatus::ApprovalRequired);
                assert_eq!(error.as_deref(), Some("needs approval"));
            }
            RuntimeToolResultRecordOutcome::Continue => {
                panic!("approval-required result must return")
            }
        }
        assert_eq!(conversation.messages.len(), 1);
        assert!(
            matches!(&conversation.messages[0], Message::Tool { tool_call_id, .. } if tool_call_id == "tool-1")
        );
    }

    #[test]
    fn sampling_request_state_returns_subagent_failure_to_the_model() {
        let mut conversation = Conversation::new();
        let sampling_state = RuntimeSamplingRequestState::new();
        let request = request(ToolName::Subagent, ActionKind::Agent, Some("audit"), None);
        let result = ToolResult::failed(&request, "child failed", None);

        let (outcome, _) = sampling_state
            .record_normal_tool_result(
                &mut conversation,
                None,
                &request,
                &result,
                RunStatus::Failed,
                false,
            )
            .expect("record subagent failure");

        assert!(matches!(outcome, RuntimeToolResultRecordOutcome::Continue));
        assert_eq!(conversation.messages.len(), 1);
        assert!(
            matches!(&conversation.messages[0], Message::Tool { tool_call_id, .. } if tool_call_id == "tool-1")
        );
    }

    #[test]
    fn sampling_request_state_terminalizes_continuation_ownership_violation() {
        let mut conversation = Conversation::new();
        let sampling_state = RuntimeSamplingRequestState::new();
        let request = request(ToolName::Subagent, ActionKind::Agent, Some("resume"), None);
        let result = ToolResult::failed_before_start(
            &request,
            "continuation task binding mismatch: expected parent-a, found parent-b",
            None,
        );

        let (outcome, _) = sampling_state
            .record_normal_tool_result(
                &mut conversation,
                None,
                &request,
                &result,
                RunStatus::Failed,
                false,
            )
            .expect("record ownership failure");

        assert!(matches!(
            outcome,
            RuntimeToolResultRecordOutcome::Return {
                status: RunStatus::Failed,
                ..
            }
        ));
        assert_eq!(conversation.messages.len(), 1);
    }

    #[test]
    fn sampling_request_state_records_cancelled_normal_tool_result_as_terminal() {
        let mut conversation = Conversation::new();
        let sampling_state = RuntimeSamplingRequestState::new();
        let request = request(
            ToolName::AskUserQuestion,
            ActionKind::Read,
            Some("Continue?"),
            Some(
                r#"{"questions":[{"header":"Confirm","question":"Continue?","options":[{"label":"yes","description":"Continue"},{"label":"no","description":"Stop"}]}]}"#,
            ),
        );
        let result = ToolResult::cancelled(&request, "user input cancelled", None);

        let (outcome, _) = sampling_state
            .record_normal_tool_result(
                &mut conversation,
                None,
                &request,
                &result,
                RunStatus::Cancelled,
                false,
            )
            .expect("record cancelled result");

        match outcome {
            RuntimeToolResultRecordOutcome::Return { status, error } => {
                assert_eq!(status, RunStatus::Cancelled);
                assert_eq!(error.as_deref(), Some("user input cancelled"));
            }
            RuntimeToolResultRecordOutcome::Continue => {
                panic!("cancelled result must end the tool turn")
            }
        }
        assert!(matches!(
            &conversation.messages[0],
            Message::Tool {
                tool_call_id,
                terminal: Some(terminal),
                ..
            } if tool_call_id == "tool-1"
                && terminal.status == ToolStatus::Cancelled
                && terminal.started == ToolInvocationStarted::Yes
        ));
    }

    #[test]
    fn sampling_request_state_returns_for_indeterminate_normal_tool_result() {
        let mut conversation = Conversation::new();
        let sampling_state = RuntimeSamplingRequestState::new();
        let request = request(
            ToolName::AskUserQuestion,
            ActionKind::Read,
            Some("Continue?"),
            Some(
                r#"{"questions":[{"header":"Confirm","question":"Continue?","options":[{"label":"yes","description":"Continue"},{"label":"no","description":"Stop"}]}]}"#,
            ),
        );
        let result = ToolResult::indeterminate(&request, "interaction channel closed");

        let (outcome, _) = sampling_state
            .record_normal_tool_result(
                &mut conversation,
                None,
                &request,
                &result,
                RunStatus::Failed,
                false,
            )
            .expect("record indeterminate result");

        assert!(matches!(
            outcome,
            RuntimeToolResultRecordOutcome::Return {
                status: RunStatus::Failed,
                error: Some(ref error),
            } if error == "interaction channel closed"
        ));
        assert!(matches!(
            &conversation.messages[0],
            Message::Tool {
                terminal: Some(terminal),
                ..
            } if terminal.status == ToolStatus::Indeterminate
        ));
    }

    #[test]
    fn record_readonly_batch_results_records_each_tool_message_in_order() {
        let mut conversation = Conversation::new();
        let first = request(ToolName::ReadFile, ActionKind::Read, Some("one.txt"), None);
        let second = ToolRequest {
            id: "tool-2".to_string(),
            name: ToolName::ListFiles,
            action: ActionKind::Read,
            target: Some("src".to_string()),
            raw_arguments: None,
        };
        let results = vec![
            ToolResult::completed(&first, "one".to_string(), false),
            ToolResult::completed(&second, "two".to_string(), false),
        ];

        record_readonly_batch_results(&mut conversation, None, results, false)
            .expect("record readonly batch results");

        assert_eq!(conversation.messages.len(), 2);
        assert!(
            matches!(&conversation.messages[0], Message::Tool { tool_call_id, .. } if tool_call_id == "tool-1")
        );
        assert!(
            matches!(&conversation.messages[1], Message::Tool { tool_call_id, .. } if tool_call_id == "tool-2")
        );
    }

    #[test]
    fn record_readonly_batch_results_keeps_live_terminals_after_history_failure() {
        let (_history, mut writer) =
            history_writer_that_fails_on_append("readonly batch history failure");
        let mut conversation = Conversation::new();
        let first = request(ToolName::ReadFile, ActionKind::Read, Some("one.txt"), None);
        let second = ToolRequest {
            id: "tool-2".to_string(),
            name: ToolName::ReadFile,
            action: ActionKind::Read,
            target: Some("two.txt".to_string()),
            raw_arguments: None,
        };

        record_readonly_batch_results(
            &mut conversation,
            Some(&mut writer),
            vec![
                ToolResult::completed(&first, "one".to_string(), false),
                ToolResult::completed(&second, "two".to_string(), false),
            ],
            true,
        )
        .expect("a history append failure must not fail the batch");

        // The writer is degraded but both live results (and their terminals)
        // stay in the conversation.
        assert!(writer.is_degraded());
        assert_eq!(
            conversation
                .messages
                .iter()
                .map(|message| match message {
                    Message::Tool {
                        tool_call_id,
                        terminal: Some(terminal),
                        ..
                    } => (tool_call_id.as_str(), terminal.status),
                    _ => panic!("expected terminal-aware tool result"),
                })
                .collect::<Vec<_>>(),
            [
                ("tool-1", ToolStatus::Completed),
                ("tool-2", ToolStatus::Completed),
            ]
        );
    }

    #[test]
    fn run_normal_tool_turn_executes_and_records_tool_result() {
        let cwd = tempfile::tempdir().expect("cwd");
        std::fs::write(cwd.path().join("tracked.txt"), "hello\n").expect("write file");
        std::fs::write(cwd.path().join("other.txt"), "world\n").expect("write file");
        let mut config = config_with_external(Vec::new());
        config.approval_mode = ApprovalMode::FullAuto;
        let mut events = EventFactory::new("normal-tool-turn".to_string());
        let mut sink = EventSink::new(Vec::new(), OutputFormat::Jsonl);
        let mut conversation = Conversation::new();
        let request = request(
            ToolName::ReadFile,
            ActionKind::Read,
            Some("tracked.txt"),
            Some(json!({ "path": "tracked.txt" }).to_string().as_str()),
        );
        let policy = policy_for_tool_execution(&config);
        let instructions = ProjectInstructions::default();
        let memory = MemoryBlock::default();
        let registry = McpRegistry::default();
        let hooks = HookRunner::default();
        let mut cost_tracker = CostTracker::new(None);
        let cancel = CancelToken::new();
        let task_registry = TaskRegistry::new("normal-tool-turn".to_string());
        let mut background_workflows = Vec::new();
        let mut sampling_state = RuntimeSamplingRequestState::new();

        let outcome = run_normal_tool_turn(RuntimeNormalToolTurnContext {
            sampling_state: &mut sampling_state,
            request: RuntimeNormalToolTurnRequest {
                config: &config,
                cwd: cwd.path(),
                tool_request: &request,
                subagent_depth: 0,
                emit_deltas: false,
                goal_mode: false,
                headless: false,
                policy: &policy,
                root_task_id: None,
                task_id: None,
                child_budget: None,
            },
            io: RuntimeNormalToolTurnIo {
                events: &mut events,
                sink: &mut sink,
                conversation: &mut conversation,
                history_writer: None,
                cost_tracker: &mut cost_tracker,
                background_workflows: &mut background_workflows,
            },
            services: RuntimeNormalToolTurnServices {
                instructions: &instructions,
                memory: &memory,
                mcp_registry: &registry,
                hooks: &hooks,
            },
            runtime: RuntimeNormalToolTurnRuntime {
                cancel: &cancel,
                steer_handle: None,
                task_registry: &task_registry,
                workflow_ipc: None,
                workflow_lifecycle_ingress: None,
                wait_for_background_workflows: true,
            },
            interactions: RuntimeNormalToolTurnInteractions {
                approval_handler: None,
                permission_handler: None,
                permission_handler_owned: None,
                user_input_handler: None,
                mcp_elicitation_handler: None,
                provider_response_ingress: None,
            },
            extensions: None,
            executors: RuntimeNormalToolTurnExecutors {
                subagent_child_executor: unused_child_executor::<io::Sink>,
                workflow_child_executor: unused_child_executor,
            },
        })
        .expect("run normal tool turn");

        assert!(matches!(outcome.outcome, ToolTurnOutcome::Continue));
        assert!(outcome.event_error.is_none());
        assert_eq!(conversation.messages.len(), 1);
        assert!(
            matches!(&conversation.messages[0], Message::Tool { tool_call_id, content, .. }
                if tool_call_id == "tool-1" && content.contains("hello"))
        );
    }

    /// Runs one `run_script` call through the normal tool turn in `cwd` and
    /// returns the tool message the model would get and the events emitted.
    fn run_script_turn(
        config: &RunConfig,
        cwd: &std::path::Path,
        script: &str,
    ) -> (String, Vec<serde_json::Value>) {
        run_script_turn_recorded_by(config, cwd, script, None)
    }

    /// What a turn that keeps a record a surface reads is told of a tool:
    /// each piece of output as the tool writes it, then its result.
    #[derive(Debug, Default)]
    struct RecordedToolOutput {
        while_running: std::sync::Mutex<Vec<String>>,
        with_result: std::sync::Mutex<Option<String>>,
    }

    impl crate::runtime_surface::RuntimeProviderResponseIngress for RecordedToolOutput {
        fn commit_response(
            &self,
            _response: &mut crate::model_response::RuntimeModelResponse,
        ) -> io::Result<()> {
            Ok(())
        }

        fn commit_provider_step(
            &self,
            _identity: &orca_core::thread_item_projection::ModelResponseIdentity,
            _step: &orca_core::provider_types::ProviderStep,
        ) -> io::Result<()> {
            Ok(())
        }

        fn commit_tool_results(&self, results: &[ToolResult]) -> io::Result<()> {
            *self.with_result.lock().unwrap() =
                results[0].streamed_output.as_deref().map(str::to_string);
            Ok(())
        }

        fn commit_tool_output(&self, tool_call_id: &str, chunk: &str) -> io::Result<()> {
            assert_eq!(tool_call_id, "tool-1");
            assert!(
                self.with_result.lock().unwrap().is_none(),
                "output is recorded before the result"
            );
            self.while_running.lock().unwrap().push(chunk.to_string());
            Ok(())
        }
    }

    fn run_script_turn_recorded_by(
        config: &RunConfig,
        cwd: &std::path::Path,
        script: &str,
        ingress: Option<&dyn crate::runtime_surface::RuntimeProviderResponseIngress>,
    ) -> (String, Vec<serde_json::Value>) {
        let request = request(
            ToolName::RunScript,
            ActionKind::Read,
            None,
            Some(json!({ "script": script }).to_string().as_str()),
        );
        tool_turn_recorded_by(config, cwd, &request, ingress)
    }

    /// Runs one tool call as a turn does, with `ingress` standing where the
    /// surface records the turn, and returns the tool message and the events.
    fn tool_turn_recorded_by(
        config: &RunConfig,
        cwd: &std::path::Path,
        request: &ToolRequest,
        ingress: Option<&dyn crate::runtime_surface::RuntimeProviderResponseIngress>,
    ) -> (String, Vec<serde_json::Value>) {
        let mut events = EventFactory::new("run-script-turn".to_string());
        let mut output = Vec::new();
        let mut sink = EventSink::new(&mut output, OutputFormat::Jsonl);
        let mut conversation = Conversation::new();
        let policy = policy_for_tool_execution(config);
        let instructions = ProjectInstructions::default();
        let memory = MemoryBlock::default();
        let registry = McpRegistry::default();
        let hooks = HookRunner::default();
        let mut cost_tracker = CostTracker::new(None);
        let cancel = CancelToken::new();
        let task_registry = TaskRegistry::new("run-script-turn".to_string());
        let mut background_workflows = Vec::new();
        let mut sampling_state = RuntimeSamplingRequestState::new();

        run_normal_tool_turn(RuntimeNormalToolTurnContext {
            sampling_state: &mut sampling_state,
            request: RuntimeNormalToolTurnRequest {
                config,
                cwd,
                tool_request: request,
                subagent_depth: 0,
                emit_deltas: true,
                goal_mode: false,
                headless: false,
                policy: &policy,
                root_task_id: None,
                task_id: None,
                child_budget: None,
            },
            io: RuntimeNormalToolTurnIo {
                events: &mut events,
                sink: &mut sink,
                conversation: &mut conversation,
                history_writer: None,
                cost_tracker: &mut cost_tracker,
                background_workflows: &mut background_workflows,
            },
            services: RuntimeNormalToolTurnServices {
                instructions: &instructions,
                memory: &memory,
                mcp_registry: &registry,
                hooks: &hooks,
            },
            runtime: RuntimeNormalToolTurnRuntime {
                cancel: &cancel,
                steer_handle: None,
                task_registry: &task_registry,
                workflow_ipc: None,
                workflow_lifecycle_ingress: None,
                wait_for_background_workflows: true,
            },
            interactions: RuntimeNormalToolTurnInteractions {
                approval_handler: None,
                permission_handler: None,
                permission_handler_owned: None,
                user_input_handler: None,
                mcp_elicitation_handler: None,
                provider_response_ingress: ingress,
            },
            extensions: None,
            executors: RuntimeNormalToolTurnExecutors {
                subagent_child_executor: unused_child_executor::<io::Sink>,
                workflow_child_executor: unused_child_executor,
            },
        })
        .expect("run the tool turn");

        let message = match conversation.messages.as_slice() {
            [Message::Tool { content, .. }] => content.clone(),
            other => panic!("expected one tool message, got {other:?}"),
        };
        drop(sink);
        (message, parsed_events(output))
    }

    fn config_with_scripts_on() -> RunConfig {
        let mut config = config_with_external(Vec::new());
        // Plan is the mode that allows the least: a script must run in it.
        config.approval_mode = ApprovalMode::Plan;
        config.tools.script.enabled = true;
        config
    }

    fn output_deltas(events: &[serde_json::Value]) -> String {
        events
            .iter()
            .filter(|event| event["type"] == "tool.output.delta")
            .filter_map(|event| event["payload"]["chunk"].as_str())
            .collect()
    }

    #[test]
    fn run_script_reads_a_real_file_and_returns_only_what_the_script_computed() {
        let cwd = tempfile::tempdir().expect("cwd");
        std::fs::write(cwd.path().join("notes.txt"), "alpha\nbeta marker\ngamma\n")
            .expect("write file");

        let (message, events) = run_script_turn(
            &config_with_scripts_on(),
            cwd.path(),
            r#"const text = await tools.read_file({ path: "notes.txt" });
               return text.includes("beta marker") ? "found it" : "not there";"#,
        );

        assert_eq!(message, "found it");
        let deltas = output_deltas(&events);
        assert!(
            deltas.contains(r#"  1   read_file {"path":"notes.txt"} · ok · "#),
            "{deltas}"
        );
        assert!(
            deltas.contains("          alpha"),
            "the result is previewed: {deltas}"
        );
        let last = deltas.lines().last().expect("a last line");
        assert!(
            last.starts_with("1 tool call · ") && last.ends_with("ms"),
            "{last}"
        );
    }

    /// A command's output is recorded while the command runs, so a surface
    /// that shows a turn from its record shows the output before the result.
    #[cfg(unix)]
    #[test]
    fn a_commands_output_is_recorded_while_it_runs() {
        let cwd = tempfile::tempdir().expect("cwd");
        let mut config = config_with_external(Vec::new());
        config.approval_mode = ApprovalMode::FullAuto;
        let command = "printf 'one\\n'; sleep 1; printf 'two\\n'";
        let request = request(
            ToolName::Bash,
            ActionKind::Shell,
            Some(command),
            Some(json!({ "command": command }).to_string().as_str()),
        );
        let recorded = RecordedToolOutput::default();

        let (message, events) =
            tool_turn_recorded_by(&config, cwd.path(), &request, Some(&recorded));

        assert!(
            message.contains("one") && message.contains("two"),
            "{message}"
        );
        // What was written a second apart was recorded apart, each piece
        // before the result.
        let while_running = recorded.while_running.lock().unwrap().clone();
        assert!(while_running.len() >= 2, "{while_running:?}");
        assert!(while_running[0].contains("one") && !while_running[0].contains("two"));
        assert_eq!(while_running.concat(), output_deltas(&events));
    }

    #[test]
    fn run_script_records_each_batch_of_calls_as_it_ends() {
        let cwd = tempfile::tempdir().expect("cwd");
        for name in ["a.txt", "b.txt", "c.txt"] {
            std::fs::write(cwd.path().join(name), format!("in {name}\n")).expect("write file");
        }
        let recorded = RecordedToolOutput::default();

        let (message, events) = run_script_turn_recorded_by(
            &config_with_scripts_on(),
            cwd.path(),
            r#"const [a, b] = await Promise.all([
                 tools.read_file({ path: "a.txt" }),
                 tools.read_file({ path: "b.txt" }),
               ]);
               const c = await tools.read_file({ path: "c.txt" });
               return [a, b, c].join("").length;"#,
            Some(&recorded),
        );

        assert_eq!(message, "27");
        let while_running = recorded.while_running.lock().unwrap().clone();
        // One piece for each batch: the two calls started together, then the
        // third.
        assert_eq!(while_running.len(), 2, "{while_running:?}");
        assert!(
            while_running[0].contains(r#"  1 ┬ read_file {"path":"a.txt"}"#)
                && while_running[0].contains(r#"  2 └ read_file {"path":"b.txt"}"#)
                && !while_running[0].contains("c.txt"),
            "{}",
            while_running[0]
        );
        assert!(
            while_running[1].contains(r#"  3   read_file {"path":"c.txt"}"#),
            "{}",
            while_running[1]
        );
        // The result holds all of it, so whatever was recorded while the
        // script ran is its start, and only the run's last line is left.
        let with_result = recorded
            .with_result
            .lock()
            .unwrap()
            .clone()
            .expect("the result carries what the script wrote");
        let rest = with_result
            .strip_prefix(while_running.concat().as_str())
            .expect("what was recorded while running starts the whole");
        assert!(
            rest.starts_with("3 tool calls · ")
                && rest.ends_with("ms\n")
                && rest.lines().count() == 1,
            "{rest}"
        );
        // The stream a client reads carries the same text.
        assert_eq!(output_deltas(&events), with_result);
    }

    #[test]
    fn run_script_says_when_it_is_turned_off() {
        let cwd = tempfile::tempdir().expect("cwd");
        let mut config = config_with_scripts_on();
        config.tools.script.enabled = false;

        let (message, _) = run_script_turn(&config, cwd.path(), "return 1;");

        assert!(
            message.contains("run_script is turned off") && message.contains("tools.script"),
            "{message}"
        );
    }

    #[test]
    fn a_script_cannot_write_or_read_outside_the_workspace() {
        let parent = tempfile::tempdir().expect("parent");
        let cwd = parent.path().join("workspace");
        std::fs::create_dir(&cwd).expect("workspace");
        let outside = parent.path().join("outside.txt");
        std::fs::write(&outside, "private").expect("write outside file");

        let (message, _) = run_script_turn(
            &config_with_scripts_on(),
            &cwd,
            &format!(
                r#"const seen = {{ write: typeof tools.write_file, shell: typeof tools.bash }};
                   try {{ seen.outside = await tools.read_file({{ path: {path} }}); }}
                   catch (error) {{ seen.outside = "refused"; }}
                   return seen;"#,
                path = json!(outside.display().to_string())
            ),
        );

        let seen: serde_json::Value = serde_json::from_str(&message).expect("the script's JSON");
        assert_eq!(
            seen,
            json!({ "write": "undefined", "shell": "undefined", "outside": "refused" })
        );
    }

    #[test]
    fn a_long_script_result_is_cut_like_any_tool_output() {
        let cwd = tempfile::tempdir().expect("cwd");

        let (message, _) = run_script_turn(
            &config_with_scripts_on(),
            cwd.path(),
            r#"return "x".repeat(200000);"#,
        );

        assert!(
            message.len() < 20_000,
            "{} bytes reached the model",
            message.len()
        );
        assert!(message.contains("[output truncated]"), "the cut is marked");
    }

    #[test]
    fn a_script_stops_at_its_tool_call_limit_and_can_still_answer() {
        let cwd = tempfile::tempdir().expect("cwd");
        std::fs::write(cwd.path().join("a.txt"), "a").expect("write file");
        let mut config = config_with_scripts_on();
        config.tools.script.max_tool_calls = 2;

        let (message, events) = run_script_turn(
            &config,
            cwd.path(),
            r#"let read = 0; let refused = "";
               for (let i = 0; i < 5; i += 1) {
                 try { await tools.read_file({ path: "a.txt" }); read += 1; }
                 catch (error) { refused = error.message; }
               }
               return `${read} read; ${refused}`;"#,
        );

        assert_eq!(
            message,
            "2 read; the script reached its limit of 2 tool calls"
        );
        let deltas = output_deltas(&events);
        let last = deltas.lines().last().expect("a last line");
        assert!(
            last.starts_with("2 tool calls · ") && last.ends_with("ms"),
            "{last}"
        );
    }

    #[test]
    fn run_normal_tool_turn_preserves_root_task_cancellation_scope() {
        let cwd = tempfile::tempdir().expect("cwd");
        let mut config = config_with_external(Vec::new());
        config.approval_mode = ApprovalMode::FullAuto;
        let request = ToolRequest {
            id: "scoped-child".to_string(),
            name: ToolName::Subagent,
            action: ActionKind::Agent,
            target: Some("inspect cancellation scope".to_string()),
            raw_arguments: Some(
                json!({
                    "description": "inspect cancellation scope",
                    "prompt": "inspect cancellation scope",
                    "mode": "sync"
                })
                .to_string(),
            ),
        };
        let policy = policy_for_tool_execution(&config);
        let instructions = ProjectInstructions::default();
        let memory = MemoryBlock::default();
        let registry = McpRegistry::default();
        let hooks = HookRunner::default();
        let mut cost_tracker = CostTracker::new(None);
        let cancel = CancelToken::new();
        let task_registry = TaskRegistry::new("root-task-scope".to_string());
        let root = task_registry.create_main_session("selected root".to_string());
        task_registry
            .mark_running(&root.id)
            .expect("start root task");
        let unrelated = task_registry.create_main_session("unrelated branch".to_string());
        task_registry
            .mark_running(&unrelated.id)
            .expect("start unrelated task");
        let mut events = EventFactory::new("root-task-scope".to_string());
        let mut sink = EventSink::new(Vec::new(), OutputFormat::Jsonl);
        let mut conversation = Conversation::new();
        let mut background_workflows = Vec::new();
        let mut sampling_state = RuntimeSamplingRequestState::new();

        let execution = run_normal_tool_turn(RuntimeNormalToolTurnContext {
            sampling_state: &mut sampling_state,
            request: RuntimeNormalToolTurnRequest {
                config: &config,
                cwd: cwd.path(),
                tool_request: &request,
                subagent_depth: 0,
                emit_deltas: false,
                goal_mode: false,
                headless: false,
                policy: &policy,
                root_task_id: Some(&root.id),
                task_id: None,
                child_budget: None,
            },
            io: RuntimeNormalToolTurnIo {
                events: &mut events,
                sink: &mut sink,
                conversation: &mut conversation,
                history_writer: None,
                cost_tracker: &mut cost_tracker,
                background_workflows: &mut background_workflows,
            },
            services: RuntimeNormalToolTurnServices {
                instructions: &instructions,
                memory: &memory,
                mcp_registry: &registry,
                hooks: &hooks,
            },
            runtime: RuntimeNormalToolTurnRuntime {
                cancel: &cancel,
                steer_handle: None,
                task_registry: &task_registry,
                workflow_ipc: None,
                workflow_lifecycle_ingress: None,
                wait_for_background_workflows: true,
            },
            interactions: RuntimeNormalToolTurnInteractions {
                approval_handler: None,
                permission_handler: None,
                permission_handler_owned: None,
                user_input_handler: None,
                mcp_elicitation_handler: None,
                provider_response_ingress: None,
            },
            extensions: None,
            executors: RuntimeNormalToolTurnExecutors {
                subagent_child_executor: scoped_cancellation_child_executor::<io::Sink>,
                workflow_child_executor: unused_child_executor,
            },
        })
        .expect("run scoped subagent turn");

        assert!(matches!(
            execution.outcome,
            ToolTurnOutcome::Return {
                status: RunStatus::Cancelled,
                ..
            }
        ));
        assert_eq!(
            task_registry.get(&root.id).expect("root task").status,
            orca_core::task_types::TaskStatus::Stopping
        );
        assert_eq!(
            task_registry
                .get(&unrelated.id)
                .expect("unrelated task")
                .status,
            orca_core::task_types::TaskStatus::Running
        );
    }

    #[cfg(unix)]
    #[test]
    fn readonly_tool_batch_uses_the_workspace_path_selected_at_acceptance() {
        let fixture = tempfile::tempdir().unwrap();
        let base = fixture.path().canonicalize().unwrap();
        let accepted = base.join("accepted");
        let cwd = base.join("requested");
        let neighbor = base.join("neighbor");
        for (directory, text) in [(&accepted, "original"), (&neighbor, "neighbor")] {
            std::fs::create_dir(directory).unwrap();
            std::fs::write(directory.join("tracked.txt"), text).unwrap();
        }
        let link = |source: &std::path::Path, target: &std::path::Path| {
            std::os::unix::fs::symlink(source, target)
        };
        link(&accepted, &cwd).unwrap();
        let mut config = RunConfig::default();
        crate::command::config::accept_workspace(&mut config, &cwd).unwrap();
        std::fs::remove_file(&cwd).unwrap();
        link(&neighbor, &cwd).unwrap();
        let mut events = EventFactory::new("readonly-tool-turn".to_string());
        let mut sink = EventSink::new(Vec::new(), OutputFormat::Jsonl);
        let mut conversation = Conversation::new();
        let requests = vec![
            request(
                ToolName::ReadFile,
                ActionKind::Read,
                Some("tracked.txt"),
                Some(json!({ "path": "tracked.txt" }).to_string().as_str()),
            ),
            ToolRequest {
                id: "tool-2".to_string(),
                name: ToolName::ReadFile,
                action: ActionKind::Read,
                target: Some("other.txt".to_string()),
                raw_arguments: Some(json!({ "path": "other.txt" }).to_string()),
            },
        ];
        let registry = McpRegistry::default();
        let hooks = HookRunner::default();

        let outcome = run_readonly_tool_turn(RuntimeReadonlyToolTurnContext {
            request: RuntimeReadonlyToolTurnRequest {
                cwd: &cwd,
                workspace_read_root: config.tools.workspace_read_root.as_deref(),
                tool_requests: &requests,
                emit_deltas: false,
                cancel: &CancelToken::new(),
                output_truncation: ToolConfig::default().output_truncation,
                max_parallel: 2,
                network: None,
            },
            io: RuntimeReadonlyToolTurnIo {
                events: &mut events,
                sink: &mut sink,
                conversation: &mut conversation,
                history_writer: None,
            },
            services: RuntimeReadonlyToolTurnServices {
                mcp_registry: &registry,
                hooks: &hooks,
                provider_response_ingress: None,
                task_registry: None,
                root_task_id: None,
            },
        })
        .expect("run readonly tool turn");

        assert!(matches!(outcome, ToolTurnOutcome::Continue));
        assert_eq!(conversation.messages.len(), 2);
        let combined_tool_content = conversation
            .messages
            .iter()
            .filter_map(|message| match message {
                Message::Tool { content, .. } => Some(content.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            matches!(&conversation.messages[0], Message::Tool { tool_call_id, .. }
                if tool_call_id == "tool-1")
        );
        assert!(
            matches!(&conversation.messages[1], Message::Tool { tool_call_id, .. }
                if tool_call_id == "tool-2")
        );
        assert!(
            combined_tool_content.contains("original"),
            "{combined_tool_content}"
        );
        assert!(!combined_tool_content.contains("neighbor"));
    }

    #[test]
    fn run_readonly_tool_turn_executes_and_records_batch_results() {
        let cwd = tempfile::tempdir().expect("cwd");
        std::fs::write(cwd.path().join("tracked.txt"), "hello\n").expect("write file");
        let mut events = EventFactory::new("readonly-tool-turn".to_string());
        let mut sink = EventSink::new(Vec::new(), OutputFormat::Jsonl);
        let mut conversation = Conversation::new();
        let requests = vec![
            request(
                ToolName::ReadFile,
                ActionKind::Read,
                Some("tracked.txt"),
                Some(json!({ "path": "tracked.txt" }).to_string().as_str()),
            ),
            ToolRequest {
                id: "tool-2".to_string(),
                name: ToolName::ReadFile,
                action: ActionKind::Read,
                target: Some("other.txt".to_string()),
                raw_arguments: Some(json!({ "path": "other.txt" }).to_string()),
            },
        ];
        let registry = McpRegistry::default();
        let hooks = HookRunner::default();

        let outcome = run_readonly_tool_turn(RuntimeReadonlyToolTurnContext {
            request: RuntimeReadonlyToolTurnRequest {
                cwd: cwd.path(),
                workspace_read_root: None,
                tool_requests: &requests,
                emit_deltas: false,
                cancel: &CancelToken::new(),
                output_truncation: ToolConfig::default().output_truncation,
                max_parallel: 2,
                network: None,
            },
            io: RuntimeReadonlyToolTurnIo {
                events: &mut events,
                sink: &mut sink,
                conversation: &mut conversation,
                history_writer: None,
            },
            services: RuntimeReadonlyToolTurnServices {
                mcp_registry: &registry,
                hooks: &hooks,
                provider_response_ingress: None,
                task_registry: None,
                root_task_id: None,
            },
        })
        .expect("run readonly tool turn");

        assert!(matches!(outcome, ToolTurnOutcome::Continue));
        assert_eq!(conversation.messages.len(), 2);
        let combined_tool_content = conversation
            .messages
            .iter()
            .filter_map(|message| match message {
                Message::Tool { content, .. } => Some(content.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            matches!(&conversation.messages[0], Message::Tool { tool_call_id, .. }
                if tool_call_id == "tool-1")
        );
        assert!(
            matches!(&conversation.messages[1], Message::Tool { tool_call_id, .. }
                if tool_call_id == "tool-2")
        );
        assert!(combined_tool_content.contains("hello"));
    }

    #[test]
    fn run_readonly_tool_turn_returns_cancelled_after_closing_batch() {
        let cwd = tempfile::tempdir().expect("cwd");
        std::fs::write(cwd.path().join("one.txt"), "one\n").expect("write file");
        std::fs::write(cwd.path().join("two.txt"), "two\n").expect("write file");
        let requests = ["one.txt", "two.txt"]
            .into_iter()
            .enumerate()
            .map(|(index, path)| ToolRequest {
                id: format!("tool-{}", index + 1),
                name: ToolName::ReadFile,
                action: ActionKind::Read,
                target: Some(path.to_string()),
                raw_arguments: Some(json!({ "path": path }).to_string()),
            })
            .collect::<Vec<_>>();
        let mut events = EventFactory::new("readonly-tool-turn-cancelled".to_string());
        let mut sink = EventSink::new(Vec::new(), OutputFormat::Jsonl);
        let mut conversation = Conversation::new();
        let registry = McpRegistry::default();
        let hooks = HookRunner::default();
        let cancel = CancelToken::new();
        cancel.cancel();

        let outcome = run_readonly_tool_turn(RuntimeReadonlyToolTurnContext {
            request: RuntimeReadonlyToolTurnRequest {
                cwd: cwd.path(),
                workspace_read_root: None,
                tool_requests: &requests,
                emit_deltas: false,
                cancel: &cancel,
                output_truncation: ToolConfig::default().output_truncation,
                max_parallel: 2,
                network: None,
            },
            io: RuntimeReadonlyToolTurnIo {
                events: &mut events,
                sink: &mut sink,
                conversation: &mut conversation,
                history_writer: None,
            },
            services: RuntimeReadonlyToolTurnServices {
                mcp_registry: &registry,
                hooks: &hooks,
                provider_response_ingress: None,
                task_registry: None,
                root_task_id: None,
            },
        })
        .expect("run cancelled readonly tool turn");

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
                Message::Tool {
                    terminal: Some(terminal),
                    ..
                } if terminal.status == ToolStatus::Cancelled
                    && terminal.started == ToolInvocationStarted::No
            ));
        }
    }

    #[test]
    fn run_readonly_tool_turn_records_pre_hook_failures_without_panicking() {
        let cwd = tempfile::tempdir().expect("cwd");
        let requests = ["one.txt", "two.txt"]
            .into_iter()
            .enumerate()
            .map(|(index, path)| ToolRequest {
                id: format!("tool-{}", index + 1),
                name: ToolName::ReadFile,
                action: ActionKind::Read,
                target: Some(path.to_string()),
                raw_arguments: Some(json!({ "path": path }).to_string()),
            })
            .collect::<Vec<_>>();
        let mut events = EventFactory::new("readonly-tool-turn-hook-failure".to_string());
        let mut sink = EventSink::new(Vec::new(), OutputFormat::Jsonl);
        let mut conversation = Conversation::new();
        let registry = McpRegistry::default();
        let hooks = HookRunner::new(vec![HookConfig {
            event: HookEvent::PreToolUse,
            command: "printf blocked >&2; exit 7".to_string(),
            tool: Some("read_file".to_string()),
        }]);
        let cancel = CancelToken::new();

        let outcome = run_readonly_tool_turn(RuntimeReadonlyToolTurnContext {
            request: RuntimeReadonlyToolTurnRequest {
                cwd: cwd.path(),
                workspace_read_root: None,
                tool_requests: &requests,
                emit_deltas: false,
                cancel: &cancel,
                output_truncation: ToolConfig::default().output_truncation,
                max_parallel: 2,
                network: None,
            },
            io: RuntimeReadonlyToolTurnIo {
                events: &mut events,
                sink: &mut sink,
                conversation: &mut conversation,
                history_writer: None,
            },
            services: RuntimeReadonlyToolTurnServices {
                mcp_registry: &registry,
                hooks: &hooks,
                provider_response_ingress: None,
                task_registry: None,
                root_task_id: None,
            },
        })
        .expect("run readonly hook failures");

        assert!(matches!(outcome, ToolTurnOutcome::Continue));
        assert_eq!(conversation.messages.len(), 2);
        for message in &conversation.messages {
            assert!(matches!(
                message,
                Message::Tool {
                    terminal: Some(terminal),
                    ..
                } if terminal.status == ToolStatus::Failed
                    && terminal.started == ToolInvocationStarted::No
            ));
        }
    }

    #[test]
    fn run_readonly_tool_turn_cancels_blocked_pre_hook_before_tool_start() {
        let cwd = tempfile::tempdir().expect("cwd");
        let requests = vec![request(
            ToolName::ReadFile,
            ActionKind::Read,
            Some("one.txt"),
            Some(json!({ "path": "one.txt" }).to_string().as_str()),
        )];
        let mut events = EventFactory::new("readonly-tool-turn-hook-cancelled".to_string());
        let mut sink = EventSink::new(Vec::new(), OutputFormat::Jsonl);
        let mut conversation = Conversation::new();
        let registry = McpRegistry::default();
        let hooks = HookRunner::new(vec![HookConfig {
            event: HookEvent::PreToolUse,
            command: "sleep 5".to_string(),
            tool: Some("read_file".to_string()),
        }]);
        let cancel = CancelToken::new();
        let cancel_from_thread = cancel.clone();
        let canceller = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(100));
            cancel_from_thread.cancel();
        });
        let started = Instant::now();

        let outcome = run_readonly_tool_turn(RuntimeReadonlyToolTurnContext {
            request: RuntimeReadonlyToolTurnRequest {
                cwd: cwd.path(),
                workspace_read_root: None,
                tool_requests: &requests,
                emit_deltas: false,
                cancel: &cancel,
                output_truncation: ToolConfig::default().output_truncation,
                max_parallel: 2,
                network: None,
            },
            io: RuntimeReadonlyToolTurnIo {
                events: &mut events,
                sink: &mut sink,
                conversation: &mut conversation,
                history_writer: None,
            },
            services: RuntimeReadonlyToolTurnServices {
                mcp_registry: &registry,
                hooks: &hooks,
                provider_response_ingress: None,
                task_registry: None,
                root_task_id: None,
            },
        })
        .expect("cancel blocked readonly pre-hook");
        canceller.join().expect("join canceller");

        assert!(
            started.elapsed() < Duration::from_secs(2),
            "cancelled pre-hook took {:?}",
            started.elapsed()
        );
        assert!(matches!(
            outcome,
            ToolTurnOutcome::Return {
                status: RunStatus::Cancelled,
                ..
            }
        ));
        assert!(matches!(
            &conversation.messages[0],
            Message::Tool {
                terminal: Some(terminal),
                ..
            } if terminal.status == ToolStatus::Cancelled
                && terminal.started == ToolInvocationStarted::No
        ));
    }

    #[test]
    fn child_policy_failure_cancels_unstarted_siblings_and_ends_the_turn() {
        let cwd = tempfile::tempdir().expect("cwd");
        let mut config = config_with_external(Vec::new());
        config.subagents.max_depth = 2;
        let mut events = EventFactory::new("tool-turns-disallowed".to_string());
        let mut sink = EventSink::new(Vec::new(), OutputFormat::Jsonl);
        let mut conversation = Conversation::new();
        let allowed = vec!["read_file".to_string()];
        let requests = vec![
            request(ToolName::Subagent, ActionKind::Agent, Some("audit"), None),
            ToolRequest {
                id: "tool-2".to_string(),
                name: ToolName::Bash,
                action: ActionKind::Shell,
                target: Some("printf should-not-run".to_string()),
                raw_arguments: Some(r#"{"command":"printf should-not-run"}"#.to_string()),
            },
            ToolRequest {
                id: "tool-3".to_string(),
                name: ToolName::WriteFile,
                action: ActionKind::Write,
                target: Some("never.txt".to_string()),
                raw_arguments: Some(r#"{"path":"never.txt","content":"never"}"#.to_string()),
            },
        ];
        let instructions = ProjectInstructions::default();
        let memory = MemoryBlock::default();
        let mcp_registry = McpRegistry::default();
        let hooks = HookRunner::default();
        let mut cost_tracker = CostTracker::new(None);
        let cancel = CancelToken::new();
        let task_registry = TaskRegistry::new("tool-turns-disallowed".to_string());
        let mut background_workflows = Vec::new();
        let mut sampling_state = RuntimeSamplingRequestState::new();
        let policy = policy_for_tool_execution(&config);
        let step_context = RuntimeStepContext::new(
            &config,
            cwd.path(),
            AgentToolPolicyContext::new(Some(&allowed), Some("test child")),
            1,
            true,
            &policy,
            &instructions,
            &memory,
            &mcp_registry,
            &hooks,
            &cancel,
            &task_registry,
            None,
            None,
            None,
            None,
            None,
        );

        let outcome = run_tool_turns(RuntimeToolTurnsContext {
            step_context,
            sampling_state: &mut sampling_state,
            operation: None,
            io: RuntimeToolTurnsIo {
                events: &mut events,
                sink: &mut sink,
                conversation: &mut conversation,
                history_writer: None,
                cost_tracker: &mut cost_tracker,
                background_workflows: &mut background_workflows,
            },
            tool_requests: &requests,
            checkpoint_observer: None,
            executors: RuntimeToolTurnsExecutors {
                workflow_child_executor: unused_child_executor::<SharedEventBuffer>,
                batch_child_executor: unused_child_executor::<io::Sink>,
            },
        })
        .expect("run tool turns");

        assert!(matches!(
            outcome,
            ToolTurnOutcome::Return {
                status: RunStatus::Failed,
                ..
            }
        ));
        assert_eq!(sampling_state.tool_cursor_position(), 3);
        assert_eq!(conversation.messages.len(), 3);
        for (index, (expected_id, expected_status)) in [
            ("tool-1", ToolStatus::Failed),
            ("tool-2", ToolStatus::Cancelled),
            ("tool-3", ToolStatus::Cancelled),
        ]
        .iter()
        .enumerate()
        {
            let Message::Tool {
                tool_call_id,
                terminal: Some(terminal),
                ..
            } = &conversation.messages[index]
            else {
                panic!("expected terminal-aware tool message at {index}")
            };
            assert_eq!(tool_call_id, expected_id);
            assert_eq!(terminal.started, ToolInvocationStarted::No);
            assert_eq!(terminal.status, *expected_status);
        }

        let emitted = String::from_utf8(sink.writer_mut().clone()).expect("jsonl events");
        let events = emitted
            .lines()
            .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
            .collect::<Vec<_>>();
        for id in ["tool-1", "tool-2", "tool-3"] {
            assert_eq!(
                events
                    .iter()
                    .filter(|event| {
                        event["type"] == "tool.call.requested" && event["payload"]["id"] == id
                    })
                    .count(),
                1,
                "missing or duplicate requested event for {id}"
            );
            assert_eq!(
                events
                    .iter()
                    .filter(|event| {
                        event["type"] == "tool.call.completed" && event["payload"]["id"] == id
                    })
                    .count(),
                1,
                "missing or duplicate completed event for {id}"
            );
        }
    }

    #[test]
    fn run_tool_turns_closes_requests_after_subagent_batch_event_io_error() {
        let cwd = tempfile::tempdir().expect("cwd");
        let mut config = config_with_external(Vec::new());
        config.approval_mode = ApprovalMode::FullAuto;
        config.output_format = OutputFormat::Text;
        config.subagents.limits.max_running = 2;
        let mut events = EventFactory::new("tool-turn-batch-event-error".to_string());
        let mut sink = EventSink::new(FailThirdFlush::default(), OutputFormat::Text);
        let mut conversation = Conversation::new();
        let requests = ["one", "two", "three"]
            .into_iter()
            .map(|id| ToolRequest {
                id: id.to_string(),
                name: ToolName::Subagent,
                action: ActionKind::Agent,
                target: Some(format!("inspect {id}")),
                raw_arguments: Some(
                    json!({"mode":"sync",
                        "description": format!("inspect {id}"),
                        "prompt": format!("inspect {id}")
                    })
                    .to_string(),
                ),
            })
            .collect::<Vec<_>>();
        let instructions = ProjectInstructions::default();
        let memory = MemoryBlock::default();
        let mcp_registry = McpRegistry::default();
        let hooks = HookRunner::default();
        let mut cost_tracker = CostTracker::new(None);
        let cancel = CancelToken::new();
        let task_registry = TaskRegistry::new("tool-turn-batch-event-error".to_string());
        let mut background_workflows = Vec::new();
        let mut sampling_state = RuntimeSamplingRequestState::new();
        let policy = policy_for_tool_execution(&config);
        let step_context = RuntimeStepContext::new(
            &config,
            cwd.path(),
            AgentToolPolicyContext::unrestricted(),
            0,
            true,
            &policy,
            &instructions,
            &memory,
            &mcp_registry,
            &hooks,
            &cancel,
            &task_registry,
            None,
            None,
            None,
            None,
            None,
        );

        let error = match run_tool_turns(RuntimeToolTurnsContext {
            step_context,
            sampling_state: &mut sampling_state,
            operation: None,
            io: RuntimeToolTurnsIo {
                events: &mut events,
                sink: &mut sink,
                conversation: &mut conversation,
                history_writer: None,
                cost_tracker: &mut cost_tracker,
                background_workflows: &mut background_workflows,
            },
            tool_requests: &requests,
            checkpoint_observer: None,
            executors: RuntimeToolTurnsExecutors {
                workflow_child_executor: unused_child_executor::<SharedEventBuffer>,
                batch_child_executor: delayed_batch_child_executor::<io::Sink>,
            },
        }) {
            Err(error) => error,
            Ok(_) => panic!("event I/O error must remain visible to the caller"),
        };

        assert!(error.to_string().contains("event consumer disconnected"));
        assert_eq!(sampling_state.tool_cursor_position(), 3);
        assert_eq!(conversation.messages.len(), 3);
        assert!(matches!(
            &conversation.messages[0],
            Message::Tool {
                terminal: Some(terminal),
                ..
            } if terminal.status == ToolStatus::Completed
        ));
        assert!(matches!(
            &conversation.messages[1],
            Message::Tool {
                terminal: Some(terminal),
                ..
            } if terminal.status == ToolStatus::Failed
                && terminal.started == ToolInvocationStarted::No
        ));
        assert!(matches!(
            &conversation.messages[2],
            Message::Tool {
                terminal: Some(terminal),
                ..
            } if terminal.status == ToolStatus::Cancelled
                && terminal.started == ToolInvocationStarted::No
        ));
    }

    #[test]
    fn run_tool_turns_preserves_known_current_result_after_event_io_error() {
        let cwd = tempfile::tempdir().expect("cwd");
        std::fs::write(cwd.path().join("one.txt"), "one\n").expect("write fixture");
        let mut config = config_with_external(Vec::new());
        config.approval_mode = ApprovalMode::FullAuto;
        config.output_format = OutputFormat::Text;
        config.tools.max_read_parallel = 1;
        let mut events = EventFactory::new("tool-turn-normal-event-error".to_string());
        let mut sink = EventSink::new(FailSecondFlush::default(), OutputFormat::Text);
        let mut conversation = Conversation::new();
        let requests = vec![
            ToolRequest {
                id: "read-one".to_string(),
                name: ToolName::ReadFile,
                action: ActionKind::Read,
                target: Some("one.txt".to_string()),
                raw_arguments: Some(r#"{"path":"one.txt"}"#.to_string()),
            },
            ToolRequest {
                id: "never-run".to_string(),
                name: ToolName::Bash,
                action: ActionKind::Shell,
                target: Some("printf never".to_string()),
                raw_arguments: Some(r#"{"command":"printf never"}"#.to_string()),
            },
        ];
        let instructions = ProjectInstructions::default();
        let memory = MemoryBlock::default();
        let mcp_registry = McpRegistry::default();
        let hooks = HookRunner::default();
        let mut cost_tracker = CostTracker::new(None);
        let cancel = CancelToken::new();
        let task_registry = TaskRegistry::new("tool-turn-normal-event-error".to_string());
        let mut background_workflows = Vec::new();
        let mut sampling_state = RuntimeSamplingRequestState::new();
        let policy = policy_for_tool_execution(&config);
        let step_context = RuntimeStepContext::new(
            &config,
            cwd.path(),
            AgentToolPolicyContext::unrestricted(),
            0,
            true,
            &policy,
            &instructions,
            &memory,
            &mcp_registry,
            &hooks,
            &cancel,
            &task_registry,
            None,
            None,
            None,
            None,
            None,
        );

        let error = match run_tool_turns(RuntimeToolTurnsContext {
            step_context,
            sampling_state: &mut sampling_state,
            operation: None,
            io: RuntimeToolTurnsIo {
                events: &mut events,
                sink: &mut sink,
                conversation: &mut conversation,
                history_writer: None,
                cost_tracker: &mut cost_tracker,
                background_workflows: &mut background_workflows,
            },
            tool_requests: &requests,
            checkpoint_observer: None,
            executors: RuntimeToolTurnsExecutors {
                workflow_child_executor: unused_child_executor::<SharedEventBuffer>,
                batch_child_executor: unused_child_executor::<io::Sink>,
            },
        }) {
            Err(error) => error,
            Ok(_) => panic!("event I/O error must remain visible to the caller"),
        };

        assert!(
            error
                .to_string()
                .contains("tool event consumer disconnected")
        );
        assert_eq!(sampling_state.tool_cursor_position(), 2);
        assert_eq!(conversation.messages.len(), 2);
        assert!(matches!(
            &conversation.messages[0],
            Message::Tool {
                terminal: Some(terminal),
                ..
            } if terminal.status == ToolStatus::Completed
        ));
        assert!(matches!(
            &conversation.messages[1],
            Message::Tool {
                terminal: Some(terminal),
                ..
            } if terminal.status == ToolStatus::Cancelled
                && terminal.started == ToolInvocationStarted::No
        ));
    }

    #[test]
    fn run_tool_turns_preserves_invalid_input_after_pre_dispatch_event_io_error() {
        let cwd = tempfile::tempdir().expect("cwd");
        let mut config = config_with_external(Vec::new());
        config.approval_mode = ApprovalMode::FullAuto;
        config.output_format = OutputFormat::Text;
        config.tools.max_read_parallel = 1;
        let mut events = EventFactory::new("tool-turn-invalid-event-error".to_string());
        let mut sink = EventSink::new(FailSecondFlush::default(), OutputFormat::Text);
        let mut conversation = Conversation::new();
        let requests = vec![
            ToolRequest {
                id: "invalid-read".to_string(),
                name: ToolName::ReadFile,
                action: ActionKind::Read,
                target: None,
                raw_arguments: Some(r#"{}"#.to_string()),
            },
            ToolRequest {
                id: "never-run".to_string(),
                name: ToolName::Bash,
                action: ActionKind::Shell,
                target: Some("printf never".to_string()),
                raw_arguments: Some(r#"{"command":"printf never"}"#.to_string()),
            },
        ];
        let instructions = ProjectInstructions::default();
        let memory = MemoryBlock::default();
        let mcp_registry = McpRegistry::default();
        let hooks = HookRunner::default();
        let mut cost_tracker = CostTracker::new(None);
        let cancel = CancelToken::new();
        let task_registry = TaskRegistry::new("tool-turn-invalid-event-error".to_string());
        let mut background_workflows = Vec::new();
        let mut sampling_state = RuntimeSamplingRequestState::new();
        let policy = policy_for_tool_execution(&config);
        let step_context = RuntimeStepContext::new(
            &config,
            cwd.path(),
            AgentToolPolicyContext::unrestricted(),
            0,
            true,
            &policy,
            &instructions,
            &memory,
            &mcp_registry,
            &hooks,
            &cancel,
            &task_registry,
            None,
            None,
            None,
            None,
            None,
        );

        let error = match run_tool_turns(RuntimeToolTurnsContext {
            step_context,
            sampling_state: &mut sampling_state,
            operation: None,
            io: RuntimeToolTurnsIo {
                events: &mut events,
                sink: &mut sink,
                conversation: &mut conversation,
                history_writer: None,
                cost_tracker: &mut cost_tracker,
                background_workflows: &mut background_workflows,
            },
            tool_requests: &requests,
            checkpoint_observer: None,
            executors: RuntimeToolTurnsExecutors {
                workflow_child_executor: unused_child_executor::<SharedEventBuffer>,
                batch_child_executor: unused_child_executor::<io::Sink>,
            },
        }) {
            Err(error) => error,
            Ok(_) => panic!("event I/O error must remain visible to the caller"),
        };

        assert!(
            error
                .to_string()
                .contains("tool event consumer disconnected")
        );
        assert_eq!(sampling_state.tool_cursor_position(), 2);
        assert_eq!(conversation.messages.len(), 2);
        assert!(matches!(
            &conversation.messages[0],
            Message::Tool {
                terminal: Some(terminal),
                ..
            } if terminal.status == ToolStatus::Failed
                && terminal.started == ToolInvocationStarted::No
        ));
        assert!(matches!(
            &conversation.messages[1],
            Message::Tool {
                terminal: Some(terminal),
                ..
            } if terminal.status == ToolStatus::Cancelled
                && terminal.started == ToolInvocationStarted::No
        ));
    }

    #[test]
    fn run_tool_turns_preserves_readonly_batch_results_after_event_io_error() {
        let cwd = tempfile::tempdir().expect("cwd");
        std::fs::write(cwd.path().join("one.txt"), "one\n").expect("write first fixture");
        std::fs::write(cwd.path().join("two.txt"), "two\n").expect("write second fixture");
        let mut config = config_with_external(Vec::new());
        config.approval_mode = ApprovalMode::FullAuto;
        config.output_format = OutputFormat::Text;
        config.tools.max_read_parallel = 2;
        let mut events = EventFactory::new("tool-turn-readonly-event-error".to_string());
        let mut sink = EventSink::new(FailThirdFlush::default(), OutputFormat::Text);
        let mut conversation = Conversation::new();
        let requests = vec![
            ToolRequest {
                id: "read-one".to_string(),
                name: ToolName::ReadFile,
                action: ActionKind::Read,
                target: Some("one.txt".to_string()),
                raw_arguments: Some(r#"{"path":"one.txt"}"#.to_string()),
            },
            ToolRequest {
                id: "read-two".to_string(),
                name: ToolName::ReadFile,
                action: ActionKind::Read,
                target: Some("two.txt".to_string()),
                raw_arguments: Some(r#"{"path":"two.txt"}"#.to_string()),
            },
            ToolRequest {
                id: "never-run".to_string(),
                name: ToolName::Bash,
                action: ActionKind::Shell,
                target: Some("printf never".to_string()),
                raw_arguments: Some(r#"{"command":"printf never"}"#.to_string()),
            },
        ];
        let instructions = ProjectInstructions::default();
        let memory = MemoryBlock::default();
        let mcp_registry = McpRegistry::default();
        let hooks = HookRunner::default();
        let mut cost_tracker = CostTracker::new(None);
        let cancel = CancelToken::new();
        let task_registry = TaskRegistry::new("tool-turn-readonly-event-error".to_string());
        let mut background_workflows = Vec::new();
        let mut sampling_state = RuntimeSamplingRequestState::new();
        let policy = policy_for_tool_execution(&config);
        let step_context = RuntimeStepContext::new(
            &config,
            cwd.path(),
            AgentToolPolicyContext::unrestricted(),
            0,
            true,
            &policy,
            &instructions,
            &memory,
            &mcp_registry,
            &hooks,
            &cancel,
            &task_registry,
            None,
            None,
            None,
            None,
            None,
        );

        let error = match run_tool_turns(RuntimeToolTurnsContext {
            step_context,
            sampling_state: &mut sampling_state,
            operation: None,
            io: RuntimeToolTurnsIo {
                events: &mut events,
                sink: &mut sink,
                conversation: &mut conversation,
                history_writer: None,
                cost_tracker: &mut cost_tracker,
                background_workflows: &mut background_workflows,
            },
            tool_requests: &requests,
            checkpoint_observer: None,
            executors: RuntimeToolTurnsExecutors {
                workflow_child_executor: unused_child_executor::<SharedEventBuffer>,
                batch_child_executor: unused_child_executor::<io::Sink>,
            },
        }) {
            Err(error) => error,
            Ok(_) => panic!("event I/O error must remain visible to the caller"),
        };

        assert!(error.to_string().contains("event consumer disconnected"));
        assert_eq!(sampling_state.tool_cursor_position(), 3);
        assert_eq!(conversation.messages.len(), 3);
        for message in &conversation.messages[..2] {
            assert!(matches!(
                message,
                Message::Tool {
                    terminal: Some(terminal),
                    ..
                } if terminal.status == ToolStatus::Completed
            ));
        }
        assert!(matches!(
            &conversation.messages[2],
            Message::Tool {
                terminal: Some(terminal),
                ..
            } if terminal.status == ToolStatus::Cancelled
                && terminal.started == ToolInvocationStarted::No
        ));
    }

    #[test]
    fn run_tool_turns_degrades_history_and_keeps_sibling_running() {
        let cwd = tempfile::tempdir().expect("cwd");
        std::fs::write(cwd.path().join("one.txt"), "one\n").expect("write first fixture");
        std::fs::write(cwd.path().join("two.txt"), "two\n").expect("write second fixture");
        let (_history, mut history_writer) =
            history_writer_that_fails_on_append("readonly sibling history failure");
        let mut config = config_with_external(Vec::new());
        config.approval_mode = ApprovalMode::FullAuto;
        config.tools.max_read_parallel = 2;
        let requests = vec![
            ToolRequest {
                id: "read-one".to_string(),
                name: ToolName::ReadFile,
                action: ActionKind::Read,
                target: Some("one.txt".to_string()),
                raw_arguments: Some(r#"{"path":"one.txt"}"#.to_string()),
            },
            ToolRequest {
                id: "read-two".to_string(),
                name: ToolName::ReadFile,
                action: ActionKind::Read,
                target: Some("two.txt".to_string()),
                raw_arguments: Some(r#"{"path":"two.txt"}"#.to_string()),
            },
            ToolRequest {
                id: "sibling".to_string(),
                name: ToolName::Bash,
                action: ActionKind::Shell,
                // Portable across the host shells used by the test matrix:
                // the degraded turn must still run this sibling request.
                target: Some("echo never".to_string()),
                raw_arguments: Some(r#"{"command":"echo never"}"#.to_string()),
            },
        ];
        let mut events = EventFactory::new("tool-turn-history-error".to_string());
        let mut sink = EventSink::new(Vec::new(), OutputFormat::Jsonl);
        let mut conversation = Conversation::new();
        let instructions = ProjectInstructions::default();
        let memory = MemoryBlock::default();
        let mcp_registry = McpRegistry::default();
        let hooks = HookRunner::default();
        let mut cost_tracker = CostTracker::new(None);
        let cancel = CancelToken::new();
        let task_registry = TaskRegistry::new("tool-turn-history-error".to_string());
        let mut background_workflows = Vec::new();
        let mut sampling_state = RuntimeSamplingRequestState::new();
        let policy = policy_for_tool_execution(&config);
        let step_context = RuntimeStepContext::new(
            &config,
            cwd.path(),
            AgentToolPolicyContext::unrestricted(),
            0,
            true,
            &policy,
            &instructions,
            &memory,
            &mcp_registry,
            &hooks,
            &cancel,
            &task_registry,
            None,
            None,
            None,
            None,
            None,
        );

        let outcome = run_tool_turns(RuntimeToolTurnsContext {
            step_context,
            sampling_state: &mut sampling_state,
            operation: None,
            io: RuntimeToolTurnsIo {
                events: &mut events,
                sink: &mut sink,
                conversation: &mut conversation,
                history_writer: Some(&mut history_writer),
                cost_tracker: &mut cost_tracker,
                background_workflows: &mut background_workflows,
            },
            tool_requests: &requests,
            checkpoint_observer: None,
            executors: RuntimeToolTurnsExecutors {
                workflow_child_executor: unused_child_executor::<SharedEventBuffer>,
                batch_child_executor: unused_child_executor::<io::Sink>,
            },
        })
        .expect("a history append failure must not fail the tool turn");

        // Persistence is degraded, but the batch and its sibling stay live:
        // the read-only results were recorded in memory and the turn went on
        // to run the remaining request to completion.
        assert!(history_writer.is_degraded());
        assert!(matches!(outcome, ToolTurnOutcome::Continue));
        assert_eq!(sampling_state.tool_cursor_position(), 3);
        assert_eq!(
            conversation
                .messages
                .iter()
                .map(|message| match message {
                    Message::Tool {
                        tool_call_id,
                        terminal: Some(terminal),
                        ..
                    } => (tool_call_id.as_str(), terminal.status),
                    _ => panic!("expected terminal-aware tool result"),
                })
                .collect::<Vec<_>>(),
            [
                ("read-one", ToolStatus::Completed),
                ("read-two", ToolStatus::Completed),
                // The sibling is no longer force-cancelled by the persistence
                // failure: the degraded turn keeps going and runs it.
                ("sibling", ToolStatus::Completed),
            ]
        );
    }

    #[test]
    fn tool_turn_closes_unstarted_siblings_on_cancel() {
        struct CancelHandler {
            calls: Cell<usize>,
        }

        impl RuntimeUserInputHandler for CancelHandler {
            fn request_user_input(
                &self,
                _request: &crate::lifecycle::RuntimeUserInputRequest,
            ) -> io::Result<Option<crate::lifecycle::RuntimeUserInputResponse>> {
                self.calls.set(self.calls.get() + 1);
                Ok(None)
            }
        }

        let cwd = tempfile::tempdir().expect("cwd");
        let mut config = config_with_external(Vec::new());
        config.approval_mode = ApprovalMode::FullAuto;
        let mut events = EventFactory::new("tool-turn-cancel-siblings".to_string());
        let mut sink = EventSink::new(Vec::new(), OutputFormat::Jsonl);
        let mut conversation = Conversation::new();
        let requests = ["tool-1", "tool-2", "tool-3"]
            .into_iter()
            .map(|id| ToolRequest {
                id: id.to_string(),
                name: ToolName::AskUserQuestion,
                action: ActionKind::Read,
                target: Some("Continue?".to_string()),
                raw_arguments: Some(
                    r#"{"questions":[{"header":"Confirm","question":"Continue?","options":[{"label":"yes","description":"Continue"},{"label":"no","description":"Stop"}]}]}"#
                        .to_string(),
                ),
            })
            .collect::<Vec<_>>();
        let instructions = ProjectInstructions::default();
        let memory = MemoryBlock::default();
        let mcp_registry = McpRegistry::default();
        let hooks = HookRunner::default();
        let mut cost_tracker = CostTracker::new(None);
        let cancel = CancelToken::new();
        let task_registry = TaskRegistry::new("tool-turn-cancel-siblings".to_string());
        let mut background_workflows = Vec::new();
        let mut sampling_state = RuntimeSamplingRequestState::new();
        let policy = policy_for_tool_execution(&config);
        let handler = CancelHandler {
            calls: Cell::new(0),
        };
        let step_context = RuntimeStepContext::new(
            &config,
            cwd.path(),
            AgentToolPolicyContext::new(None, None),
            0,
            true,
            &policy,
            &instructions,
            &memory,
            &mcp_registry,
            &hooks,
            &cancel,
            &task_registry,
            None,
            None,
            None,
            Some(&handler),
            None,
        );

        let outcome = run_tool_turns(RuntimeToolTurnsContext {
            step_context,
            sampling_state: &mut sampling_state,
            operation: None,
            io: RuntimeToolTurnsIo {
                events: &mut events,
                sink: &mut sink,
                conversation: &mut conversation,
                history_writer: None,
                cost_tracker: &mut cost_tracker,
                background_workflows: &mut background_workflows,
            },
            tool_requests: &requests,
            checkpoint_observer: None,
            executors: RuntimeToolTurnsExecutors {
                workflow_child_executor: unused_child_executor::<SharedEventBuffer>,
                batch_child_executor: unused_child_executor::<io::Sink>,
            },
        })
        .expect("run cancelled tool turn");

        assert!(matches!(
            outcome,
            ToolTurnOutcome::Return {
                status: RunStatus::Cancelled,
                ..
            }
        ));
        assert_eq!(
            handler.calls.get(),
            1,
            "unstarted siblings must not execute"
        );
        assert_eq!(sampling_state.tool_cursor_position(), 3);
        assert_eq!(conversation.messages.len(), 3);
        for (index, message) in conversation.messages.iter().enumerate() {
            let Message::Tool {
                tool_call_id,
                terminal: Some(terminal),
                ..
            } = message
            else {
                panic!("expected terminal-aware tool message at {index}")
            };
            assert_eq!(tool_call_id, &requests[index].id);
            assert_eq!(terminal.status, ToolStatus::Cancelled);
            assert_eq!(
                terminal.started,
                if index == 0 {
                    ToolInvocationStarted::Yes
                } else {
                    ToolInvocationStarted::No
                }
            );
        }
        assert_one_terminal_event_pair_per_call(&mut sink, &requests);
    }

    #[test]
    fn tool_turn_closes_all_pending_calls_when_cancelled_before_dispatch() {
        let cwd = tempfile::tempdir().expect("cwd");
        let mut config = config_with_external(Vec::new());
        config.approval_mode = ApprovalMode::FullAuto;
        let mut events = EventFactory::new("tool-turn-pre-cancel".to_string());
        let mut sink = EventSink::new(Vec::new(), OutputFormat::Jsonl);
        let mut conversation = Conversation::new();
        let requests = ["tool-1", "tool-2", "tool-3"]
            .into_iter()
            .map(|id| ToolRequest {
                id: id.to_string(),
                name: ToolName::Bash,
                action: ActionKind::Shell,
                target: Some("sleep 5".to_string()),
                raw_arguments: Some(r#"{"command":"sleep 5"}"#.to_string()),
            })
            .collect::<Vec<_>>();
        let instructions = ProjectInstructions::default();
        let memory = MemoryBlock::default();
        let mcp_registry = McpRegistry::default();
        let hooks = HookRunner::default();
        let mut cost_tracker = CostTracker::new(None);
        let cancel = CancelToken::new();
        cancel.cancel();
        let task_registry = TaskRegistry::new("tool-turn-pre-cancel".to_string());
        let mut background_workflows = Vec::new();
        let mut sampling_state = RuntimeSamplingRequestState::new();
        let policy = policy_for_tool_execution(&config);
        let step_context = RuntimeStepContext::new(
            &config,
            cwd.path(),
            AgentToolPolicyContext::new(None, None),
            0,
            true,
            &policy,
            &instructions,
            &memory,
            &mcp_registry,
            &hooks,
            &cancel,
            &task_registry,
            None,
            None,
            None,
            None,
            None,
        );

        let outcome = run_tool_turns(RuntimeToolTurnsContext {
            step_context,
            sampling_state: &mut sampling_state,
            operation: None,
            io: RuntimeToolTurnsIo {
                events: &mut events,
                sink: &mut sink,
                conversation: &mut conversation,
                history_writer: None,
                cost_tracker: &mut cost_tracker,
                background_workflows: &mut background_workflows,
            },
            tool_requests: &requests,
            checkpoint_observer: None,
            executors: RuntimeToolTurnsExecutors {
                workflow_child_executor: unused_child_executor::<SharedEventBuffer>,
                batch_child_executor: unused_child_executor::<io::Sink>,
            },
        })
        .expect("run pre-cancelled tool turn");

        assert!(matches!(
            outcome,
            ToolTurnOutcome::Return {
                status: RunStatus::Cancelled,
                ..
            }
        ));
        assert_eq!(sampling_state.tool_cursor_position(), 3);
        assert_eq!(conversation.messages.len(), 3);
        for message in &conversation.messages {
            assert!(matches!(
                message,
                Message::Tool {
                    terminal: Some(terminal),
                    ..
                } if terminal.status == ToolStatus::Cancelled
                    && terminal.started == ToolInvocationStarted::No
            ));
        }
        assert_one_terminal_event_pair_per_call(&mut sink, &requests);
        assert!(task_registry.list().is_empty(), "no shell task may start");
    }

    fn assert_one_terminal_event_pair_per_call(
        sink: &mut EventSink<Vec<u8>>,
        requests: &[ToolRequest],
    ) {
        let emitted = String::from_utf8(sink.writer_mut().clone()).expect("jsonl events");
        let events = emitted
            .lines()
            .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
            .collect::<Vec<_>>();
        for request in requests {
            for event_type in ["tool.call.requested", "tool.call.completed"] {
                assert_eq!(
                    events
                        .iter()
                        .filter(|event| {
                            event["type"] == event_type && event["payload"]["id"] == request.id
                        })
                        .count(),
                    1,
                    "expected one {event_type} event for {}",
                    request.id
                );
            }
        }
    }

    #[test]
    fn sequential_subagents_stop_after_first_child_crosses_budget() {
        let cwd = tempfile::tempdir().expect("cwd");
        let mut config = config_with_external(Vec::new());
        config.approval_mode = ApprovalMode::FullAuto;
        config.budget.max_cost_usd_micros = Some(1_000_000);
        let subagent_request = |id: &str, prompt: &str| ToolRequest {
            id: id.to_string(),
            name: ToolName::Subagent,
            action: ActionKind::Agent,
            target: Some(prompt.to_string()),
            raw_arguments: Some(
                json!({"mode":"sync",
                    "description": prompt,
                    "prompt": prompt
                })
                .to_string(),
            ),
        };
        let requests = [
            subagent_request("child-1", "first child"),
            subagent_request("child-2", "second child"),
        ];
        let mut events = EventFactory::new("sequential-subagent-budget".to_string());
        let mut sink = EventSink::new(Vec::new(), OutputFormat::Jsonl);
        let mut conversation = Conversation::new();
        let instructions = ProjectInstructions::default();
        let memory = MemoryBlock::default();
        let mcp_registry = McpRegistry::default();
        let hooks = HookRunner::default();
        let mut cost_tracker = CostTracker::new(None);
        let cancel = CancelToken::new();
        let task_registry = TaskRegistry::new("sequential-subagent-budget".to_string());
        let mut background_workflows = Vec::new();
        let mut sampling_state = RuntimeSamplingRequestState::new();
        let policy = policy_for_tool_execution(&config);
        let step_context = RuntimeStepContext::new(
            &config,
            cwd.path(),
            AgentToolPolicyContext::unrestricted(),
            0,
            true,
            &policy,
            &instructions,
            &memory,
            &mcp_registry,
            &hooks,
            &cancel,
            &task_registry,
            None,
            None,
            None,
            None,
            None,
        );

        let outcome = run_tool_turns(RuntimeToolTurnsContext {
            step_context,
            sampling_state: &mut sampling_state,
            operation: None,
            io: RuntimeToolTurnsIo {
                events: &mut events,
                sink: &mut sink,
                conversation: &mut conversation,
                history_writer: None,
                cost_tracker: &mut cost_tracker,
                background_workflows: &mut background_workflows,
            },
            tool_requests: &requests,
            checkpoint_observer: None,
            executors: RuntimeToolTurnsExecutors {
                workflow_child_executor: unused_child_executor::<SharedEventBuffer>,
                batch_child_executor: budget_crossing_child_executor::<io::Sink>,
            },
        })
        .expect("run sequential subagent turns");

        match outcome {
            ToolTurnOutcome::Return {
                status,
                error,
                terminal: _,
            } => {
                assert_eq!(status, RunStatus::Failed);
                assert!(
                    error
                        .as_deref()
                        .is_some_and(|error| error.contains("budget stopped"))
                );
            }
            ToolTurnOutcome::Continue => panic!("budget crossing must stop the tool turn"),
        }
        assert_eq!(cost_tracker.totals().input_tokens, 10_000_000);
        assert!(cost_tracker.totals().estimated_cost_usd > 1.0);
        assert_eq!(conversation.messages.len(), 2);
        assert!(matches!(
            &conversation.messages[0],
            Message::Tool {
                tool_call_id,
                terminal: Some(terminal),
                ..
            } if tool_call_id == "child-1"
                && terminal.status == ToolStatus::Completed
                && terminal.started == ToolInvocationStarted::Yes
        ));
        assert!(matches!(
            &conversation.messages[1],
            Message::Tool {
                tool_call_id,
                terminal: Some(terminal),
                ..
            } if tool_call_id == "child-2"
                && terminal.status == ToolStatus::Cancelled
                && terminal.started == ToolInvocationStarted::No
        ));
        let output = String::from_utf8(sink.writer_mut().clone()).expect("jsonl is utf8");
        assert_eq!(output.matches("\"type\":\"usage.updated\"").count(), 1);
        assert_one_terminal_event_pair_per_call(&mut sink, &requests);

        let mut admission_state = RuntimeSamplingRequestState::new();
        let mut admission_conversation = Conversation::new();
        let admission_outcome = run_normal_tool_turn(RuntimeNormalToolTurnContext {
            sampling_state: &mut admission_state,
            request: RuntimeNormalToolTurnRequest {
                config: &config,
                cwd: cwd.path(),
                tool_request: &requests[1],
                subagent_depth: 0,
                emit_deltas: false,
                goal_mode: false,
                headless: false,
                policy: &policy,
                root_task_id: None,
                task_id: None,
                child_budget: None,
            },
            io: RuntimeNormalToolTurnIo {
                events: &mut events,
                sink: &mut sink,
                conversation: &mut admission_conversation,
                history_writer: None,
                cost_tracker: &mut cost_tracker,
                background_workflows: &mut background_workflows,
            },
            services: RuntimeNormalToolTurnServices {
                instructions: &instructions,
                memory: &memory,
                mcp_registry: &mcp_registry,
                hooks: &hooks,
            },
            runtime: RuntimeNormalToolTurnRuntime {
                cancel: &cancel,
                steer_handle: None,
                task_registry: &task_registry,
                workflow_ipc: None,
                workflow_lifecycle_ingress: None,
                wait_for_background_workflows: true,
            },
            interactions: RuntimeNormalToolTurnInteractions {
                approval_handler: None,
                permission_handler: None,
                permission_handler_owned: None,
                user_input_handler: None,
                mcp_elicitation_handler: None,
                provider_response_ingress: None,
            },
            extensions: None,
            executors: RuntimeNormalToolTurnExecutors {
                subagent_child_executor: unused_child_executor::<io::Sink>,
                workflow_child_executor: unused_child_executor::<SharedEventBuffer>,
            },
        })
        .expect("reject already exhausted child admission");

        assert!(matches!(
            admission_outcome.outcome,
            ToolTurnOutcome::Return {
                status: RunStatus::Failed,
                ..
            }
        ));
        assert!(admission_outcome.event_error.is_none());
        assert!(matches!(
            admission_conversation.messages.as_slice(),
            [Message::Tool {
                tool_call_id,
                terminal: Some(terminal),
                ..
            }] if tool_call_id == "child-2"
                && terminal.status == ToolStatus::Failed
                && terminal.started == ToolInvocationStarted::No
        ));
    }

    #[test]
    fn terminal_tool_turn_carries_status_and_optional_error() {
        match terminal_tool_turn(RunStatus::Failed, Some("tool failed".to_string())) {
            ToolTurnOutcome::Return {
                status,
                error,
                terminal: _,
            } => {
                assert_eq!(status, RunStatus::Failed);
                assert_eq!(error.as_deref(), Some("tool failed"));
            }
            ToolTurnOutcome::Continue => panic!("terminal tool turn must return"),
        }
    }

    // Batch partitioning is owned and tested by BudgetController: the tool
    // turn must not derive shares from the original config independently of
    // the controller's consumed and reserved state.
}
