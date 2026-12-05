use std::io;
use std::io::Write;
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

use orca_core::cancel::CancelToken;
use orca_core::config::{HistoryMode, RunConfig};
use orca_core::conversation::Message;
use orca_core::event_schema::{EventEnvelope, EventType, RunStatus};
use orca_core::event_sink::EventObserver;
use orca_core::subagent_types::SubagentType;

use crate::agent_child::ChildAgentActivity;
use crate::child_agent_types::{
    ChildAgentActivityEmitter, ChildAgentActivityPublisher, SubagentActivityPayload,
};
use crate::lifecycle::RuntimePermissionRequestHandler;
use crate::prompt_queue::QueueCloseReason;
use crate::runtime_host::{
    HostedTurnRequest, OperationHandle, OperationOutcome, RuntimeHostHandle, RuntimeThreadHandle,
    TaskQueueClosed,
};
use crate::runtime_surface::DisplayText;

/// The role context pinned ahead of a delegated child's task. It is the
/// child's first message; a transcript of the child starts after it.
pub(crate) const DELEGATED_CHILD_CONTEXT: &str = "You are a delegated child agent. Work only on this \
    delegated task and keep all tool activity in this thread.";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum AgentRunMode {
    Sync,
    Async,
}

#[derive(Clone, Debug)]
pub(crate) struct AgentThreadPolicy {
    pub(crate) subagent_type: SubagentType,
    pub(crate) depth: u32,
    pub(crate) task_id: Option<String>,
    pub(crate) continued_task: Arc<Mutex<Option<String>>>,
    pub(crate) task_gated: bool,
}

/// UI continuation is an execution attempt in the original shared scope.
/// The original launcher settles its first attempt; later UI turns own theirs.
pub(crate) struct AgentTurnAdmission {
    pub(crate) task_id: String,
    registry: crate::tasks::TaskRegistry,
    managed: bool,
    settled: bool,
}

impl AgentTurnAdmission {
    pub(crate) fn acquire(
        policy: &AgentThreadPolicy,
        registry: &crate::tasks::TaskRegistry,
        limits: orca_core::subagent_config::SubagentLimits,
        prompt: &str,
        parent: Option<&str>,
        cancel: &CancelToken,
    ) -> io::Result<Self> {
        let mut continued = policy
            .continued_task
            .lock()
            .map_err(|_| io::Error::other("agent continuation identity lock poisoned"))?;
        let current = continued
            .as_ref()
            .or(policy.task_id.as_ref())
            .and_then(|id| registry.get(id));
        if current.is_none() {
            return Err(io::Error::other(
                "agent task is absent from its owning execution scope",
            ));
        }
        if current.as_ref().is_some_and(|record| {
            record.status.is_active()
                && (record.stop_requested || record.control.cancel.is_cancelled())
        }) {
            return Err(io::Error::other(
                "agent continuation stopped before execution",
            ));
        }
        if policy.task_gated
            && current
                .as_ref()
                .is_some_and(|record| !record.status.is_active())
        {
            return Err(io::Error::other("the agent has finished"));
        }
        let scope = registry.execution_scope(&limits);
        let (task_id, managed) =
            if let Some(record) = current.as_ref().filter(|record| record.status.is_active()) {
                (record.id.clone(), continued.is_some())
            } else {
                let submission = scope
                    .submit_subagent(
                        prompt.to_string(),
                        Some(policy.subagent_type.identifier().into()),
                        parent.map(str::to_owned),
                        chrono::Utc::now().timestamp_millis(),
                    )
                    .map_err(|error| io::Error::other(error.message()))?;
                if submission.cancelled {
                    return Err(io::Error::other("agent continuation parent cancelled"));
                }
                if let Some(thread_id) = current
                    .as_ref()
                    .and_then(|record| record.subagent_child_thread_id.as_deref())
                {
                    registry
                        .bind_subagent_thread(&submission.task_id, thread_id)
                        .map_err(io::Error::other)?;
                }
                *continued = Some(submission.task_id.clone());
                (submission.task_id, true)
            };
        drop(continued);
        let guard = Self {
            task_id,
            registry: registry.clone(),
            managed,
            settled: false,
        };
        loop {
            if cancel.is_cancelled() || registry.is_cancelled(&guard.task_id) {
                return Err(io::Error::other(
                    "agent continuation cancelled before execution",
                ));
            }
            if scope.acquire(&guard.task_id, chrono::Utc::now().timestamp_millis())
                == crate::execution_scope::Admission::Started
            {
                return Ok(guard);
            }
            if registry
                .get(&guard.task_id)
                .is_none_or(|record| !record.status.is_active())
            {
                return Err(io::Error::other(
                    "agent continuation stopped before execution",
                ));
            }
            scope.wait_for_capacity(Some(cancel), Duration::from_millis(50));
        }
    }

    pub(crate) fn finish(
        &mut self,
        result: &crate::lifecycle::AgentLoopResult,
        usage: orca_core::cost_types::UsageTotals,
    ) -> io::Result<()> {
        if self.managed {
            match result.status {
                RunStatus::Success => self.registry.complete_with_usage(
                    &self.task_id,
                    result.final_message.clone().unwrap_or_default(),
                    Some(usage),
                ),
                RunStatus::Cancelled => self.registry.stop_with_usage(
                    &self.task_id,
                    result.error.clone().unwrap_or_else(|| "cancelled".into()),
                    Some(usage),
                ),
                RunStatus::ApprovalRequired => {
                    self.settled = true;
                    return Ok(());
                }
                _ => self.registry.fail_with_usage(
                    &self.task_id,
                    result
                        .error
                        .clone()
                        .unwrap_or_else(|| "agent continuation failed".into()),
                    Some(usage),
                ),
            }
            .map_err(io::Error::other)?;
        }
        self.settled = true;
        Ok(())
    }
    pub(crate) fn suspend(&mut self) {
        self.settled = true;
    }
}

impl Drop for AgentTurnAdmission {
    fn drop(&mut self) {
        if self.managed && !self.settled {
            let _ = self.registry.fail(
                &self.task_id,
                "agent continuation ended before settlement".into(),
            );
        }
    }
}

/// Delivery boundary for a sync child's activity on the parent thread's
/// runtime surface. Only supplied while the generation-owned ingress remains
/// valid; callers without a surface use the standalone registry rail instead.
#[derive(Clone)]
pub(crate) struct AgentSurfaceActivity {
    pub(crate) emitter: Arc<ChildAgentActivityEmitter>,
    pub(crate) description: String,
    pub(crate) batch_id: String,
    pub(crate) batch_size: u32,
}

impl std::fmt::Debug for AgentSurfaceActivity {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("AgentSurfaceActivity")
            .field("description", &self.description)
            .field("batch_id", &self.batch_id)
            .field("batch_size", &self.batch_size)
            .finish_non_exhaustive()
    }
}

impl AgentSurfaceActivity {
    pub(crate) fn publish_terminal(
        &self,
        status: RunStatus,
        output: Option<&str>,
        error: Option<&str>,
        usage: orca_core::cost_types::UsageTotals,
    ) -> io::Result<()> {
        publish_surface_terminal(self, status, output, error, usage)
    }
}

pub(crate) struct ScheduledRunLaunch {
    pub marker: crate::thread_store::SessionRecord,
    pub context: Arc<crate::schedules::run::ScheduledRunContext>,
}

pub(crate) struct AgentLaunchRequest {
    pub(crate) agent_id: String,
    pub(crate) task_registry: crate::tasks::TaskRegistry,
    pub(crate) description: String,
    pub(crate) prompt: String,
    pub(crate) model: Option<String>,
    pub(crate) subagent_type: SubagentType,
    pub(crate) mode: AgentRunMode,
    pub(crate) config: RunConfig,
    pub(crate) cancel: CancelToken,
    pub(crate) approval_handler:
        Option<Arc<dyn crate::lifecycle::RuntimeApprovalHandler + Send + Sync>>,
    pub(crate) permission_handler: Option<Arc<dyn RuntimePermissionRequestHandler + Send + Sync>>,
    pub(crate) surface_activity: Option<AgentSurfaceActivity>,
    pub(crate) scheduled_run: Option<ScheduledRunLaunch>,
    pub(crate) batch_id: String,
    pub(crate) batch_size: u32,
}

#[derive(Clone, Debug)]
pub(crate) struct AgentLaunchResult {
    pub(crate) thread_id: String,
    pub(crate) status: RunStatus,
    pub(crate) final_message: Option<String>,
    pub(crate) error: Option<String>,
    pub(crate) usage: orca_core::cost_types::UsageTotals,
    pub(crate) running: bool,
}

#[derive(Clone)]
pub(crate) struct AgentController {
    host: RuntimeHostHandle,
    registry: Arc<crate::agent_registry::AgentRegistry>,
    root_thread_id: String,
    parent_thread_id: String,
    depth: u32,
}

impl std::fmt::Debug for AgentController {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("AgentController")
            .field("root_thread_id", &self.root_thread_id)
            .field("parent_thread_id", &self.parent_thread_id)
            .field("depth", &self.depth)
            .finish_non_exhaustive()
    }
}

impl AgentController {
    #[cfg(test)]
    pub(crate) fn new(
        host: RuntimeHostHandle,
        root_thread_id: String,
        parent_thread_id: String,
        depth: u32,
    ) -> Self {
        let registry = crate::agent_registry::AgentRegistry::open_default()
            .unwrap_or_else(|_| Arc::new(crate::agent_registry::AgentRegistry::in_memory()));
        Self::new_with_registry(host, registry, root_thread_id, parent_thread_id, depth)
    }

    pub(crate) fn new_with_registry(
        host: RuntimeHostHandle,
        registry: Arc<crate::agent_registry::AgentRegistry>,
        root_thread_id: String,
        parent_thread_id: String,
        depth: u32,
    ) -> Self {
        Self {
            host,
            registry,
            root_thread_id,
            parent_thread_id,
            depth,
        }
    }

    pub(crate) fn keeps_subagents_in_process(&self) -> bool {
        self.registry.keeps_subagents_in_process()
    }

    pub(crate) fn resolve_live_thread_from_worker(
        &self,
        thread_id: String,
    ) -> Result<RuntimeThreadHandle, crate::runtime_host::RuntimeHostError> {
        self.host.resolve_live_thread_from_worker(thread_id)
    }

    pub(crate) fn launch(&self, request: AgentLaunchRequest) -> io::Result<AgentLaunchResult> {
        let surface_activity = request.surface_activity;
        let batch_id = surface_activity
            .as_ref()
            .map(|activity| activity.batch_id.clone())
            .unwrap_or_else(|| request.batch_id.clone());
        let batch_size = surface_activity
            .as_ref()
            .map(|activity| activity.batch_size)
            .unwrap_or(request.batch_size.max(1));
        if let Some(activity) = surface_activity.as_ref() {
            activity
                .emitter
                .publish_payload(SubagentActivityPayload::Started {
                    description: DisplayText::new(&activity.description),
                    batch_id: activity.batch_id.clone(),
                    batch_size: activity.batch_size,
                })?;
        }

        if self.depth >= request.config.subagents.max_depth {
            let message = format!(
                "agent max depth {} reached",
                request.config.subagents.max_depth
            );
            let message = failure_after_started_message(surface_activity.as_ref(), &message);
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, message));
        }

        let mut child_config = request.config;
        child_config.history_mode = HistoryMode::Record;
        child_config.prompt.clear();
        if request.model.is_some() {
            child_config.model = match child_config.model.with_value(request.model) {
                Ok(model) => model,
                Err(error) => {
                    let message = failure_after_started_message(
                        surface_activity.as_ref(),
                        &format!("invalid delegated child model: {error}"),
                    );
                    return Err(io::Error::other(message));
                }
            };
        }

        let child = match self.host.start_agent_thread(
            &self.parent_thread_id,
            &self.root_thread_id,
            self.depth.saturating_add(1),
            request.subagent_type.clone(),
            request.agent_id.clone(),
            request.task_registry.clone(),
            child_config.clone(),
            request.description.clone(),
            request
                .scheduled_run
                .as_ref()
                .map(|run| Arc::clone(&run.context)),
        ) {
            Ok(child) => child,
            Err(error) => {
                let message =
                    failure_after_started_message(surface_activity.as_ref(), &error.to_string());
                return Err(io::Error::other(message));
            }
        };
        if let Some(run) = &request.scheduled_run
            && let Err(error) = (|| {
                let session_id = child
                    .session_id()
                    .ok_or_else(|| io::Error::other("scheduled child has no recorded session"))?;
                let path = crate::thread_store::find_session_path(session_id, false)?
                    .ok_or_else(|| io::Error::other("scheduled child transcript was not found"))?;
                crate::thread_store::write_durable_record(&path, &run.marker)
            })()
        {
            let _ = child.shutdown();
            return Err(error);
        }
        let thread_id = child.thread_id().to_string();
        let kept_in_process = self.keeps_subagents_in_process();
        if (kept_in_process || crate::tasks::TaskRecord::is_scheduled_run_id(&request.agent_id))
            && let Err(error) = request
                .task_registry
                .bind_subagent_thread(&request.agent_id, &thread_id)
        {
            tracing::warn!(task_id = %request.agent_id, %thread_id, %error, "could not bind the running subagent's thread");
        }
        // A child the host keeps is told that it asks nobody.
        let unattended = if request.scheduled_run.is_some() {
            crate::schedules::run::PINNED_CONTEXT
        } else if kept_in_process {
            crate::child_refusal::UNATTENDED_CHILD_CONTEXT
        } else {
            ""
        };
        if let Err(error) = child.mutate(
            crate::runtime_host::RuntimeThreadMutation::AddPinnedContext(format!(
                "{DELEGATED_CHILD_CONTEXT}{}{unattended}",
                request.subagent_type.system_prompt_suffix()
            )),
        ) {
            let _ = child.shutdown();
            let message =
                failure_after_started_message(surface_activity.as_ref(), &error.to_string());
            return Err(io::Error::other(message));
        }
        let publisher = Arc::new(AgentEventPublisher::new(
            surface_activity,
            Arc::clone(&self.registry),
            self.root_thread_id.clone(),
            self.parent_thread_id.clone(),
            request.agent_id.clone(),
            request.description.clone(),
            thread_id.clone(),
            batch_id,
            batch_size,
        ));
        if let Err(error) = publisher.publish_spawned(&thread_id) {
            let _ = child.shutdown();
            return Err(io::Error::other(format!(
                "failed to record delegated child spawn: {error}"
            )));
        }
        if let Err(error) = publisher.publish_surface_bound(&thread_id) {
            let terminal_error = publisher.publish_surface_terminal(
                RunStatus::Failed,
                None,
                Some(error.to_string()),
                Default::default(),
            );
            let _ = child.shutdown();
            return Err(match terminal_error {
                Ok(()) => error,
                Err(terminal_error) => io::Error::other(format!(
                    "{error}; surface terminal commit failed: {terminal_error}; Inspect external state before retrying"
                )),
            });
        }
        // A kept child's handler refuses at once; its row must not show it
        // waiting for a permission nobody is asked for.
        let permission_handler = if kept_in_process {
            request.permission_handler
        } else {
            request.permission_handler.map(|handler| {
                Arc::new(AgentPermissionHandler {
                    inner: handler,
                    publisher: publisher.clone(),
                }) as Arc<dyn RuntimePermissionRequestHandler + Send + Sync>
            })
        };
        let queue_close = if kept_in_process {
            let (close, receipt) = mpsc::sync_channel(1);
            if let Err(error) = child.register_task_prompt_queue(
                close,
                request.cancel.clone(),
                crate::runtime_host::DelegatedTurnStart {
                    prompt: String::new(),
                    headless_root: child_config.tools.headless_exec,
                    observer: publisher.clone(),
                    approval: request.approval_handler.clone(),
                    permission: permission_handler.clone(),
                },
            ) {
                let terminal = publisher.publish_surface_terminal(
                    RunStatus::Failed,
                    None,
                    Some(error.to_string()),
                    Default::default(),
                );
                let _ = child.shutdown();
                return Err(match terminal {
                    Ok(()) => io::Error::other(error.to_string()),
                    Err(terminal_error) => io::Error::other(format!(
                        "{error}; surface terminal commit failed: {terminal_error}; Inspect external state before retrying"
                    )),
                });
            }
            Some(receipt)
        } else {
            None
        };
        // Only a host that keeps its children starts their turns on their
        // surfaces, where a view can follow them. Another host starts them
        // raw, as it did before: a turn on the surface has an activity
        // ingress and a parent fence, which decide where the child's own
        // subagents run.
        let output_writer =
            || AgentOutputWriter::new(publisher.clone(), request.scheduled_run.is_some());
        let on_surface = if kept_in_process {
            child
                .start_delegated_turn_on_surface(
                    crate::runtime_host::DelegatedTurnStart {
                        prompt: request.prompt.clone(),
                        headless_root: child_config.tools.headless_exec,
                        observer: publisher.clone(),
                        approval: request.approval_handler.clone(),
                        permission: permission_handler.clone(),
                    },
                    output_writer(),
                )
                .ok()
        } else {
            None
        };
        let started = match on_surface {
            Some(operation) => Ok(operation),
            // The child still does its work; it only has no conversation a
            // view can follow.
            None => {
                let mut turn = HostedTurnRequest::new(request.prompt)
                    .with_headless_root(child_config.tools.headless_exec)
                    .with_event_observer(publisher.clone());
                if let Some(handler) = request.approval_handler {
                    turn = turn.with_approval_handler(handler);
                }
                if let Some(handler) = permission_handler {
                    turn = turn.with_permission_handler(handler);
                }
                child.start_turn_with_output(turn, output_writer())
            }
        };
        let operation = match started {
            Ok(operation) => operation,
            Err(error) => {
                let terminal_error = publisher.publish_surface_terminal(
                    RunStatus::Failed,
                    None,
                    Some(error.to_string()),
                    Default::default(),
                );
                let _ = child.shutdown();
                return Err(match terminal_error {
                    Ok(()) => io::Error::other(error.to_string()),
                    Err(terminal_error) => io::Error::other(format!(
                        "{error}; surface terminal commit failed: {terminal_error}; Inspect external state before retrying"
                    )),
                });
            }
        };

        if request.mode == AgentRunMode::Async {
            let completion_child = child.clone();
            let watcher_publisher = publisher.clone();
            if let Err(error) = std::thread::Builder::new()
                .name(format!("orca-agent-wait-{}", request.agent_id))
                .spawn(move || {
                    let result = if let Some(receipt) = queue_close {
                        settle_task_queue(&completion_child, receipt)
                    } else {
                        settle_operation(&completion_child, operation, None)
                    };
                    if kept_in_process {
                        close_settled_childs_mcp_servers(&completion_child);
                    }
                    let _ = watcher_publisher.publish_surface_terminal(
                        result.status,
                        result.final_message.clone(),
                        result.error.clone(),
                        result.usage,
                    );
                })
            {
                let reason = format!("failed to watch agent: {error}");
                let _ = child.interrupt_active();
                let terminal_error = publisher.publish_surface_terminal(
                    RunStatus::Failed,
                    None,
                    Some(reason.clone()),
                    Default::default(),
                );
                let _ = child.shutdown();
                return Err(match terminal_error {
                    Ok(()) => io::Error::other(reason),
                    Err(terminal_error) => io::Error::other(format!(
                        "{reason}; surface terminal commit failed: {terminal_error}; Inspect external state before retrying"
                    )),
                });
            }
            return Ok(AgentLaunchResult {
                thread_id,
                status: RunStatus::Success,
                final_message: None,
                error: None,
                usage: Default::default(),
                running: true,
            });
        }

        let result = if let Some(receipt) = queue_close {
            settle_task_queue(&child, receipt)
        } else {
            settle_operation(&child, operation, Some(&request.cancel))
        };
        if kept_in_process {
            close_settled_childs_mcp_servers(&child);
        }
        Ok(result)
    }
}

/// A kept child's thread remains available to read after its task closes.
fn close_settled_childs_mcp_servers(child: &RuntimeThreadHandle) {
    child.mcp_registry().close();
}

/// The error a child's own end reports when its turn was cancelled.
pub(crate) const AGENT_CANCELLED: &str = "agent cancelled";

fn failure_after_started_message(
    surface_activity: Option<&AgentSurfaceActivity>,
    message: &str,
) -> String {
    let mut message = message.to_string();
    if let Some(activity) = surface_activity
        && let Err(error) = publish_surface_terminal(
            activity,
            RunStatus::Failed,
            None,
            Some(&message),
            Default::default(),
        )
    {
        message.push_str(&format!(
            "; surface terminal commit failed: {error}; Inspect external state before retrying"
        ));
    }
    message
}

struct AgentEventPublisher {
    delivery: AgentActivityDelivery,
    root_thread_id: String,
    parent_thread_id: String,
    agent_id: String,
    description: String,
    batch_id: String,
    batch_size: u32,
    thread_id: String,
    attempt_id: String,
    next_sequence: Mutex<u64>,
}

enum AgentActivityDelivery {
    Surface(AgentSurfacePublisher),
    Registry(Arc<crate::agent_registry::AgentRegistry>),
}

impl AgentEventPublisher {
    fn new(
        surface_activity: Option<AgentSurfaceActivity>,
        registry: Arc<crate::agent_registry::AgentRegistry>,
        root_thread_id: String,
        parent_thread_id: String,
        agent_id: String,
        description: String,
        thread_id: String,
        batch_id: String,
        batch_size: u32,
    ) -> Self {
        let delivery = match surface_activity {
            Some(surface_activity) => {
                AgentActivityDelivery::Surface(AgentSurfacePublisher::new(surface_activity))
            }
            None => AgentActivityDelivery::Registry(registry),
        };
        Self {
            delivery,
            root_thread_id,
            parent_thread_id,
            attempt_id: format!("attempt-{}", uuid::Uuid::now_v7()),
            agent_id,
            description,
            batch_id,
            batch_size,
            thread_id,
            next_sequence: Mutex::new(1),
        }
    }

    fn publish_spawned(&self, thread_id: &str) -> io::Result<()> {
        if matches!(&self.delivery, AgentActivityDelivery::Surface(_)) {
            return Ok(());
        }
        self.append_registry_event(
            thread_id,
            orca_core::agent_event::AgentEvent::Spawned {
                batch_id: self.batch_id.clone(),
                batch_size: self.batch_size,
                parent_thread_id: self.parent_thread_id.clone(),
                description: self.description.clone(),
            },
        )
    }

    fn append_registry_event(
        &self,
        thread_id: &str,
        event: orca_core::agent_event::AgentEvent,
    ) -> io::Result<()> {
        let AgentActivityDelivery::Registry(registry) = &self.delivery else {
            return Ok(());
        };
        let mut sequence = self
            .next_sequence
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let source_sequence = *sequence;
        let envelope = orca_core::agent_event::AgentEventEnvelope::new(
            uuid::Uuid::now_v7().to_string(),
            self.root_thread_id.clone(),
            self.agent_id.clone(),
            thread_id.to_string(),
            self.attempt_id.clone(),
            source_sequence,
            chrono::Utc::now().timestamp_millis(),
            event,
        );
        let result = registry.append(envelope);
        if result.is_ok() {
            *sequence = sequence.saturating_add(1);
        }
        result
    }

    fn publish_surface_terminal(
        &self,
        status: RunStatus,
        output: Option<String>,
        error: Option<String>,
        usage: orca_core::cost_types::UsageTotals,
    ) -> io::Result<()> {
        if let AgentActivityDelivery::Surface(publisher) = &self.delivery {
            return publisher.completed(status, output.as_deref(), error.as_deref(), usage);
        }
        let registry_usage = orca_core::agent_event::AgentUsage {
            input_tokens: usage.input_tokens,
            output_tokens: usage.output_tokens,
            cache_tokens: usage.cache_tokens,
            cost_micro_usd: (usage.estimated_cost_usd.max(0.0) * 1_000_000.0).round() as u64,
        };
        let event = match status {
            RunStatus::Success => orca_core::agent_event::AgentEvent::Completed {
                result: output,
                usage: registry_usage,
            },
            RunStatus::Cancelled => orca_core::agent_event::AgentEvent::Cancelled {
                reason: error.unwrap_or_else(|| "cancelled".to_string()),
                usage: registry_usage,
            },
            _ => orca_core::agent_event::AgentEvent::Failed {
                reason: error.unwrap_or_else(|| "agent failed".to_string()),
                usage: registry_usage,
            },
        };
        self.append_registry_event(&self.thread_id, event)
    }

    fn publish_surface_bound(&self, thread_id: &str) -> io::Result<()> {
        match &self.delivery {
            AgentActivityDelivery::Surface(publisher) => publisher.child_thread_bound(thread_id),
            AgentActivityDelivery::Registry(_) => Ok(()),
        }
    }
}

impl EventObserver for AgentEventPublisher {
    fn observe(&self, event: &EventEnvelope) -> io::Result<()> {
        if let AgentActivityDelivery::Surface(surface_activity) = &self.delivery {
            return surface_activity.observe(event);
        }
        let activity = match event.event_type {
            EventType::TurnStarted => Some(orca_core::agent_event::AgentActivity::Thinking),
            EventType::ToolCallRequested => Some(orca_core::agent_event::AgentActivity::Tool {
                name: event.payload["name"].as_str().unwrap_or("tool").to_string(),
                target: event.payload["target"].as_str().map(str::to_string),
            }),
            EventType::AssistantReasoningDelta | EventType::AssistantMessageDelta => {
                Some(orca_core::agent_event::AgentActivity::Thinking)
            }
            _ => None,
        };
        if let Some(activity) = activity {
            self.append_registry_event(
                &self.thread_id,
                orca_core::agent_event::AgentEvent::Activity {
                    activity,
                    turn: event.payload["turn"].as_u64().map(|value| value as u32),
                    usage: None,
                },
            )?;
        }
        Ok(())
    }
}

/// Preserve standalone child output as a canonical registry delta. A
/// surface-backed publisher ignores these bytes because structured surface
/// events and the terminal payload are its sole presentation path.
struct AgentOutputWriter {
    publisher: Arc<AgentEventPublisher>,
    pending_output: Option<Vec<u8>>,
}

struct AgentPermissionHandler {
    inner: Arc<dyn RuntimePermissionRequestHandler + Send + Sync>,
    publisher: Arc<AgentEventPublisher>,
}

impl RuntimePermissionRequestHandler for AgentPermissionHandler {
    fn request_permissions(
        &self,
        request: &crate::runtime_permission::RuntimePermissionRequest,
    ) -> io::Result<crate::runtime_permission::RuntimePermissionResponse> {
        self.publisher.append_registry_event(
            &self.publisher.thread_id,
            orca_core::agent_event::AgentEvent::PermissionRequested {
                description: request
                    .reason
                    .clone()
                    .unwrap_or_else(|| "permission requested".to_string()),
            },
        )?;
        self.inner.request_permissions(request)
    }

    fn request_permissions_pre_side_effect(
        &self,
        request: &crate::runtime_permission::RuntimePermissionRequest,
        overlay: &crate::runtime_permission::TurnPermissionOverlay,
    ) -> io::Result<crate::runtime_permission::RuntimePermissionResponse> {
        self.publisher.append_registry_event(
            &self.publisher.thread_id,
            orca_core::agent_event::AgentEvent::PermissionRequested {
                description: request
                    .reason
                    .clone()
                    .unwrap_or_else(|| "permission requested".to_string()),
            },
        )?;
        self.inner
            .request_permissions_pre_side_effect(request, overlay)
    }
}

impl AgentOutputWriter {
    fn new(publisher: Arc<AgentEventPublisher>, scheduled_run: bool) -> Self {
        Self {
            publisher,
            pending_output: scheduled_run.then(Vec::new),
        }
    }

    fn publish_delta(&self, text: String) -> io::Result<()> {
        self.publisher.append_registry_event(
            &self.publisher.thread_id,
            orca_core::agent_event::AgentEvent::OutputDelta { text },
        )
    }
}

impl Write for AgentOutputWriter {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        if let Some(pending) = &mut self.pending_output {
            pending.extend_from_slice(buffer);
        } else if !buffer.is_empty() {
            self.publish_delta(String::from_utf8_lossy(buffer).into_owned())?;
        }
        Ok(buffer.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        // EventSink flushes each completed event. A scheduled run needs one
        // durable append here for the entire event, including its newline.
        if let Some(pending) = &mut self.pending_output
            && !pending.is_empty()
        {
            let text = String::from_utf8_lossy(pending).into_owned();
            pending.clear();
            self.publish_delta(text)?;
        }
        Ok(())
    }
}

impl crate::runtime_host::HostedOperationWriter for AgentOutputWriter {
    fn finish_generation(&mut self, _commit_terminal: bool) -> io::Result<()> {
        self.flush()
    }
}

struct AgentSurfacePublisher {
    emitter: Arc<ChildAgentActivityEmitter>,
}

impl AgentSurfacePublisher {
    fn new(activity: AgentSurfaceActivity) -> Self {
        Self {
            emitter: activity.emitter,
        }
    }

    fn child_thread_bound(&self, thread_id: &str) -> io::Result<()> {
        let uuid = uuid::Uuid::parse_str(thread_id).map_err(|error| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("child runtime returned invalid thread id: {error}"),
            )
        })?;
        let thread_id =
            crate::runtime_surface::SurfaceThreadId::try_from_bytes(*uuid.as_bytes())
                .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error.to_string()))?;
        self.emitter
            .publish_payload(SubagentActivityPayload::ChildThreadBound { thread_id })
    }

    fn observe(&self, event: &EventEnvelope) -> io::Result<()> {
        let required_text = |field: &str| {
            event.payload[field]
                .as_str()
                .map(str::to_string)
                .ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!(
                            "threaded child event {:?} is missing string field '{field}'",
                            event.event_type
                        ),
                    )
                })
        };
        let activity = match event.event_type {
            EventType::TurnStarted => Some(ChildAgentActivity::TurnStarted {
                turn: event.payload["turn"].as_u64().unwrap_or_default() as u32,
            }),
            EventType::AssistantReasoningDelta | EventType::AssistantMessageDelta => {
                Some(ChildAgentActivity::Streaming)
            }
            EventType::ToolCallRequested => Some(ChildAgentActivity::ToolStarted {
                call_id: required_text("id")?,
                name: required_text("name")?,
                target: event.payload["target"].as_str().map(str::to_string),
            }),
            EventType::ToolCallCompleted => Some(ChildAgentActivity::ToolCompleted {
                call_id: required_text("id")?,
                name: required_text("name")?,
                status: match event.payload["status"].as_str() {
                    Some("completed") => RunStatus::Success,
                    Some("cancelled") => RunStatus::Cancelled,
                    _ => RunStatus::Failed,
                },
            }),
            EventType::UsageUpdated => Some(ChildAgentActivity::Usage(
                orca_core::cost_types::UsageTotals::from_event_payload(&event.payload),
            )),
            _ => None,
        };
        if let Some(activity) = activity {
            self.emitter.publish_activity(activity)?;
        }
        Ok(())
    }

    fn completed(
        &self,
        status: RunStatus,
        output: Option<&str>,
        error: Option<&str>,
        usage: orca_core::cost_types::UsageTotals,
    ) -> io::Result<()> {
        self.emitter
            .publish_payload(SubagentActivityPayload::Completed {
                status: match status {
                    RunStatus::Success => {
                        crate::runtime_surface::SurfaceSubagentTerminalStatus::Completed
                    }
                    RunStatus::Cancelled => {
                        crate::runtime_surface::SurfaceSubagentTerminalStatus::Cancelled
                    }
                    RunStatus::Failed
                    | RunStatus::ApprovalRequired
                    | RunStatus::VerificationFailed => {
                        crate::runtime_surface::SurfaceSubagentTerminalStatus::Failed
                    }
                    RunStatus::Blocked { .. } => {
                        crate::runtime_surface::SurfaceSubagentTerminalStatus::Blocked
                    }
                },
                output: output.map(DisplayText::new),
                error: error.map(DisplayText::new),
                usage: Some(usage),
            })
    }
}

fn publish_surface_terminal(
    activity: &AgentSurfaceActivity,
    status: RunStatus,
    output: Option<&str>,
    error: Option<&str>,
    usage: orca_core::cost_types::UsageTotals,
) -> io::Result<()> {
    let terminal_status = match status {
        RunStatus::Success => crate::runtime_surface::SurfaceSubagentTerminalStatus::Completed,
        RunStatus::Cancelled => crate::runtime_surface::SurfaceSubagentTerminalStatus::Cancelled,
        RunStatus::Failed | RunStatus::ApprovalRequired | RunStatus::VerificationFailed => {
            crate::runtime_surface::SurfaceSubagentTerminalStatus::Failed
        }
        RunStatus::Blocked { .. } => crate::runtime_surface::SurfaceSubagentTerminalStatus::Blocked,
    };
    activity
        .emitter
        .publish_payload(SubagentActivityPayload::Completed {
            status: terminal_status,
            output: output.map(DisplayText::new),
            error: error.map(DisplayText::new),
            usage: Some(usage),
        })
}

fn settle_operation(
    child: &RuntimeThreadHandle,
    operation: OperationHandle,
    cancel: Option<&CancelToken>,
) -> AgentLaunchResult {
    let terminal = loop {
        if cancel.is_some_and(CancelToken::is_cancelled) {
            let _ = operation.interrupt();
        }
        if let Some(terminal) = operation.wait_timeout(Duration::from_millis(50)) {
            break terminal;
        }
    };
    let snapshot = child.snapshot().ok();
    let usage = snapshot
        .as_ref()
        .map(|snapshot| snapshot.usage_totals())
        .unwrap_or_default();
    let final_message = snapshot.as_ref().and_then(|snapshot| {
        snapshot.messages().iter().rev().find_map(|message| {
            let Message::Assistant { content, .. } = message else {
                return None;
            };
            content.clone()
        })
    });

    let cancellation_requested = cancel.is_some_and(CancelToken::is_cancelled);
    let (status, error) = agent_operation_result(
        terminal.outcome(),
        cancellation_requested,
        snapshot
            .as_ref()
            .and_then(|snapshot| snapshot.completion_error()),
    );
    AgentLaunchResult {
        thread_id: child.thread_id().to_string(),
        status,
        final_message,
        error,
        usage,
        running: false,
    }
}

pub(crate) fn agent_operation_result(
    outcome: &OperationOutcome,
    cancellation_requested: bool,
    completion_error: Option<&str>,
) -> (RunStatus, Option<String>) {
    if cancellation_requested {
        return (RunStatus::Cancelled, Some(AGENT_CANCELLED.to_string()));
    }
    match outcome {
        OperationOutcome::Completed(RunStatus::Success) | OperationOutcome::Backgrounded { .. } => {
            (RunStatus::Success, None)
        }
        OperationOutcome::Completed(RunStatus::Cancelled) | OperationOutcome::Stopped(_) => {
            (RunStatus::Cancelled, Some(AGENT_CANCELLED.to_string()))
        }
        OperationOutcome::Completed(RunStatus::ApprovalRequired) => (
            RunStatus::ApprovalRequired,
            Some("agent requires permission".to_string()),
        ),
        OperationOutcome::Completed(status) => (
            status.clone(),
            Some(
                completion_error
                    .unwrap_or_else(|| status.as_str())
                    .to_string(),
            ),
        ),
        OperationOutcome::ExecutionFailed { message, .. }
        | OperationOutcome::Panicked { message } => (RunStatus::Failed, Some(message.clone())),
    }
}

fn settle_task_queue(
    child: &RuntimeThreadHandle,
    receipt: mpsc::Receiver<TaskQueueClosed>,
) -> AgentLaunchResult {
    let Ok(closed) = receipt.recv() else {
        return AgentLaunchResult {
            thread_id: child.thread_id().to_string(),
            status: RunStatus::Failed,
            final_message: None,
            error: Some("the agent's prompt queue did not close".into()),
            usage: Default::default(),
            running: false,
        };
    };
    debug_assert!(closed.reason != QueueCloseReason::Finished || closed.last_operation.is_some());
    let (status, error) = match closed.reason {
        QueueCloseReason::Finished => (RunStatus::Success, None),
        QueueCloseReason::Stopped => (RunStatus::Cancelled, Some(AGENT_CANCELLED.into())),
        QueueCloseReason::Failed => closed.failure.unwrap_or((RunStatus::Failed, None)),
    };
    AgentLaunchResult {
        thread_id: child.thread_id().to_string(),
        status,
        final_message: closed.reply,
        error,
        usage: closed.usage,
        running: false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ui_continuation_rejects_a_still_active_task_with_a_stop_requested() {
        let registry = crate::tasks::TaskRegistry::new("ui-stopped-attempt".into());
        let limits = orca_core::subagent_config::SubagentLimits::default();
        let scope = registry.execution_scope(&limits);
        let original = scope
            .submit_subagent("first".into(), None, None, 1)
            .unwrap();
        let task_id = original.task_id;
        assert_eq!(
            registry.get(&task_id).unwrap().status,
            orca_core::task_types::TaskStatus::Running
        );
        registry.request_stop(&task_id).unwrap();
        let stopped = registry.get(&task_id).unwrap();
        assert!(stopped.status.is_active());
        assert!(stopped.stop_requested);

        let policy = AgentThreadPolicy {
            subagent_type: SubagentType::General,
            depth: 1,
            task_id: Some(task_id),
            continued_task: Default::default(),
            task_gated: false,
        };
        let error = AgentTurnAdmission::acquire(
            &policy,
            &registry,
            limits,
            "continue",
            None,
            &CancelToken::new(),
        )
        .err()
        .expect("an unsettled task with a stop requested must not continue");
        assert_eq!(
            error.to_string(),
            "agent continuation stopped before execution"
        );
        assert!(policy.continued_task.lock().unwrap().is_none());
    }

    #[test]
    fn ui_continuation_queues_in_shared_scope_and_creates_a_new_attempt() {
        let registry = crate::tasks::TaskRegistry::new("ui-shared-scope".into());
        let limits = orca_core::subagent_config::SubagentLimits {
            max_running: 1,
            ..Default::default()
        };
        let scope = registry.execution_scope(&limits);
        let first = scope
            .submit_subagent("first".into(), None, None, 1)
            .unwrap();
        registry
            .bind_subagent_thread(&first.task_id, "ui-child-thread")
            .unwrap();
        registry
            .complete_with_usage(&first.task_id, "done".into(), None)
            .unwrap();
        let busy = scope.submit_subagent("busy".into(), None, None, 2).unwrap();
        let policy = AgentThreadPolicy {
            subagent_type: SubagentType::General,
            depth: 1,
            task_id: Some(first.task_id.clone()),
            continued_task: Default::default(),
            task_gated: false,
        };
        let worker_registry = registry.clone();
        let worker_policy = policy.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            tx.send(AgentTurnAdmission::acquire(
                &worker_policy,
                &worker_registry,
                limits,
                "continue",
                None,
                &CancelToken::new(),
            ))
            .unwrap();
        });
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        while scope.queued().is_empty() {
            assert!(
                std::time::Instant::now() < deadline,
                "UI continuation did not enter queue"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(rx.try_recv().is_err());
        assert_eq!(scope.running(), 1);
        registry
            .complete_with_usage(&busy.task_id, "done".into(), None)
            .unwrap();
        let mut admitted = rx.recv_timeout(Duration::from_secs(3)).unwrap().unwrap();
        worker.join().unwrap();
        assert_ne!(admitted.task_id, first.task_id);
        assert_eq!(
            registry
                .get(&admitted.task_id)
                .unwrap()
                .subagent_child_thread_id
                .as_deref(),
            Some("ui-child-thread")
        );
        assert_eq!(scope.running(), 1);
        admitted
            .finish(
                &crate::lifecycle::AgentLoopResult::success(Some("continued".into())),
                Default::default(),
            )
            .unwrap();
        assert_eq!(scope.running(), 0);
        let next = AgentTurnAdmission::acquire(
            &policy,
            &registry,
            limits,
            "again",
            None,
            &CancelToken::new(),
        )
        .unwrap();
        assert_ne!(next.task_id, admitted.task_id);
        drop(next);
        assert_eq!(scope.running(), 0);
    }
    use crate::agent_continuation::AgentAttemptId;
    use crate::child_agent_types::{SubagentActivityIdentity, SubagentActivityReceipt};
    use crate::runtime_subagent_call::RuntimeSubagentActivitySink;
    use crate::runtime_surface::{
        RuntimeSubagentActivityIngress, Sha256Digest, SurfaceSubagentId, SurfaceTaskId,
        TaskRevision,
    };
    use std::sync::Mutex;

    #[derive(Debug, Default)]
    struct RecordingActivityIngress {
        events: Mutex<Vec<crate::child_agent_types::SubagentActivityEvent>>,
    }

    impl RuntimeSubagentActivityIngress for RecordingActivityIngress {
        fn owner(&self) -> crate::child_agent_types::SubagentActivityOwner {
            crate::child_agent_types::SubagentActivityOwner::DetachedTask {
                task_id: SurfaceTaskId::try_new("threaded-sync-task").expect("task id"),
                task_revision: TaskRevision::try_new(1).expect("task revision"),
                authority_digest: Sha256Digest::new([3; 32]),
            }
        }

        fn commit_activity(
            &self,
            event: crate::child_agent_types::SubagentActivityEvent,
        ) -> io::Result<SubagentActivityReceipt> {
            self.events
                .lock()
                .expect("recording ingress lock")
                .push(event);
            Ok(SubagentActivityReceipt::Committed)
        }
    }

    fn event(event_type: EventType, payload: serde_json::Value) -> EventEnvelope {
        EventEnvelope {
            version: orca_core::event_schema::EVENT_SCHEMA_VERSION.to_string(),
            run_id: "threaded-sync-child".to_string(),
            seq: 1,
            timestamp_ms: 1,
            event_type,
            payload,
        }
    }

    fn surface_activity(ingress: Arc<RecordingActivityIngress>) -> AgentSurfaceActivity {
        AgentSurfaceActivity {
            emitter: Arc::new(ChildAgentActivityEmitter::new(
                SubagentActivityIdentity {
                    task_id: SurfaceTaskId::try_new("threaded-sync-task").expect("task id"),
                    subagent_id: SurfaceSubagentId::try_new("threaded-sync-child")
                        .expect("subagent id"),
                    attempt_id: AgentAttemptId::new(),
                    turn_id: orca_core::thread_identity::TurnId::new(),
                    owner: ingress.owner(),
                },
                Arc::new(RuntimeSubagentActivitySink { ingress }),
            )),
            description: "inspect the threaded child".to_string(),
            batch_id: "batch-threaded".to_string(),
            batch_size: 1,
        }
    }

    #[test]
    fn threaded_sync_surface_publisher_emits_ordered_child_facts_through_parent_ingress() {
        let ingress = Arc::new(RecordingActivityIngress::default());
        let activity = surface_activity(ingress.clone());
        let publisher = AgentSurfacePublisher::new(activity);

        publisher
            .emitter
            .publish_payload(SubagentActivityPayload::Started {
                description: DisplayText::new("inspect the threaded child"),
                batch_id: "batch-threaded".to_string(),
                batch_size: 1,
            })
            .expect("publish child start");
        publisher
            .observe(&event(
                EventType::TurnStarted,
                serde_json::json!({ "turn": 2 }),
            ))
            .expect("publish child phase");
        publisher
            .observe(&event(
                EventType::ToolCallRequested,
                serde_json::json!({ "id": "child-tool-1", "name": "shell", "target": "pwd" }),
            ))
            .expect("publish child tool");
        publisher
            .observe(&event(
                EventType::UsageUpdated,
                serde_json::json!({
                    "input_tokens": 11,
                    "output_tokens": 13,
                    "cache_tokens": 17,
                    "estimated_cost_usd": 0.000021,
                }),
            ))
            .expect("publish child usage");
        publisher
            .completed(
                RunStatus::Success,
                Some("child completed"),
                None,
                orca_core::cost_types::UsageTotals {
                    input_tokens: 11,
                    output_tokens: 13,
                    cache_tokens: 17,
                    estimated_cost_usd: 0.000021,
                    service: Default::default(),
                },
            )
            .expect("publish child terminal");

        let events = ingress.events.lock().expect("recorded events");
        assert_eq!(events.len(), 5);
        assert!(matches!(
            events[0].payload,
            SubagentActivityPayload::Started { .. }
        ));
        assert!(matches!(
            events[1].payload,
            SubagentActivityPayload::PhaseChanged { turn: Some(2), .. }
        ));
        assert!(matches!(
            events[2].payload,
            SubagentActivityPayload::ToolStarted { ref name, .. } if name == "shell"
        ));
        assert!(matches!(
            events[3].payload,
            SubagentActivityPayload::Usage { ref totals } if totals.input_tokens == 11
        ));
        assert!(matches!(
            events[4].payload,
            SubagentActivityPayload::Completed {
                status: crate::runtime_surface::SurfaceSubagentTerminalStatus::Completed,
                ..
            }
        ));
        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(event.payload, SubagentActivityPayload::Completed { .. }))
                .count(),
            1
        );
        assert_eq!(
            events
                .iter()
                .map(|event| event.source_sequence)
                .collect::<Vec<_>>(),
            vec![1, 2, 3, 4, 5]
        );
    }

    #[test]
    fn surface_backed_publisher_does_not_write_the_agent_registry() {
        let ingress = Arc::new(RecordingActivityIngress::default());
        let registry = Arc::new(crate::agent_registry::AgentRegistry::in_memory());
        let publisher = AgentEventPublisher::new(
            Some(surface_activity(ingress.clone())),
            registry.clone(),
            "root-thread".to_string(),
            "parent-thread".to_string(),
            "task-child".to_string(),
            "inspect".to_string(),
            "child-thread".to_string(),
            "batch".to_string(),
            1,
        );

        publisher
            .publish_spawned("child-thread")
            .expect("surface delivery should accept spawn");
        publisher
            .observe(&event(
                EventType::TurnStarted,
                serde_json::json!({ "turn": 1 }),
            ))
            .expect("surface delivery should publish activity");
        publisher
            .publish_surface_terminal(
                RunStatus::Success,
                Some("done".to_string()),
                None,
                Default::default(),
            )
            .expect("surface delivery should publish terminal");

        assert!(registry.snapshot("root-thread").agents.is_empty());
        let events = ingress.events.lock().expect("recorded events");
        assert_eq!(events.len(), 2);
        assert!(matches!(
            events[0].payload,
            SubagentActivityPayload::PhaseChanged { turn: Some(1), .. }
        ));
        assert!(matches!(
            events[1].payload,
            SubagentActivityPayload::Completed { .. }
        ));
    }

    #[test]
    fn standalone_publisher_uses_the_agent_registry() {
        let registry = Arc::new(crate::agent_registry::AgentRegistry::in_memory());
        let publisher = AgentEventPublisher::new(
            None,
            registry.clone(),
            "root-thread".to_string(),
            "parent-thread".to_string(),
            "task-child".to_string(),
            "inspect".to_string(),
            "child-thread".to_string(),
            "batch".to_string(),
            1,
        );

        publisher
            .publish_spawned("child-thread")
            .expect("publish registry spawn");

        let snapshot = registry.snapshot("root-thread");
        assert_eq!(snapshot.agents.len(), 1);
        assert_eq!(snapshot.agents[0].agent_id, "task-child");
        assert_eq!(snapshot.agents[0].thread_id, "child-thread");
    }
}
