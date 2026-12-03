use std::io::{self, Write};
use std::panic::{self, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::process::{Child, Command as ProcessCommand, Stdio};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use base64::Engine;

#[cfg(windows)]
use serde::Serialize;
#[cfg(windows)]
use std::collections::BTreeMap;

use orca_platform::process::ProcessJob;
#[cfg(unix)]
use std::os::unix::process::CommandExt;

use orca_core::cancel::CancelToken;
use orca_core::capability::CapabilitySet;
use orca_core::config::RunConfig;
use orca_core::cost_types::UsageTotals;
use orca_core::event_schema::{EventFactory, RunStatus};
use orca_core::event_sink::EventSink;
use orca_core::execution_broker::{ExecutionBroker, LaunchError};
use orca_core::subagent_types::SubagentType;
use orca_core::task_types::BackgroundTaskSummary;
use orca_core::thread_identity::TurnId;
use orca_core::tool_types;

use crate::agent_child::{
    ChildAgentExecutor, ChildAgentRequest, ChildAgentRuntime, ChildAgentRuntimeContext,
};
#[cfg(test)]
use crate::agent_continuation::compute_continuation_compatibility_hash;
use crate::agent_continuation::{
    AgentContinuationId, AgentPromptId, AgentTerminal, ChildAgentCoordinator,
    ContinuationCompatibility, ContinuationLease, ContinuationProjection, ContinuationRevision,
    CreateContinuationInput, PreparedContinuation, ResumeContinuationInput, WorktreeBinding,
    compute_resumable_model_compatibility,
};
use crate::agent_loop::execute_child_agent_loop;
use crate::child_agent_types::{
    ChildAgentActivityEmitter, ChildAgentActivitySink, SubagentActivityEvent,
    SubagentActivityIdentity, SubagentActivityOwner, SubagentActivityPayload,
    SubagentActivityReceipt, child_event_output,
};
use crate::child_agent_types::{ChildAgentCompatibilityIdentity, ChildAgentContinuationStart};
use crate::child_permission::{ChildPermissionIdentity, DetachedPermissionHandler};
use crate::hooks::HookRunner;
use crate::instructions;
use crate::lifecycle::{RuntimeSessionLifecycle, RuntimeTaskKind, RuntimeTaskStatus};
use crate::memory;
use crate::runtime_subagent_call::{
    ChildEventActivityObserver, append_worktree_outcome, build_checkpoint_observer,
    commit_continuation_write_with_retry, continuation_error, continuation_footer,
    serialized_subagent_type, validate_resume_overrides, validate_subagent_output_schema,
};
use crate::runtime_surface::{
    DisplayText, SurfaceOperationFence, SurfaceSubagentId, SurfaceSubagentTerminalStatus,
    SurfaceTaskId, TaskRevision,
};
use crate::subagent::{self, SubagentIsolation};
use crate::subagent_event_relay::{RelayError, RelayRecord};
use crate::tasks::{TaskLeaseError, TaskRegistry};
use crate::worktree::WorktreeGuard;

#[cfg(windows)]
const WINDOWS_RUNNER_PROTOCOL_VERSION: u32 = 1;

#[cfg(windows)]
#[derive(Debug, Serialize)]
struct WindowsRunnerLaunchRequest {
    version: u32,
    program: String,
    args: Vec<String>,
    cwd: String,
    env: BTreeMap<String, Option<String>>,
    job_name: Option<String>,
    forward_stdin: bool,
}

#[derive(Clone, Debug)]
pub struct AsyncSubagentWorktree {
    pub repo_root: PathBuf,
    pub path: PathBuf,
}

pub struct AsyncSubagentWorkerInput {
    pub config: RunConfig,
    pub cwd: PathBuf,
    pub child_cwd: PathBuf,
    pub task_session_id: String,
    pub agent_id: String,
    pub request: subagent::SubagentRequest,
    pub child_depth: u32,
    pub worktree: Option<AsyncSubagentWorktree>,
    pub permission_response_public_key: [u8; 32],
    /// Logical child turn allocated by the admitting actor.  Detached relay
    /// records must keep this identity across the parent/worker boundary.
    pub child_turn_id: TurnId,
    /// The actor already committed `Started` at source sequence one before
    /// spawning this worker.  Direct test/legacy launches may leave this false
    /// and let the worker emit the start itself.
    pub activity_start_precommitted: bool,
}

pub(crate) struct AsyncSubagentWorkerContext {
    pub input: AsyncSubagentWorkerInput,
    pub child_executor: ChildAgentExecutor<io::Sink>,
}

pub(crate) struct AsyncSubagentLaunchContext<'a> {
    pub config: &'a RunConfig,
    pub cwd: &'a Path,
    pub tool_request: &'a tool_types::ToolRequest,
    pub request: subagent::SubagentRequest,
    pub subagent_depth: u32,
    pub task_registry: &'a TaskRegistry,
    pub root_task_id: Option<&'a str>,
    /// Parent operation identity retained by detached activity after the
    /// admitting generation leaves the resident actor.
    pub parent_fence: Option<SurfaceOperationFence>,
    /// Parent actor ingress used to commit the detached `Started` fact before
    /// any worker process is spawned. The relay worker starts at source
    /// sequence two after this durable pre-launch commit.
    pub activity_ingress: Option<Arc<dyn crate::runtime_surface::RuntimeSubagentActivityIngress>>,
    /// Whether this launch counts against the session-wide running-child
    /// limit. A launch refused by the limit reports a capacity error instead of
    /// spawning an unowned process.
    pub enforce_admission: bool,
}

pub(crate) struct AsyncSubagentLaunchOutput {
    pub(crate) result: tool_types::ToolResult,
    pub(crate) task: Option<BackgroundTaskSummary>,
}

struct AsyncSubagentWorkerSpawnContext<'a> {
    config: &'a RunConfig,
    cwd: &'a Path,
    child_cwd: &'a Path,
    task_session_id: &'a str,
    agent_id: &'a str,
    request: &'a subagent::SubagentRequest,
    child_depth: u32,
    worktree: Option<&'a AsyncSubagentWorktree>,
    permission_response_public_key: &'a [u8; 32],
    child_turn_id: &'a TurnId,
    activity_start_precommitted: bool,
}

/// Bridges the actor-owned surface ingress into the emitter abstraction used
/// by child execution.  This is only used for the pre-launch `Started` fact
/// and for failures before a worker process can adopt the task.
#[derive(Clone)]
struct SurfaceActivitySink {
    ingress: Arc<dyn crate::runtime_surface::RuntimeSubagentActivityIngress>,
}

impl ChildAgentActivitySink for SurfaceActivitySink {
    fn publish(&self, event: SubagentActivityEvent) -> io::Result<SubagentActivityReceipt> {
        self.ingress.commit_activity(event)
    }
}

struct AsyncLaunchWorktree {
    child_cwd: PathBuf,
    worker: Option<AsyncSubagentWorktree>,
    fresh_guard: Option<WorktreeGuard>,
}

/// Lease-fenced detached activity publisher. The relay is the source delivery
/// boundary; the task registry remains only a repairable post-append mirror.
#[derive(Clone)]
struct DetachedRelayActivitySink {
    task_registry: TaskRegistry,
    task_lease: crate::tasks::TaskLease,
    task_id: String,
    attempt_id: String,
}

impl ChildAgentActivitySink for DetachedRelayActivitySink {
    fn publish(&self, event: SubagentActivityEvent) -> io::Result<SubagentActivityReceipt> {
        if !event.verify_digest() || event.attempt_id.as_str() != self.attempt_id {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "detached activity envelope failed digest or attempt validation",
            ));
        }
        let payload = serde_json::to_vec(&event).map_err(io::Error::other)?;
        let record = RelayRecord::new(
            &crate::subagent_event_relay::RelayLease::new(
                self.task_id.clone(),
                crate::subagent_event_relay::RelayTaskType::Subagent,
                self.task_lease.owner_id(),
                self.task_lease.epoch(),
                self.attempt_id.clone(),
            )
            .map_err(io::Error::other)?,
            event.source_sequence,
            event.surface_commit_id,
            payload,
        );
        let append = |record| {
            self.task_registry.append_subagent_event_with_lease(
                &self.task_lease,
                &self.task_id,
                &self.attempt_id,
                record,
            )
        };
        let result = match append(record.clone()) {
            // The same record can be sent again if the relay append reached
            // disk before the task's activity update could be saved.
            Err(TaskLeaseError::Persistence(_) | TaskLeaseError::Relay(RelayError::Io(_))) => {
                std::thread::sleep(Duration::from_millis(10));
                append(record)
            }
            result => result,
        };
        result
            .map(|_| SubagentActivityReceipt::Committed)
            .map_err(|error| {
                io::Error::other(format!(
                    "failed to publish activity for detached subagent {}: {error}",
                    self.task_id
                ))
            })
    }
}

impl AsyncLaunchWorktree {
    fn finish_fresh(self) -> Option<crate::worktree::WorktreeOutcome> {
        self.fresh_guard.and_then(|guard| guard.finish().ok())
    }

    fn detach(self) {
        if let Some(guard) = self.fresh_guard {
            std::mem::forget(guard);
        }
    }
}

pub(crate) struct SubagentLeaseHeartbeat {
    stop: mpsc::Sender<()>,
    worker: Option<std::thread::JoinHandle<()>>,
}

#[cfg(not(test))]
const LEASE_HEARTBEAT_INTERVAL: Duration = Duration::from_secs(5);
#[cfg(test)]
const LEASE_HEARTBEAT_INTERVAL: Duration = Duration::from_millis(100);

impl SubagentLeaseHeartbeat {
    /// Renews the continuation and, for a detached worker, its task lease.
    /// A detached worker also cancels execution when it loses either lease.
    pub(crate) fn start(
        task: Option<(TaskRegistry, crate::tasks::TaskLease, String)>,
        coordinator: ChildAgentCoordinator,
        continuation_lease: ContinuationLease,
        continuation_revision: Arc<Mutex<ContinuationRevision>>,
        cancel_on_lease_loss: Option<CancelToken>,
    ) -> Self {
        let (stop, receiver) = mpsc::channel();
        let worker = std::thread::spawn(move || {
            let task_lease_duration =
                Duration::from_millis(crate::tasks::TASK_LEASE_DURATION_MS as u64);
            let continuation_lease_duration =
                Duration::from_millis(coordinator.lease_duration_ms() as u64);
            let mut task_renewed_at = Instant::now();
            let mut continuation_renewed_at = Instant::now();
            loop {
                match receiver.recv_timeout(LEASE_HEARTBEAT_INTERVAL) {
                    Ok(()) | Err(mpsc::RecvTimeoutError::Disconnected) => return,
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                }
                if let Some((task_registry, task_lease, agent_id)) = &task {
                    match task_registry.renew_task_lease(task_lease, agent_id) {
                        Ok(()) => task_renewed_at = Instant::now(),
                        Err(error) => {
                            let storage_error = matches!(error, TaskLeaseError::Persistence(_));
                            if renewal_failure_ends_run(
                                storage_error,
                                task_renewed_at.elapsed(),
                                task_lease_duration,
                            ) {
                                break;
                            }
                            continue;
                        }
                    }
                }
                let Ok(mut revision) = continuation_revision.lock() else {
                    return;
                };
                let renewal = coordinator.renew(&continuation_lease, *revision);
                let renewal = match renewal {
                    Err(crate::agent_continuation::AgentContinuationError::RevisionConflict {
                        actual,
                        ..
                    }) => coordinator.renew(&continuation_lease, actual),
                    result => result,
                };
                match renewal {
                    Ok(projection) => {
                        *revision = projection.revision;
                        continuation_renewed_at = Instant::now();
                    }
                    Err(error) => {
                        let storage_error = matches!(
                            error,
                            crate::agent_continuation::AgentContinuationError::Persistence { .. }
                        );
                        if renewal_failure_ends_run(
                            storage_error,
                            continuation_renewed_at.elapsed(),
                            continuation_lease_duration,
                        ) {
                            break;
                        }
                    }
                }
            }
            if let Some(cancel) = cancel_on_lease_loss {
                cancel.cancel();
            }
        });
        Self {
            stop,
            worker: Some(worker),
        }
    }
}

impl Drop for SubagentLeaseHeartbeat {
    fn drop(&mut self) {
        let _ = self.stop.send(());
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

/// Whether a failed lease renewal ends the run. A storage error while the
/// lease may still stand is retried at the next beat; any other error, or a
/// storage error once the lease could have lapsed, means the lease is lost.
fn renewal_failure_ends_run(storage_error: bool, since_renewed: Duration, lease: Duration) -> bool {
    !storage_error || since_renewed >= lease
}

pub fn run_async_subagent_worker(input: AsyncSubagentWorkerInput) -> i32 {
    run_async_subagent_worker_with_executor(AsyncSubagentWorkerContext {
        input,
        child_executor: execute_child_agent_loop,
    })
}

pub(crate) fn run_async_subagent_worker_with_executor(context: AsyncSubagentWorkerContext) -> i32 {
    let AsyncSubagentWorkerContext {
        input,
        child_executor,
    } = context;
    let AsyncSubagentWorkerInput {
        mut config,
        cwd,
        child_cwd,
        task_session_id,
        agent_id,
        request,
        child_depth,
        worktree,
        permission_response_public_key,
        child_turn_id,
        activity_start_precommitted: _,
    } = input;
    let owns_worktree = request.resume_from.is_none();
    let task_registry = match wait_for_async_subagent_adoption(&task_session_id, &cwd, &agent_id) {
        Ok(registry) => registry,
        Err(_) => return 1,
    };
    let task_lease = match task_registry.acquire_task_lease(&agent_id) {
        Ok(lease) => lease,
        Err(_) => return 1,
    };
    if task_registry
        .mark_running_with_lease(&task_lease, &agent_id)
        .is_err()
    {
        return 1;
    }
    let coordinator = match ChildAgentCoordinator::with_owner_id(
        task_registry.clone(),
        format!("async-subagent:{}:{agent_id}", std::process::id()),
    ) {
        Ok(coordinator) => coordinator,
        Err(error) => {
            let mut message = continuation_error("failed to initialize async continuation", &error);
            let worktree = finish_async_worker_worktree(worktree, owns_worktree);
            append_worktree_outcome(&mut message, worktree.as_ref());
            let _ = task_registry.fail_with_usage_and_lease(&task_lease, &agent_id, message, None);
            return 1;
        }
    };
    let detached_binding = match task_registry.detached_subagent_binding(&agent_id) {
        Ok(Some(binding)) => binding,
        Ok(None) => {
            let message = "detached subagent owner binding is missing or stale".to_string();
            let _ = task_registry.fail_with_usage_and_lease(&task_lease, &agent_id, message, None);
            return 1;
        }
        Err(error) => {
            let message = format!("failed to load detached subagent owner binding: {error}");
            let _ = task_registry.fail_with_usage_and_lease(&task_lease, &agent_id, message, None);
            return 1;
        }
    };
    if detached_binding.permission_response_public_key != permission_response_public_key {
        let message =
            "detached subagent response key does not match the actor-issued launch material"
                .to_string();
        let _ = task_registry.fail_with_usage_and_lease(
            &task_lease,
            &agent_id,
            message.to_string(),
            None,
        );
        return 1;
    }
    let prepared = match coordinator.prepared(&agent_id) {
        Ok(prepared) => prepared,
        Err(error) => {
            let mut message = continuation_error("failed to load async continuation", &error);
            let worktree = finish_async_worker_worktree(worktree, owns_worktree);
            append_worktree_outcome(&mut message, worktree.as_ref());
            let message = match coordinator.fail_unstarted_worker(
                &agent_id,
                &detached_binding.attempt_id,
                message.clone(),
            ) {
                Ok(projection) => append_projection_footer(message, Some(&projection)),
                Err(error) => {
                    format!("{message}\n\nfailed to commit async continuation terminal: {error}")
                }
            };
            let _ = task_registry.fail_with_usage_and_lease(&task_lease, &agent_id, message, None);
            return 1;
        }
    };
    if let Err(error) = restore_worker_agent(&mut config, &request, &prepared) {
        let worktree = finish_async_worker_worktree(worktree, owns_worktree);
        let mut error = error;
        append_worktree_outcome(&mut error, worktree.as_ref());
        let _ = task_registry.fail_with_usage_and_lease(&task_lease, &agent_id, error, None);
        return 1;
    }
    let continuation_lease = match coordinator
        .acquire(&prepared)
        .or_else(|_| coordinator.acquire(&prepared))
    {
        Ok(lease) => lease,
        Err(error) => {
            let mut message = continuation_error("failed to acquire async continuation", &error);
            let worktree = finish_async_worker_worktree(worktree, owns_worktree);
            append_worktree_outcome(&mut message, worktree.as_ref());
            let _ = task_registry.fail_with_usage_and_lease(&task_lease, &agent_id, message, None);
            return 1;
        }
    };
    let continuation_start = match prepared.checkpoint.clone() {
        Some(checkpoint) => match ChildAgentContinuationStart::new(
            prepared.continuation_id.clone(),
            prepared.attempt_id.clone(),
            prepared.prompt_id.clone(),
            checkpoint,
            ChildAgentCompatibilityIdentity::new(prepared.compatibility.compatibility_hash),
        ) {
            Ok(start) => Some(start),
            Err(error) => {
                let mut message =
                    continuation_error("failed to construct async continuation start", &error);
                let worktree = finish_async_worker_worktree(worktree, owns_worktree);
                append_worktree_outcome(&mut message, worktree.as_ref());
                let projection = commit_async_terminal(
                    &coordinator,
                    &continuation_lease,
                    None,
                    AgentTerminal::Failed {
                        error: message.clone(),
                    },
                )
                .ok();
                let message = append_projection_footer(message, projection.as_ref());
                let _ =
                    task_registry.fail_with_usage_and_lease(&task_lease, &agent_id, message, None);
                return 1;
            }
        },
        None => None,
    };
    let (checkpoint_observer, shared_revision) =
        build_checkpoint_observer(coordinator.clone(), continuation_lease.clone(), &prepared);
    let cancel = CancelToken::new();
    let heartbeat = SubagentLeaseHeartbeat::start(
        Some((task_registry.clone(), task_lease.clone(), agent_id.clone())),
        coordinator.clone(),
        continuation_lease.clone(),
        Arc::clone(&shared_revision),
        Some(cancel.clone()),
    );
    let instructions = instructions::load_for_cwd_or_default(&cwd);
    let memory = memory::load_for_cwd(&cwd);
    let hooks = HookRunner::new_with_capabilities(
        config.hooks.clone(),
        CapabilitySet::for_approval_mode(config.approval_mode),
    );
    let mcp_registry =
        orca_mcp::initialize_registry(&config.mcp_servers, config.mcp_credentials_path.clone());
    mcp_registry.wait_for_startup(&|| false);
    let child_request = ChildAgentRequest {
        prompt: request.prompt,
        subagent_type: request.subagent_type,
        model: request.model,
        depth: child_depth,
        emit_deltas: true,
        headless_root: config.tools.headless_exec,
        allowed_tools: None,
        tool_policy_label: None,
        workflow_ipc: None,
        continuation: continuation_start,
        fork_prefix: prepared.fork_prefix.clone(),
    };
    let surface_task_id = SurfaceTaskId::try_new(agent_id.clone())
        .expect("async task registry created a non-empty task id");
    let activity_sink: Arc<dyn ChildAgentActivitySink> = Arc::new(DetachedRelayActivitySink {
        task_registry: task_registry.clone(),
        task_lease: task_lease.clone(),
        task_id: agent_id.clone(),
        attempt_id: prepared.attempt_id.as_str().to_string(),
    });
    // The admitting actor allocates this identity before process spawn.  Keep
    // it unchanged for permission requests and every subsequent relay event.
    let activity = Arc::new(
        ChildAgentActivityEmitter::new_with_revision_source_and_sequence(
            SubagentActivityIdentity {
                task_id: surface_task_id.clone(),
                subagent_id: SurfaceSubagentId::try_new(agent_id.clone())
                    .expect("async task registry created a non-empty task id"),
                attempt_id: prepared.attempt_id.clone(),
                turn_id: child_turn_id.clone(),
                owner: SubagentActivityOwner::DetachedTask {
                    task_id: surface_task_id.clone(),
                    task_revision: detached_binding.task_revision,
                    authority_digest: detached_binding.authority_digest,
                },
            },
            activity_sink,
            Arc::new(std::sync::atomic::AtomicU64::new(1)),
            1,
        ),
    );
    // The actor may already have committed this start to the surface, but the
    // worker relay is an independent durable log and must still begin at
    // sequence one. The parent drainer starts after the surface revision and
    // therefore skips this duplicate relay record.
    if let Err(error) = activity.publish_payload(SubagentActivityPayload::Started {
        description: DisplayText::new(&request.description),
        batch_id: format!("async-{agent_id}"),
        batch_size: 1,
    }) {
        let worktree = finish_async_worker_worktree(worktree, owns_worktree);
        let mut message = format!("failed to publish async subagent start: {error}");
        append_worktree_outcome(&mut message, worktree.as_ref());
        let _ = task_registry.fail_with_usage_and_lease(&task_lease, &agent_id, message, None);
        return 1;
    }
    let child_permission_handler = Arc::new(DetachedPermissionHandler::new(
        task_registry.clone(),
        detached_binding.clone(),
        ChildPermissionIdentity::new_with_task_revision(
            surface_task_id.clone(),
            detached_binding.task_revision,
            SurfaceSubagentId::try_new(agent_id.clone())
                .expect("async task registry created a non-empty task id"),
            child_turn_id.clone(),
            activity.revision_source(),
        ),
        cancel.clone(),
    ));
    let mut child_events = EventFactory::new(format!("subagent-{agent_id}"));
    let mut child_lifecycle = RuntimeSessionLifecycle::new(format!("subagent-{agent_id}"));
    child_lifecycle.start_task(RuntimeTaskKind::Subagent);
    let mut child_sink = EventSink::new(child_event_output(), config.output_format).with_observer(
        Arc::new(ChildEventActivityObserver {
            emitter: Arc::clone(&activity),
        }),
    );
    let child = panic::catch_unwind(AssertUnwindSafe(|| {
        let mut child_runtime = ChildAgentRuntime::new(ChildAgentRuntimeContext {
            cwd: &child_cwd,
            events: &mut child_events,
            sink: &mut child_sink,
            instructions: &instructions,
            memory: &memory,
            mcp_registry: &mcp_registry,
            hooks: &hooks,
            cancel: &cancel,
            lifecycle: Some(&mut child_lifecycle),
            task_registry: Some(&task_registry),
            root_task_id: Some(&agent_id),
            child_task_id: Some(&agent_id),
            checkpoint_observer: Some(&checkpoint_observer),
            permission_handler: Some(
                child_permission_handler
                    as Arc<
                        dyn crate::runtime_permission::RuntimePermissionRequestHandler
                            + Send
                            + Sync,
                    >,
            ),
            turn_id: Some(child_turn_id),
            executor: child_executor,
        });
        crate::agent_child::run_child_agent(&config, &child_request, &mut child_runtime)
    }));
    drop(heartbeat);
    let (child, child_cost_tracker) = match child {
        Ok((child, cost_tracker)) => (child, cost_tracker),
        Err(payload) => {
            let mut message = format!(
                "Async subagent worker panicked after execution started: {}. Inspect external state before retrying.",
                panic_payload_message(payload)
            );
            let worktree = finish_async_worker_worktree(worktree, owns_worktree);
            append_worktree_outcome(&mut message, worktree.as_ref());
            let projection = match commit_async_terminal(
                &coordinator,
                &continuation_lease,
                Some(&shared_revision),
                AgentTerminal::Indeterminate {
                    reason: message.clone(),
                },
            ) {
                Ok(projection) => Some(projection),
                Err(error) => {
                    message.push_str(&format!(
                        "\n\nfailed to commit async continuation terminal: {error}"
                    ));
                    None
                }
            };
            if projection.is_some()
                && let Err(error) = activity.publish_payload(SubagentActivityPayload::Completed {
                    status: SurfaceSubagentTerminalStatus::Failed,
                    output: None,
                    error: Some(DisplayText::new(&message)),
                    usage: None,
                })
            {
                message.push_str(&format!(
                    "\n\nchild activity terminal could not be published: {error}"
                ));
            }
            let message = append_projection_footer(message, projection.as_ref());
            let message = async_subagent_result_payload(message, None);
            let _ = task_registry.fail_with_usage_and_lease(&task_lease, &agent_id, message, None);
            return 1;
        }
    };
    if let (Some(reservation), Some(usage)) = (&request.budget_reservation, child.budget_usage) {
        if let Err(error) = reservation.settle(usage) {
            let _ = task_registry.fail_with_usage_and_lease(
                &task_lease,
                &agent_id,
                format!("child budget settlement failed: {error}"),
                None,
            );
            return 1;
        }
    }
    let terminal_status = match &child.status {
        RunStatus::Success => SurfaceSubagentTerminalStatus::Completed,
        RunStatus::Cancelled => SurfaceSubagentTerminalStatus::Cancelled,
        RunStatus::Failed | RunStatus::ApprovalRequired | RunStatus::VerificationFailed => {
            SurfaceSubagentTerminalStatus::Failed
        }
        RunStatus::Blocked { .. } => SurfaceSubagentTerminalStatus::Blocked,
    };
    let completed_task = child_lifecycle
        .finish_task(child.status.clone())
        .cloned()
        .unwrap_or_else(|| {
            child_lifecycle.active_task().cloned().unwrap_or_else(|| {
                RuntimeSessionLifecycle::new(format!("subagent-{agent_id}"))
                    .start_task(RuntimeTaskKind::Subagent)
                    .clone()
            })
        });
    let worktree = finish_async_worker_worktree(worktree, owns_worktree);
    let usage = usage_totals_if_non_empty(child_cost_tracker.totals());
    if child.status == RunStatus::Success {
        let mut output = child
            .final_message
            .unwrap_or_else(|| "(subagent completed without a final message)".to_string());
        output = match validate_subagent_output_schema(
            &request.description,
            request.schema.as_ref(),
            &output,
        ) {
            Ok(normalized) => normalized,
            Err(mut error) => {
                append_worktree_outcome(&mut error, worktree.as_ref());
                let projection = match commit_async_terminal(
                    &coordinator,
                    &continuation_lease,
                    Some(&shared_revision),
                    AgentTerminal::Failed {
                        error: error.clone(),
                    },
                ) {
                    Ok(projection) => projection,
                    Err(commit_error) => {
                        let error = format!(
                            "{error}\n\nfailed to commit async continuation terminal: {commit_error}"
                        );
                        let failed_task = completed_task.with_status(RuntimeTaskStatus::Failed);
                        let error =
                            async_subagent_result_payload(error, Some(failed_task.payload()));
                        let _ = task_registry.fail_with_usage_and_lease(
                            &task_lease,
                            &agent_id,
                            error,
                            usage,
                        );
                        return 1;
                    }
                };
                let mut error = append_projection_footer(error, Some(&projection));
                if let Err(activity_error) =
                    activity.publish_payload(SubagentActivityPayload::Completed {
                        status: SurfaceSubagentTerminalStatus::Failed,
                        output: None,
                        error: Some(DisplayText::new(&error)),
                        usage: usage.map(|_| child_cost_tracker.totals()),
                    })
                {
                    error.push_str(&format!(
                    "\n\nchild activity terminal could not be durably published: {activity_error}"
                ));
                }
                let failed_task = completed_task.with_status(RuntimeTaskStatus::Failed);
                let error = async_subagent_result_payload(error, Some(failed_task.payload()));
                let _ =
                    task_registry.fail_with_usage_and_lease(&task_lease, &agent_id, error, usage);
                return 1;
            }
        };
        append_worktree_outcome(&mut output, worktree.as_ref());
        let projection = match commit_async_terminal(
            &coordinator,
            &continuation_lease,
            Some(&shared_revision),
            AgentTerminal::Completed {
                result: Some(output.clone()),
            },
        ) {
            Ok(projection) => projection,
            Err(error) => {
                let error =
                    continuation_error("failed to commit async continuation terminal", &error);
                let error = async_subagent_result_payload(error, Some(completed_task.payload()));
                let _ =
                    task_registry.fail_with_usage_and_lease(&task_lease, &agent_id, error, usage);
                return 1;
            }
        };
        output = append_projection_footer(output, Some(&projection));
        if let Err(error) = activity.publish_payload(SubagentActivityPayload::Completed {
            status: terminal_status.clone(),
            output: Some(DisplayText::new(&output)),
            error: None,
            usage: Some(child_cost_tracker.totals()),
        }) {
            let error = format!("child activity terminal could not be durably published: {error}");
            let error = async_subagent_result_payload(
                error,
                Some(
                    completed_task
                        .with_status(RuntimeTaskStatus::Failed)
                        .payload(),
                ),
            );
            let _ = task_registry.fail_with_usage_and_lease(&task_lease, &agent_id, error, usage);
            return 1;
        }
        let output = async_subagent_result_payload(output, Some(completed_task.payload()));
        if task_registry
            .complete_with_usage_and_lease(&task_lease, &agent_id, output, usage)
            .is_ok()
        {
            return 0;
        }
    } else {
        let mut error = match &child.status {
            RunStatus::Blocked { blocker } => {
                crate::runtime_subagent_call::blocked_subagent_output(blocker)
            }
            _ => child
                .error
                .or(child.final_message)
                .unwrap_or_else(|| format!("subagent ended with status {:?}", child.status)),
        };
        append_worktree_outcome(&mut error, worktree.as_ref());
        let terminal = match child.status {
            RunStatus::Cancelled => AgentTerminal::Cancelled {
                reason: Some(error.clone()),
            },
            _ => AgentTerminal::Failed {
                error: error.clone(),
            },
        };
        let projection = match commit_async_terminal(
            &coordinator,
            &continuation_lease,
            Some(&shared_revision),
            terminal,
        ) {
            Ok(projection) => projection,
            Err(commit_error) => {
                let error = format!(
                    "{error}\n\nfailed to commit async continuation terminal: {commit_error}"
                );
                let error = async_subagent_result_payload(
                    error,
                    Some(
                        completed_task
                            .with_status(RuntimeTaskStatus::Failed)
                            .payload(),
                    ),
                );
                let _ =
                    task_registry.fail_with_usage_and_lease(&task_lease, &agent_id, error, usage);
                return 1;
            }
        };
        let mut error = append_projection_footer(error, Some(&projection));
        if let Err(activity_error) = activity.publish_payload(SubagentActivityPayload::Completed {
            status: terminal_status,
            output: None,
            error: Some(DisplayText::new(&error)),
            usage: Some(child_cost_tracker.totals()),
        }) {
            error.push_str(&format!(
                "\n\nchild activity terminal could not be durably published: {activity_error}"
            ));
        }
        let error = async_subagent_result_payload(error, Some(completed_task.payload()));
        let settlement = if let RunStatus::Blocked { blocker } = &child.status {
            task_registry.block_with_usage_and_lease(
                &task_lease,
                &agent_id,
                error,
                blocker.clone(),
                usage,
            )
        } else {
            task_registry.fail_with_usage_and_lease(&task_lease, &agent_id, error, usage)
        };
        if settlement.is_ok() {
            return 1;
        }
    }
    1
}

fn restore_worker_agent(
    config: &mut RunConfig,
    request: &subagent::SubagentRequest,
    prepared: &PreparedContinuation,
) -> Result<(), String> {
    if request.frozen_agent != prepared.compatibility.frozen_agent {
        return Err("custom agent launch snapshot does not match the durable continuation".into());
    }
    if request.frozen_agent.is_some()
        && (request.subagent_type.identifier() != prepared.compatibility.subagent_type
            || request.model != prepared.compatibility.model)
    {
        return Err("custom agent launch identity does not match the durable continuation".into());
    }
    subagent::apply_frozen_agent(
        config,
        &request.subagent_type,
        prepared.compatibility.frozen_agent.as_ref(),
    )
}

pub(crate) fn launch_async_subagent(
    context: AsyncSubagentLaunchContext<'_>,
) -> AsyncSubagentLaunchOutput {
    if context.task_registry.is_process_local()
        || context.parent_fence.is_none()
        || context.activity_ingress.is_none()
    {
        return AsyncSubagentLaunchOutput {
            task: None,
            result: tool_types::ToolResult::failed_before_start(
                context.tool_request,
                "async subagents require persistent task ownership and an actor-owned parent fence and activity ingress",
                None,
            ),
        };
    }

    let registry = context.task_registry.clone();
    let config = context.config.clone();
    let limits = config.subagents.limits;
    let submission = match registry.execution_scope(&limits).submit_subagent(
        context.request.description.clone(),
        serialized_subagent_type(&context.request.subagent_type),
        context.root_task_id.map(str::to_owned),
        chrono::Utc::now().timestamp_millis(),
    ) {
        Ok(submission) => submission,
        Err(error) => {
            return AsyncSubagentLaunchOutput {
                result: tool_types::ToolResult::failed_before_start(
                    context.tool_request,
                    error.message(),
                    None,
                ),
                task: None,
            };
        }
    };
    let task_id = submission.task_id;
    if submission.cancelled {
        return async_launch_output(
            &registry,
            &task_id,
            tool_types::ToolResult::cancelled_before_start(
                context.tool_request,
                "parent cancelled",
            ),
        );
    }
    registry.mark_subagent_result_pending(&task_id);
    if let Some(reservation) = &context.request.budget_reservation {
        if let Err(error) = reservation.bind_task(&task_id).and_then(|_| {
            registry
                .bind_child_budget(&task_id, reservation.clone())
                .map_err(io::Error::other)
        }) {
            let _ = registry.fail(&task_id, error.to_string());
            return async_launch_output(
                &registry,
                &task_id,
                tool_types::ToolResult::failed_before_start(
                    context.tool_request,
                    error.to_string(),
                    None,
                ),
            );
        }
    }
    let mut budget_guard = crate::child_budget_ledger::PendingChildBudget::new(
        context.request.budget_reservation.clone(),
    );

    if let Some(duration) = context.request.deadline_ms {
        let deadline = chrono::Utc::now()
            .timestamp_millis()
            .saturating_add(duration.min(i64::MAX as u64) as i64);
        let _ = registry.set_deadline_at(&task_id, deadline, "caller deadline");
    }
    let result = tool_types::ToolResult::running(context.tool_request, serde_json::json!({
        "task_id": task_id, "agent_id": task_id, "accepted": true,
        "status": if submission.admission == crate::execution_scope::Admission::Started { "running" } else { "queued" },
        "wait_reason": if submission.admission == crate::execution_scope::Admission::Queued { Some("execution_capacity") } else { None },
    }).to_string(), false);
    let cwd = context.cwd.to_path_buf();
    let tool_request = context.tool_request.clone();
    let request = context.request;
    let depth = context.subagent_depth;
    let root = context.root_task_id.map(str::to_owned);
    let fence = context.parent_fence;
    let ingress = context.activity_ingress;
    let child_registry = registry.clone();
    let child_id = task_id.clone();
    let queued =
        registry
            .scope_arbiter()
            .enqueue(registry.clone(), task_id.clone(), limits, move || {
                budget_guard.start();
                let output = launch_admitted_async_subagent(
                    AsyncSubagentLaunchContext {
                        config: &config,
                        cwd: &cwd,
                        tool_request: &tool_request,
                        request,
                        subagent_depth: depth,
                        task_registry: &child_registry,
                        root_task_id: root.as_deref(),
                        parent_fence: fence,
                        activity_ingress: ingress,
                        enforce_admission: false,
                    },
                    &child_id,
                );
                if output.result.terminal().started == tool_types::ToolInvocationStarted::No
                    && let Some(reservation) = &budget_guard.reservation
                    && let Err(error) =
                        reservation.settle(orca_core::budget::BudgetUsage::default())
                {
                    let _ = child_registry.fail(
                        &child_id,
                        format!("child budget settlement failed: {error}"),
                    );
                }
                if matches!(
                    output.result.status,
                    orca_core::tool_types::ToolStatus::Failed
                ) {
                    let _ = child_registry.fail(
                        &child_id,
                        output
                            .result
                            .output
                            .unwrap_or_else(|| "launch failed".into()),
                    );
                }
            });
    if let Err(error) = queued {
        let _ = registry.fail(&task_id, error.to_string());
        return async_launch_output(
            &registry,
            &task_id,
            tool_types::ToolResult::failed_before_start(
                context.tool_request,
                error.to_string(),
                None,
            ),
        );
    }
    async_launch_output(&registry, &task_id, result)
}

fn launch_admitted_async_subagent(
    context: AsyncSubagentLaunchContext<'_>,
    submitted_task_id: &str,
) -> AsyncSubagentLaunchOutput {
    let AsyncSubagentLaunchContext {
        config,
        cwd,
        tool_request,
        request,
        subagent_depth,
        task_registry,
        root_task_id,
        parent_fence,
        activity_ingress,
        enforce_admission,
    } = context;
    let mut request = subagent::with_delegation_snapshot(
        request,
        orca_core::config::DelegationSnapshot::from_config(config),
    );
    if task_registry.is_process_local() {
        return AsyncSubagentLaunchOutput {
            result: tool_types::ToolResult::failed(
                tool_request,
                "background subagents require persistent task ownership; enable saved history for this run",
                None,
            ),
            task: None,
        };
    }
    if parent_fence.is_none() {
        return AsyncSubagentLaunchOutput {
            result: tool_types::ToolResult::failed(
                tool_request,
                "async subagents require an actor-owned parent operation fence",
                None,
            ),
            task: None,
        };
    }
    let Some(activity_ingress) = activity_ingress else {
        return AsyncSubagentLaunchOutput {
            result: tool_types::ToolResult::failed(
                tool_request,
                "async subagents require an actor-owned activity ingress for pre-launch Started",
                None,
            ),
            task: None,
        };
    };
    // Capacity is decided by the scope, before any durable task or OS process
    // exists. Only a real boundary refuses; a full execution pool is not a
    // refusal, it is a queue position, so the child is still accepted and the
    // caller is told it is waiting rather than being asked to resubmit.
    if enforce_admission {
        let scope = task_registry.execution_scope(&config.subagents.limits);
        if let Some(refusal) = scope.refuses() {
            return AsyncSubagentLaunchOutput {
                result: tool_types::ToolResult::failed_before_start(
                    tool_request,
                    refusal.message(),
                    None,
                ),
                task: None,
            };
        }
    }
    let coordinator = match ChildAgentCoordinator::new(task_registry.clone()) {
        Ok(coordinator) => coordinator,
        Err(error) => {
            return AsyncSubagentLaunchOutput {
                result: tool_types::ToolResult::failed(
                    tool_request,
                    continuation_error("failed to initialize async continuation", &error),
                    None,
                ),
                task: None,
            };
        }
    };
    let source = match request.resume_from.as_deref() {
        Some(selector) => match coordinator.prepared(selector) {
            Ok(source) => Some(source),
            Err(error) => {
                return AsyncSubagentLaunchOutput {
                    result: tool_types::ToolResult::failed(
                        tool_request,
                        continuation_error("failed to resolve async continuation", &error),
                        None,
                    ),
                    task: None,
                };
            }
        },
        None => None,
    };
    let agent_type = source
        .as_ref()
        .map(|source| source.compatibility.subagent_type.clone())
        .or_else(|| serialized_subagent_type(&request.subagent_type));
    let _ = agent_type;
    let agent_id = submitted_task_id.to_owned();
    if task_registry.is_cancelled(&agent_id) {
        let _ = task_registry.stop(
            &agent_id,
            "Task stopped because its foreground owner was cancelled".to_string(),
        );
        return async_launch_output(
            task_registry,
            &agent_id,
            tool_types::ToolResult::cancelled_before_start(
                tool_request,
                "the foreground operation was cancelled before the async subagent started",
            ),
        );
    }
    if let Some(source) = source.as_ref()
        && let Err(error) = validate_resume_overrides(
            tool_request,
            &request.subagent_type,
            request.model.as_deref(),
            request.isolation,
            source,
        )
    {
        let _ = task_registry.fail(&agent_id, error.clone());
        return async_launch_output(
            task_registry,
            &agent_id,
            tool_types::ToolResult::failed(tool_request, error, None),
        );
    }
    request.subagent_type = source
        .as_ref()
        .map(|source| SubagentType::from_str(&source.compatibility.subagent_type))
        .unwrap_or(request.subagent_type);
    request.model = source
        .as_ref()
        .map(|source| source.compatibility.model.clone())
        .unwrap_or(request.model);
    request.isolation = source
        .as_ref()
        .map(|source| source.compatibility.isolation)
        .unwrap_or(request.isolation);
    let mcp_registry =
        orca_mcp::initialize_registry(&config.mcp_servers, config.mcp_credentials_path.clone());
    mcp_registry.wait_for_startup(&|| false);
    let freeze_result = if let Some(source) = &source {
        subagent::restore_frozen_agent(config, source).map(|frozen| {
            request.frozen_agent = frozen;
        })
    } else {
        subagent::freeze_agent_request(None, config, cwd, &mcp_registry, &mut request)
    };
    if let Err(error) = freeze_result {
        let _ = task_registry.fail(&agent_id, error.clone());
        return async_launch_output(
            task_registry,
            &agent_id,
            tool_types::ToolResult::failed_before_start(tool_request, error, None),
        );
    }
    if let Some(frozen) = &request.frozen_agent {
        request.delegation = Some(frozen.delegation.clone());
    }
    let delegation = request
        .delegation
        .clone()
        .unwrap_or_else(|| orca_core::config::DelegationSnapshot::from_config(config));
    let mut child_config = config.clone();
    delegation.apply_to(&mut child_config, request.model.clone());
    if let Err(error) = subagent::apply_frozen_agent(
        &mut child_config,
        &request.subagent_type,
        request.frozen_agent.as_ref(),
    ) {
        let _ = task_registry.fail(&agent_id, error.clone());
        return async_launch_output(
            task_registry,
            &agent_id,
            tool_types::ToolResult::failed_before_start(tool_request, error, None),
        );
    }
    request.model = child_config.model.as_option();
    let launch_worktree =
        match prepare_async_launch_worktree(source.as_ref(), request.isolation, cwd) {
            Ok(worktree) => worktree,
            Err(error) => {
                let _ = task_registry.fail(&agent_id, error.clone());
                return async_launch_output(
                    task_registry,
                    &agent_id,
                    tool_types::ToolResult::failed(tool_request, error, None),
                );
            }
        };
    let worktree_binding = launch_worktree
        .worker
        .as_ref()
        .map(|worktree| WorktreeBinding {
            repo_root: worktree.repo_root.display().to_string(),
            path: worktree.path.display().to_string(),
        });
    let effective_cwd = launch_worktree.child_cwd.display().to_string();
    let (compatibility_model, compatibility_hash) = match compute_resumable_model_compatibility(
        source.as_ref(),
        &request.subagent_type,
        request.model.as_deref(),
        request.isolation,
        &effective_cwd,
        worktree_binding.as_ref(),
        &delegation,
        &mcp_registry,
        &child_config.external_tools,
        request.frozen_agent.as_ref(),
    ) {
        Ok(compatibility) => compatibility,
        Err(error) => {
            let worktree = launch_worktree.finish_fresh();
            let mut error = continuation_error("failed to compute async compatibility", &error);
            append_worktree_outcome(&mut error, worktree.as_ref());
            let _ = task_registry.fail(&agent_id, error.clone());
            return async_launch_output(
                task_registry,
                &agent_id,
                tool_types::ToolResult::failed(tool_request, error, None),
            );
        }
    };
    let compatibility = ContinuationCompatibility {
        subagent_type: serialized_subagent_type(&request.subagent_type)
            .unwrap_or_else(|| "general".to_string()),
        frozen_agent: request.frozen_agent.clone(),
        model: compatibility_model,
        isolation: request.isolation,
        effective_cwd,
        worktree: worktree_binding,
        compatibility_hash,
    };
    let prompt_id = AgentPromptId::new();
    let prepared = match source.as_ref() {
        Some(_) => coordinator.prepare_resume_with_parent_fence(
            ResumeContinuationInput {
                selector: request
                    .resume_from
                    .clone()
                    .expect("resolved async resume source has selector"),
                parent_task_id: root_task_id.map(str::to_string),
                task_id: agent_id.clone(),
                prompt_id,
                compatibility,
            },
            parent_fence.as_ref(),
        ),
        None => coordinator.create_with_fork(
            CreateContinuationInput {
                continuation_id: Some(AgentContinuationId::new()),
                parent_task_id: root_task_id.map(str::to_string),
                task_id: agent_id.clone(),
                prompt_id,
                compatibility,
            },
            request.fork_prefix_ref,
        ),
    };
    let prepared = match prepared {
        Ok(prepared) => prepared,
        Err(error) => {
            let worktree = launch_worktree.finish_fresh();
            let mut error = continuation_error("failed to prepare async continuation", &error);
            append_worktree_outcome(&mut error, worktree.as_ref());
            let _ = task_registry.fail(&agent_id, error.clone());
            return async_launch_output(
                task_registry,
                &agent_id,
                tool_types::ToolResult::failed(tool_request, error, None),
            );
        }
    };
    // Persist the actor-issued detached owner before the worker is spawned.
    // The worker later reloads this binding after adoption; configuration
    // compatibility hashes are not used as authority credentials.
    let detached_binding = match task_registry.register_detached_subagent_binding(
        &agent_id,
        &agent_id,
        prepared.attempt_id.clone(),
        TaskRevision::try_new(1).expect("one is a valid task revision"),
        parent_fence,
    ) {
        Ok(binding) => binding,
        Err(error) => {
            let worktree = launch_worktree.finish_fresh();
            let mut error = format!("failed to persist detached subagent owner: {error}");
            append_worktree_outcome(&mut error, worktree.as_ref());
            let projection = coordinator
                .commit_prepared_terminal(
                    &prepared,
                    AgentTerminal::Failed {
                        error: error.clone(),
                    },
                )
                .ok();
            let error = append_projection_footer(error, projection.as_ref());
            let _ = task_registry.fail(&agent_id, error.clone());
            return async_launch_output(
                task_registry,
                &agent_id,
                tool_types::ToolResult::failed(tool_request, error, None),
            );
        }
    };
    let child_turn_id = TurnId::new();
    let parent_activity = Arc::new(ChildAgentActivityEmitter::new(
        SubagentActivityIdentity {
            task_id: SurfaceTaskId::try_new(agent_id.clone())
                .expect("async task registry created a non-empty task id"),
            subagent_id: SurfaceSubagentId::try_new(agent_id.clone())
                .expect("async task registry created a non-empty task id"),
            attempt_id: prepared.attempt_id.clone(),
            turn_id: child_turn_id.clone(),
            owner: SubagentActivityOwner::DetachedTask {
                task_id: SurfaceTaskId::try_new(agent_id.clone())
                    .expect("async task registry created a non-empty task id"),
                task_revision: detached_binding.task_revision,
                authority_digest: detached_binding.authority_digest,
            },
        },
        Arc::new(SurfaceActivitySink {
            ingress: activity_ingress.clone(),
        }),
    ));
    if let Err(error) = parent_activity.publish_payload(SubagentActivityPayload::Started {
        description: DisplayText::new(&request.description),
        batch_id: format!("async-{agent_id}"),
        batch_size: 1,
    }) {
        let worktree = launch_worktree.finish_fresh();
        let mut message = format!("failed to commit async subagent Started activity: {error}");
        append_worktree_outcome(&mut message, worktree.as_ref());
        // The surface sequence starts at one. If Started itself was rejected,
        // publishing a sequence-two terminal would create an orphaned gap.
        // Keep the durable continuation/task state fail-closed and let the
        // rejected Started remain absent from the surface projection.
        let projection = match coordinator.commit_prepared_terminal(
            &prepared,
            AgentTerminal::Failed {
                error: message.clone(),
            },
        ) {
            Ok(projection) => Some(projection),
            Err(commit_error) => {
                message.push_str(&format!(
                    "\n\nfailed to commit async continuation terminal: {commit_error}"
                ));
                None
            }
        };
        let message = append_projection_footer(message, projection.as_ref());
        let _ = task_registry.fail(&agent_id, message.clone());
        return async_launch_output(
            task_registry,
            &agent_id,
            tool_types::ToolResult::failed(tool_request, message, None),
        );
    }
    if let Err(error) = task_registry.mark_worker_spawned(&agent_id, 0) {
        let worktree = launch_worktree.finish_fresh();
        let mut error = error;
        append_worktree_outcome(&mut error, worktree.as_ref());
        error = finish_async_launch_failure(&coordinator, &prepared, &parent_activity, error);
        let _ = task_registry.fail(&agent_id, error.clone());
        return async_launch_output(
            task_registry,
            &agent_id,
            tool_types::ToolResult::failed(tool_request, error, None),
        );
    }
    match spawn_async_subagent_worker(AsyncSubagentWorkerSpawnContext {
        config: &child_config,
        cwd,
        child_cwd: &launch_worktree.child_cwd,
        task_session_id: task_registry.session_id(),
        agent_id: &agent_id,
        request: &request,
        child_depth: subagent_depth + 1,
        worktree: launch_worktree.worker.as_ref(),
        permission_response_public_key: &detached_binding.permission_response_public_key,
        child_turn_id: &child_turn_id,
        activity_start_precommitted: true,
    }) {
        Ok((child, process_job)) => {
            if let Err(error) =
                task_registry.adopt_subagent_worker_with_job(&agent_id, child, process_job)
            {
                let worktree = launch_worktree.finish_fresh();
                let mut error = format!("failed to own async subagent worker: {error}");
                append_worktree_outcome(&mut error, worktree.as_ref());
                error =
                    finish_async_launch_failure(&coordinator, &prepared, &parent_activity, error);
                let _ = task_registry.fail(&agent_id, error.clone());
                return async_launch_output(
                    task_registry,
                    &agent_id,
                    tool_types::ToolResult::failed(tool_request, error, None),
                );
            }
            launch_worktree.detach();
        }
        Err(error) => {
            let worktree = launch_worktree.finish_fresh();
            let mut error = format!("failed to start async subagent worker: {error}");
            append_worktree_outcome(&mut error, worktree.as_ref());
            error = finish_async_launch_failure(&coordinator, &prepared, &parent_activity, error);
            let _ = task_registry.fail(&agent_id, error.clone());
            return async_launch_output(
                task_registry,
                &agent_id,
                tool_types::ToolResult::failed(tool_request, error, None),
            );
        }
    }

    let projection = coordinator.projection(&agent_id).ok();
    let output = serde_json::json!({
        "status": "async_launched",
        "agent_id": agent_id,
        "description": request.description,
        "continuation_id": projection.as_ref().map(|projection| projection.continuation_id.to_string()),
        "attempt_id": projection.as_ref().map(|projection| projection.attempt_id.to_string()),
        "checkpoint_id": projection.as_ref().and_then(|projection| projection.checkpoint_id.as_ref().map(ToString::to_string)),
        "resumable": projection.as_ref().is_some_and(|projection| projection.resumable),
        "indeterminate": projection.as_ref().is_some_and(|projection| projection.indeterminate),
    })
    .to_string();
    async_launch_output(
        task_registry,
        &agent_id,
        tool_types::ToolResult::completed(tool_request, output, false),
    )
}

fn async_launch_output(
    task_registry: &TaskRegistry,
    agent_id: &str,
    result: tool_types::ToolResult,
) -> AsyncSubagentLaunchOutput {
    AsyncSubagentLaunchOutput {
        result,
        task: task_registry.summary(agent_id),
    }
}

fn finish_async_launch_failure(
    coordinator: &ChildAgentCoordinator,
    prepared: &PreparedContinuation,
    activity: &ChildAgentActivityEmitter,
    mut error: String,
) -> String {
    let projection = match coordinator.commit_prepared_terminal(
        prepared,
        AgentTerminal::Failed {
            error: error.clone(),
        },
    ) {
        Ok(projection) => Some(projection),
        Err(commit_error) => {
            error.push_str(&format!(
                "\n\nfailed to commit async continuation terminal: {commit_error}"
            ));
            None
        }
    };
    error = append_projection_footer(error, projection.as_ref());
    if let Err(activity_error) = activity.publish_payload(SubagentActivityPayload::Completed {
        status: SurfaceSubagentTerminalStatus::Failed,
        output: None,
        error: Some(DisplayText::new(&error)),
        usage: None,
    }) {
        error.push_str(&format!(
            "\n\nchild activity terminal could not be durably published: {activity_error}"
        ));
    }
    error
}

fn prepare_async_launch_worktree(
    source: Option<&PreparedContinuation>,
    isolation: SubagentIsolation,
    parent_cwd: &Path,
) -> Result<AsyncLaunchWorktree, String> {
    if let Some(source) = source {
        let child_cwd = PathBuf::from(&source.compatibility.effective_cwd);
        if !child_cwd.is_dir() {
            return Err(
                "continuation_incompatible: inherited effective cwd is missing or not a directory"
                    .to_string(),
            );
        }
        let worker = match isolation {
            SubagentIsolation::None => None,
            SubagentIsolation::Worktree => {
                let binding = source.compatibility.worktree.as_ref().ok_or_else(|| {
                    "continuation_incompatible: worktree continuation has no durable binding"
                        .to_string()
                })?;
                Some(AsyncSubagentWorktree {
                    repo_root: PathBuf::from(&binding.repo_root),
                    path: PathBuf::from(&binding.path),
                })
            }
        };
        return Ok(AsyncLaunchWorktree {
            child_cwd,
            worker,
            fresh_guard: None,
        });
    }

    match isolation {
        SubagentIsolation::None => Ok(AsyncLaunchWorktree {
            child_cwd: parent_cwd.to_path_buf(),
            worker: None,
            fresh_guard: None,
        }),
        SubagentIsolation::Worktree => {
            let guard = WorktreeGuard::create(parent_cwd)
                .map_err(|error| format!("failed to create subagent worktree: {error}"))?;
            let child_cwd = guard.path().to_path_buf();
            let worker = Some(AsyncSubagentWorktree {
                repo_root: guard.repo_root().to_path_buf(),
                path: child_cwd.clone(),
            });
            Ok(AsyncLaunchWorktree {
                child_cwd,
                worker,
                fresh_guard: Some(guard),
            })
        }
    }
}

fn wait_for_async_subagent_adoption(
    task_session_id: &str,
    cwd: &Path,
    agent_id: &str,
) -> Result<TaskRegistry, String> {
    wait_for_adoption(
        agent_id,
        || TaskRegistry::attach_for_cwd(task_session_id.to_string(), cwd),
        std::thread::sleep,
    )
}

fn wait_for_adoption(
    agent_id: &str,
    attach: impl FnOnce() -> TaskRegistry,
    mut wait: impl FnMut(Duration),
) -> Result<TaskRegistry, String> {
    let pid = std::process::id();
    let deadline = Instant::now() + Duration::from_secs(5);
    let registry = attach();
    loop {
        let record = registry
            .refresh_task_from_persistence(agent_id)
            .ok()
            .flatten()
            .ok_or_else(|| {
                format!("async subagent task '{agent_id}' disappeared before adoption")
            })?;
        if record.worker_pid == Some(pid) {
            return Ok(registry);
        }
        #[cfg(windows)]
        if record.worker_pid.is_some()
            && ProcessJob::open_named(&crate::tasks::async_worker_job_name(agent_id))
                .and_then(|job| job.contains_process(pid))
                .unwrap_or(false)
        {
            return Ok(registry);
        }
        if matches!(
            record.status,
            orca_core::task_types::TaskStatus::Stopped
                | orca_core::task_types::TaskStatus::Completed
                | orca_core::task_types::TaskStatus::Failed
                | orca_core::task_types::TaskStatus::Blocked
                | orca_core::task_types::TaskStatus::Cancelled
        ) {
            return Err(format!(
                "async subagent task '{agent_id}' became terminal before worker adoption"
            ));
        }
        if Instant::now() >= deadline {
            return Err(format!(
                "async subagent worker was not adopted before the startup deadline"
            ));
        }
        wait(Duration::from_millis(10));
    }
}

fn spawn_async_subagent_worker(
    context: AsyncSubagentWorkerSpawnContext<'_>,
) -> Result<(Child, ProcessJob), String> {
    let AsyncSubagentWorkerSpawnContext {
        config,
        cwd,
        child_cwd,
        task_session_id,
        agent_id,
        request,
        child_depth,
        worktree,
        permission_response_public_key,
        child_turn_id,
        activity_start_precommitted,
    } = context;
    let current_exe = std::env::current_exe().map_err(|error| error.to_string())?;
    // The worker loads its inherited history through the continuation.
    let mut worker_request = request.clone();
    worker_request.fork_prefix_ref = None;
    let request_json = serde_json::to_string(&worker_request).map_err(|error| error.to_string())?;
    let api_key = config.api_key.as_deref();
    let mut worker_args = vec![
        "subagent-worker".to_string(),
        "--cwd".to_string(),
        cwd.to_string_lossy().into_owned(),
        "--child-cwd".to_string(),
        child_cwd.to_string_lossy().into_owned(),
        "--provider".to_string(),
        config.provider.as_str().to_string(),
        "--session-id".to_string(),
        task_session_id.to_string(),
        "--agent-id".to_string(),
        agent_id.to_string(),
        "--subagent-depth".to_string(),
        child_depth.to_string(),
        "--request-json".to_string(),
        request_json,
        "--permission-response-public-key".to_string(),
        base64::engine::general_purpose::STANDARD.encode(permission_response_public_key),
        "--child-turn-id".to_string(),
        child_turn_id.to_string(),
    ];
    if activity_start_precommitted {
        worker_args.push("--activity-start-precommitted".to_string());
    }
    if config.tools.headless_exec {
        worker_args.push("--headless-exec".to_string());
    }
    if let Some(model) = config.model.as_history_value() {
        worker_args.extend(["--model".to_string(), model.to_string()]);
    }
    if api_key.is_some() {
        worker_args.push("--api-key-stdin".to_string());
    }
    if let Some(base_url) = config.base_url.as_deref() {
        worker_args.extend(["--base-url".to_string(), base_url.to_string()]);
    }
    if let Some(worktree) = worktree {
        worker_args.extend([
            "--worktree-repo-root".to_string(),
            worktree.repo_root.to_string_lossy().into_owned(),
            "--worktree-path".to_string(),
            worktree.path.to_string_lossy().into_owned(),
        ]);
    }
    #[cfg(windows)]
    {
        return spawn_async_subagent_worker_via_runner(
            &current_exe,
            worker_args,
            cwd,
            agent_id,
            api_key,
            CapabilitySet::for_approval_mode(config.approval_mode),
        );
    }
    #[cfg(not(windows))]
    {
        let mut command = ProcessCommand::new(current_exe);
        prepare_async_subagent_worker_command(&mut command, agent_id);
        command
            .current_dir(cwd)
            .stdin(if api_key.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .args(&worker_args)
            .env_remove("ORCA_API_KEY")
            .env_remove("DEEPSEEK_API_KEY");
        let broker = ExecutionBroker::with_backend(
            orca_core::capability::EnforcementState::Advisory,
            "subagent-user-trusted",
        );
        let launched = broker
            .launch_user_trusted(
                command,
                format!("subagent:{agent_id}"),
                cwd,
                CapabilitySet::for_approval_mode(config.approval_mode),
            )
            .map_err(|error| match error {
                LaunchError::Spawn(error) => error.to_string(),
                other => format!("{other:?}"),
            })?;
        let (mut child, process_job) = (launched.child, launched.process_job);
        handoff_async_subagent_worker_api_key(&mut child, api_key)?;
        Ok((child, process_job))
    }
}

#[cfg(windows)]
fn spawn_async_subagent_worker_via_runner(
    current_exe: &Path,
    worker_args: Vec<String>,
    cwd: &Path,
    agent_id: &str,
    api_key: Option<&str>,
    capabilities: CapabilitySet,
) -> Result<(Child, ProcessJob), String> {
    let executable_dir = current_exe
        .parent()
        .ok_or_else(|| "orca executable has no installation directory".to_string())?;
    let runner = executable_dir.join("orca-windows-runner.exe");
    if !runner.is_file() {
        return Err(format!(
            "Windows runner is missing beside the installed Orca executable: {}",
            runner.display()
        ));
    }
    let request = WindowsRunnerLaunchRequest {
        version: WINDOWS_RUNNER_PROTOCOL_VERSION,
        program: current_exe.to_string_lossy().into_owned(),
        args: worker_args,
        cwd: cwd.to_string_lossy().into_owned(),
        env: BTreeMap::new(),
        job_name: Some(crate::tasks::async_worker_job_name(agent_id)),
        forward_stdin: api_key.is_some(),
    };
    let mut command = ProcessCommand::new(runner);
    prepare_async_subagent_worker_command(&mut command, agent_id);
    command
        .current_dir(cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .env_remove("ORCA_API_KEY")
        .env_remove("DEEPSEEK_API_KEY");
    let broker = ExecutionBroker::with_backend(
        orca_core::capability::EnforcementState::Advisory,
        "subagent-windows-runner",
    );
    let launched = broker
        .launch_user_trusted_named(
            command,
            format!("subagent:{agent_id}"),
            cwd,
            capabilities,
            &crate::tasks::async_worker_job_name(agent_id),
        )
        .map_err(|error| format!("failed to spawn Windows runner: {error:?}"))?;
    let (mut child, process_job) = (launched.child, launched.process_job);
    let result = child
        .stdin
        .take()
        .ok_or_else(|| "Windows runner did not expose request stdin".to_string())
        .and_then(|mut stdin| {
            serde_json::to_writer(&mut stdin, &request)
                .map_err(|error| format!("failed to encode Windows runner request: {error}"))?;
            stdin
                .write_all(b"\n")
                .map_err(|error| format!("failed to terminate Windows runner request: {error}"))?;
            if let Some(api_key) = api_key {
                stdin.write_all(api_key.as_bytes()).map_err(|error| {
                    format!("failed to hand off async subagent credential: {error}")
                })?;
            }
            Ok(())
        });
    if let Err(error) = result {
        orca_tools::process::kill_child_tree(&mut child);
        let _ = child.wait();
        return Err(error);
    }
    Ok((child, process_job))
}

fn prepare_async_subagent_worker_command(
    command: &mut ProcessCommand,
    #[cfg_attr(windows, allow(unused_variables))] agent_id: &str,
) {
    orca_tools::process::prepare_non_interactive_command(command);
    #[cfg(unix)]
    command.arg0(crate::tasks::subagent_worker_process_name(agent_id));
}

#[cfg(not(windows))]
fn handoff_async_subagent_worker_api_key(
    child: &mut Child,
    api_key: Option<&str>,
) -> Result<(), String> {
    let Some(api_key) = api_key else {
        return Ok(());
    };
    let result = child
        .stdin
        .take()
        .ok_or_else(|| "async subagent worker did not expose credential stdin".to_string())
        .and_then(|mut stdin| {
            stdin
                .write_all(api_key.as_bytes())
                .map_err(|error| format!("failed to hand off async subagent credential: {error}"))
        });
    if result.is_err() {
        orca_tools::process::kill_child_tree(child);
        let _ = child.wait();
    }
    result
}

pub(crate) fn usage_totals_if_non_empty(usage: UsageTotals) -> Option<UsageTotals> {
    if usage.total_tokens() == 0 && usage.cache_tokens == 0 && usage.estimated_cost_usd == 0.0 {
        None
    } else {
        Some(usage)
    }
}

fn finish_async_worker_worktree(
    worktree: Option<AsyncSubagentWorktree>,
    owns_worktree: bool,
) -> Option<crate::worktree::WorktreeOutcome> {
    worktree.and_then(|worktree| {
        if owns_worktree {
            WorktreeGuard::finish_existing(worktree.repo_root, worktree.path).ok()
        } else {
            Some(crate::worktree::WorktreeOutcome {
                path: worktree.path,
                preserved: true,
            })
        }
    })
}

fn commit_async_terminal(
    coordinator: &ChildAgentCoordinator,
    lease: &ContinuationLease,
    shared_revision: Option<&Arc<Mutex<ContinuationRevision>>>,
    terminal: AgentTerminal,
) -> Result<ContinuationProjection, crate::agent_continuation::AgentContinuationError> {
    if let Some(shared_revision) = shared_revision {
        let mut revision = shared_revision.lock().map_err(|_| {
            crate::agent_continuation::AgentContinuationError::Persistence {
                message: "async continuation revision lock is poisoned".to_string(),
            }
        })?;
        let projection =
            commit_continuation_write_with_retry(coordinator, lease, *revision, |revision| {
                coordinator.commit_terminal(lease, revision, terminal.clone())
            })?;
        *revision = projection.revision;
        return Ok(projection);
    }
    let revision = coordinator
        .projection(lease.continuation_id.as_str())?
        .revision;
    commit_continuation_write_with_retry(coordinator, lease, revision, |revision| {
        coordinator.commit_terminal(lease, revision, terminal.clone())
    })
}

fn append_projection_footer(
    mut output: String,
    projection: Option<&ContinuationProjection>,
) -> String {
    if let Some(projection) = projection {
        output.push_str("\n\n");
        output.push_str(&continuation_footer(projection));
    }
    output
}

fn panic_payload_message(payload: Box<dyn std::any::Any + Send>) -> String {
    if let Some(message) = payload.downcast_ref::<&str>() {
        (*message).to_string()
    } else if let Some(message) = payload.downcast_ref::<String>() {
        message.clone()
    } else {
        "unknown panic payload".to_string()
    }
}

pub(crate) fn async_subagent_result_payload(
    output: String,
    task: Option<serde_json::Value>,
) -> String {
    serde_json::json!({
        "output": output,
        "task": task,
    })
    .to_string()
}

/// The text inside a result `async_subagent_result_payload` wrapped for the
/// registry, or the value itself when it is not such a payload.
pub(crate) fn async_subagent_result_text(result: &str) -> String {
    serde_json::from_str::<serde_json::Value>(result)
        .ok()
        .and_then(|payload| payload.get("output")?.as_str().map(str::to_string))
        .unwrap_or_else(|| result.to_string())
}

#[cfg(test)]
mod result_text_tests {
    use super::*;

    #[test]
    fn a_wrapped_result_shows_its_output_and_anything_else_shows_as_is() {
        let wrapped = async_subagent_result_payload(
            "the report".to_string(),
            Some(serde_json::json!({ "status": "completed" })),
        );
        assert_eq!(async_subagent_result_text(&wrapped), "the report");
        assert_eq!(async_subagent_result_text("plain text"), "plain text");
        assert_eq!(async_subagent_result_text("{\"other\":1}"), "{\"other\":1}");
    }
}

#[cfg(test)]
mod adoption_tests {
    use super::*;

    #[test]
    fn one_attachment_observes_adoption_after_multiple_polls() {
        let home = tempfile::tempdir().unwrap();
        let cwd = tempfile::tempdir().unwrap();
        let _home = crate::history::redirect_test_orca_home(home.path());
        let session = "delayed-adoption";
        let parent = TaskRegistry::new_for_cwd(session.into(), cwd.path());
        let task = parent.create_subagent("delayed worker".into(), None);
        let mut opens = 0;
        let mut waits = 0;
        let worker = wait_for_adoption(
            &task.id,
            || {
                opens += 1;
                TaskRegistry::attach_for_cwd(session.into(), cwd.path())
            },
            |_| {
                waits += 1;
                assert!(waits <= 2, "worker did not refresh its cached record");
                if waits == 2 {
                    parent
                        .mark_worker_spawned(&task.id, std::process::id())
                        .unwrap();
                }
            },
        )
        .unwrap();
        assert_eq!(
            worker.get(&task.id).unwrap().worker_pid,
            Some(std::process::id())
        );
        assert_eq!(waits, 2);
        assert_eq!(opens, 1);
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use orca_core::approval_types::{ActionKind, ApprovalMode};
    use orca_core::config::{
        HistoryMode, ModelRuntimeConfig, OutputFormat, ProviderKind, ReasoningEffort, RunConfig,
        ThemeName, ToolConfig, WorkflowConfig,
    };
    use orca_core::model::ModelSelection;
    use orca_core::subagent_config::SubagentConfig;
    use orca_core::tool_types::{ToolName, ToolRequest, ToolStatus};
    use orca_platform::fs::ExclusiveFileLock;
    use std::thread;
    use std::time::{Duration, Instant};

    #[test]
    fn a_worker_that_finds_damaged_history_leaves_the_child_resumable() {
        use crate::child_agent_types::ChildAgentCheckpointObservation;
        use crate::runtime_surface::{
            Sha256Digest, SurfaceGenerationId, SurfaceOperationId, SurfaceThreadId,
            ThreadOwnerEpoch,
        };
        use orca_core::conversation::{Conversation, ProviderForkPrefix};
        use orca_core::task_types::TaskStatus;

        let home = tempfile::tempdir().unwrap();
        let cwd = tempfile::tempdir().unwrap();
        let _home = crate::history::redirect_test_orca_home(home.path());
        let session = uuid::Uuid::now_v7();
        let registry = TaskRegistry::new_for_cwd(session.to_string(), cwd.path());
        let coordinator = ChildAgentCoordinator::new(registry.clone()).unwrap();
        let store = registry.continuation_store().unwrap();
        let prefix = ProviderForkPrefix {
            model: orca_core::model::PRO_MODEL.into(),
            endpoint: "https://api.deepseek.com".into(),
            reasoning_effort: ReasoningEffort::High,
            messages: vec![r#"{"role":"user","content":"Earlier parent evidence"}"#.into()],
            tools: vec![],
            estimated_tokens: 10,
            system_messages: vec![],
            redacted: false,
        };
        let digest = store.store_fork_prefix(prefix.clone()).unwrap();
        let initial_task = registry.create_subagent("Inspect".into(), Some("general".into()));
        let child = coordinator
            .create_with_fork(
                CreateContinuationInput {
                    continuation_id: None,
                    parent_task_id: None,
                    task_id: initial_task.id,
                    prompt_id: AgentPromptId::new(),
                    compatibility: ContinuationCompatibility {
                        subagent_type: "general".into(),
                        frozen_agent: None,
                        model: Some(prefix.model.clone()),
                        isolation: SubagentIsolation::None,
                        effective_cwd: cwd.path().display().to_string(),
                        worktree: None,
                        compatibility_hash: Sha256Digest::new([5; 32]),
                    },
                },
                Some(digest),
            )
            .unwrap();
        let lease = coordinator.acquire(&child).unwrap();
        let (observer, revision) =
            build_checkpoint_observer(coordinator.clone(), lease.clone(), &child);
        let mut conversation = Conversation::new();
        conversation.add_user("Inspect the evidence.".into());
        conversation.add_assistant(Some("Initial report.".into()), None, vec![]);
        observer
            .checkpoint(ChildAgentCheckpointObservation {
                conversation: &conversation,
                turn: 1,
                usage: Default::default(),
                last_tool_boundary: None,
            })
            .unwrap();
        coordinator
            .commit_terminal(
                &lease,
                *revision.lock().unwrap(),
                AgentTerminal::Completed { result: None },
            )
            .unwrap();

        let resume = || {
            let task = registry.create_subagent("Continue".into(), Some("general".into()));
            coordinator.prepare_resume(ResumeContinuationInput {
                selector: child.continuation_id.to_string(),
                parent_task_id: None,
                task_id: task.id,
                prompt_id: AgentPromptId::new(),
                compatibility: child.compatibility.clone(),
            })
        };
        let prepared = resume().unwrap();
        let task_id = &prepared.latest_task_id;
        let binding = registry
            .register_detached_subagent_binding(
                task_id,
                task_id,
                prepared.attempt_id.clone(),
                TaskRevision::try_new(1).unwrap(),
                Some(SurfaceOperationFence {
                    thread_id: SurfaceThreadId::try_from_bytes(*session.as_bytes()).unwrap(),
                    thread_owner_epoch: ThreadOwnerEpoch::new(1),
                    operation_id: SurfaceOperationId::try_from_bytes(
                        *uuid::Uuid::now_v7().as_bytes(),
                    )
                    .unwrap(),
                    generation_id: SurfaceGenerationId::new(1),
                }),
            )
            .unwrap();
        registry
            .mark_worker_spawned(task_id, std::process::id())
            .unwrap();
        let prefix_dir = home
            .path()
            .join("task-sessions")
            .join(session.to_string())
            .join("fork-prefixes");
        let mut entries = std::fs::read_dir(prefix_dir).unwrap();
        std::fs::remove_file(entries.next().unwrap().unwrap().path()).unwrap();
        assert!(entries.next().is_none());

        let request = subagent::create_subagent_request(&ToolRequest {
            id: "resume-damaged-fork".into(),
            name: ToolName::Subagent,
            action: ActionKind::Agent,
            target: None,
            raw_arguments: Some(
                serde_json::json!({"resume_from": child.continuation_id}).to_string(),
            ),
        });
        let code = run_async_subagent_worker_with_executor(AsyncSubagentWorkerContext {
            input: AsyncSubagentWorkerInput {
                config: async_test_config(cwd.path().to_path_buf()),
                cwd: cwd.path().to_path_buf(),
                child_cwd: cwd.path().to_path_buf(),
                task_session_id: session.to_string(),
                agent_id: task_id.clone(),
                request,
                child_depth: 1,
                worktree: None,
                permission_response_public_key: binding.permission_response_public_key,
                child_turn_id: TurnId::new(),
                activity_start_precommitted: true,
            },
            child_executor: |_, _, _, _| panic!("child ran without its saved history"),
        });
        assert_eq!(code, 1);
        let task = registry.settled_subagent_record(task_id).unwrap().unwrap();
        assert_eq!(task.status, TaskStatus::Failed);
        assert!(
            task.error
                .unwrap()
                .contains("referenced fork prefix is missing")
        );
        assert_eq!(store.store_fork_prefix(prefix).unwrap(), digest);

        let retried = resume().expect("the repaired fork can be resumed");
        assert_ne!(retried.attempt_id, prepared.attempt_id);
        assert_eq!(retried.checkpoint, prepared.checkpoint);
        assert_eq!(retried.fork_prefix, prepared.fork_prefix);
        coordinator.acquire(&retried).unwrap();
    }

    #[test]
    fn custom_agent_detached_worker_process_entry() {
        let Some(fixture) = std::env::var_os("ORCA_CUSTOM_AGENT_WORKER_FIXTURE") else {
            return;
        };
        let data: serde_json::Value =
            serde_json::from_slice(&std::fs::read(fixture).unwrap()).unwrap();
        let cwd = PathBuf::from(data["cwd"].as_str().unwrap());
        let request = serde_json::from_value(data["request"].clone()).unwrap();
        let key: [u8; 32] = serde_json::from_value(data["key"].clone()).unwrap();
        let code = run_async_subagent_worker_with_executor(AsyncSubagentWorkerContext {
            input: AsyncSubagentWorkerInput {
                config: async_test_config(cwd.clone()),
                cwd: cwd.clone(),
                child_cwd: cwd,
                task_session_id: data["session"].as_str().unwrap().to_string(),
                agent_id: data["task"].as_str().unwrap().to_string(),
                request,
                child_depth: 1,
                worktree: None,
                permission_response_public_key: key,
                child_turn_id: TurnId::new(),
                activity_start_precommitted: false,
            },
            child_executor: inspect_frozen_worker,
        });
        assert_eq!(code, 0, "detached worker failed");
    }

    fn inspect_frozen_worker(
        config: &RunConfig,
        request: &ChildAgentRequest,
        runtime: &mut ChildAgentRuntime<'_, io::Sink>,
        _cost: &mut crate::cost::CostTracker,
    ) -> io::Result<crate::agent_child::ChildAgentResult> {
        let definition = config.subagents.effective_definition.as_ref().unwrap();
        assert!(
            definition
                .system_prompt
                .ends_with("Frozen worker instructions.")
        );
        assert!(definition.system_prompt.contains("## General Role"));
        assert_eq!(
            request.allowed_tools.as_ref().unwrap(),
            &vec!["read_file".to_string()]
        );
        assert_eq!(config.model.as_deref(), Some("deepseek-flash"));
        let mut setup = crate::child_agent_loop_setup::try_prepare_child_agent_loop(
            config,
            request,
            runtime.cwd,
            runtime.instructions,
            runtime.memory,
        )
        .unwrap();
        assert!(matches!(&setup.conversation.messages[0],
            orca_core::conversation::Message::System { content, .. }
                if content.contains("Frozen worker instructions.")));
        setup
            .conversation
            .add_assistant(Some("worker checkpoint".into()), None, Vec::new());
        runtime
            .checkpoint_observer
            .unwrap()
            .checkpoint(crate::child_agent_types::ChildAgentCheckpointObservation {
                conversation: &setup.conversation,
                turn: 1,
                usage: Default::default(),
                last_tool_boundary: None,
            })
            .unwrap();
        Ok(crate::agent_child::ChildAgentResult {
            status: RunStatus::Success,
            final_message: Some("worker checkpoint".into()),
            error: None,
            budget_usage: None,
        })
    }

    #[test]
    fn custom_agent_detached_process_uses_persisted_definition_after_file_deletion() {
        let home = tempfile::tempdir().unwrap();
        let cwd = tempfile::tempdir().unwrap();
        let _home = crate::history::redirect_test_orca_home(home.path());
        std::fs::create_dir(home.path().join("agents")).unwrap();
        let definition_path = home.path().join("agents/audit.md");
        std::fs::write(&definition_path, "---\nname: audit\ndescription: Inspect files\ntools: [read_file]\nmodel: deepseek-flash\n---\nFrozen worker instructions.\n").unwrap();
        let config = async_test_config(cwd.path().to_path_buf());
        let mut request = subagent::create_subagent_request(&ToolRequest {
            id: "custom-async".into(), name: ToolName::Subagent, action: ActionKind::Agent,
            target: None, raw_arguments: Some(serde_json::json!({
                "description": "Inspect", "prompt": "Inspect files", "subagent_type": "audit", "mode": "async"
            }).to_string()),
        });
        subagent::freeze_agent_request(
            None,
            &config,
            cwd.path(),
            &orca_mcp::McpRegistry::default(),
            &mut request,
        )
        .unwrap();
        let session = format!("custom-detached-{}", uuid::Uuid::now_v7());
        let registry = TaskRegistry::new_for_cwd(session.clone(), cwd.path());
        assert!(!registry.is_process_local());
        let task = registry.create_subagent("Inspect".into(), Some("audit".into()));
        let coordinator = ChildAgentCoordinator::new(registry.clone()).unwrap();
        let frozen = request.frozen_agent.clone().unwrap();
        let effective_cwd = cwd.path().display().to_string();
        let compatibility_hash = compute_continuation_compatibility_hash(
            &request.subagent_type,
            request.model.as_deref(),
            request.isolation,
            &effective_cwd,
            None,
            &frozen.delegation,
            &orca_mcp::McpRegistry::default(),
            &[],
            Some(&frozen),
        )
        .unwrap();
        let prepared = coordinator
            .create(CreateContinuationInput {
                continuation_id: None,
                parent_task_id: None,
                task_id: task.id.clone(),
                prompt_id: AgentPromptId::new(),
                compatibility: ContinuationCompatibility {
                    subagent_type: "audit".into(),
                    frozen_agent: Some(frozen),
                    model: request.model.clone(),
                    isolation: SubagentIsolation::None,
                    effective_cwd,
                    worktree: None,
                    compatibility_hash,
                },
            })
            .unwrap();
        let binding = registry
            .register_detached_subagent_binding(
                &task.id,
                &task.id,
                prepared.attempt_id,
                TaskRevision::try_new(1).unwrap(),
                Some(crate::runtime_surface::SurfaceOperationFence {
                    thread_id: crate::runtime_surface::SurfaceThreadId::try_from_bytes(
                        *uuid::Uuid::now_v7().as_bytes(),
                    )
                    .unwrap(),
                    thread_owner_epoch: crate::runtime_surface::ThreadOwnerEpoch::new(1),
                    operation_id: crate::runtime_surface::SurfaceOperationId::try_from_bytes(
                        *uuid::Uuid::now_v7().as_bytes(),
                    )
                    .unwrap(),
                    generation_id: crate::runtime_surface::SurfaceGenerationId::new(1),
                }),
            )
            .unwrap();
        let fixture = home.path().join("worker-fixture.json");
        std::fs::write(&fixture, serde_json::to_vec(&serde_json::json!({
            "cwd": cwd.path(), "request": request, "key": binding.permission_response_public_key,
            "session": session, "task": task.id,
        })).unwrap()).unwrap();
        std::fs::remove_file(definition_path).unwrap();
        registry.mark_worker_spawned(&task.id, 0).unwrap();
        let child = ProcessCommand::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "subagent_async_worker::tests::custom_agent_detached_worker_process_entry",
                "--nocapture",
            ])
            .env("ORCA_HOME", home.path())
            .env("ORCA_CUSTOM_AGENT_WORKER_FIXTURE", &fixture)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        registry.mark_worker_spawned(&task.id, child.id()).unwrap();
        let output = child.wait_with_output().unwrap();
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        let restored = coordinator.prepared(&task.id).unwrap();
        assert_eq!(
            restored.compatibility.frozen_agent,
            prepared.compatibility.frozen_agent
        );
        assert!(restored.checkpoint.is_some());
        assert!(matches!(
            restored.terminal,
            Some(AgentTerminal::Completed { .. })
        ));
    }

    static CHILD_PARKED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

    /// Parks like a child waiting on a slow provider, until its run is
    /// cancelled or a safety limit passes.
    fn park_until_cancelled(
        _config: &RunConfig,
        _request: &ChildAgentRequest,
        runtime: &mut ChildAgentRuntime<'_, io::Sink>,
        _cost: &mut crate::cost::CostTracker,
    ) -> io::Result<crate::agent_child::ChildAgentResult> {
        CHILD_PARKED.store(true, std::sync::atomic::Ordering::SeqCst);
        let deadline = Instant::now() + Duration::from_secs(20);
        while !runtime.cancel.is_cancelled() {
            if Instant::now() > deadline {
                return Err(io::Error::other("the parked child was never cancelled"));
            }
            thread::sleep(Duration::from_millis(10));
        }
        Ok(crate::agent_child::ChildAgentResult {
            status: RunStatus::Cancelled,
            final_message: None,
            error: None,
            budget_usage: None,
        })
    }

    /// A detached async subagent's request, task and continuation, as the
    /// parent prepares them before spawning the worker.
    struct PreparedDetachedSubagent {
        request: subagent::SubagentRequest,
        session: String,
        registry: TaskRegistry,
        task_id: String,
        coordinator: ChildAgentCoordinator,
        prepared: crate::agent_continuation::PreparedContinuation,
    }

    fn prepare_detached_subagent(cwd: &Path, description: &str) -> PreparedDetachedSubagent {
        let config = async_test_config(cwd.to_path_buf());
        let mut request = subagent::create_subagent_request(&ToolRequest {
            id: "parked-async".into(),
            name: ToolName::Subagent,
            action: ActionKind::Agent,
            target: None,
            raw_arguments: Some(
                serde_json::json!({
                    "description": description, "prompt": "Wait for the provider", "mode": "async"
                })
                .to_string(),
            ),
        });
        subagent::freeze_agent_request(
            None,
            &config,
            cwd,
            &orca_mcp::McpRegistry::default(),
            &mut request,
        )
        .unwrap();
        let session = format!("parked-detached-{}", uuid::Uuid::now_v7());
        let registry = TaskRegistry::new_for_cwd(session.clone(), cwd);
        let task = registry.create_subagent(description.into(), None);
        let coordinator = ChildAgentCoordinator::new(registry.clone()).unwrap();
        let effective_cwd = cwd.display().to_string();
        let compatibility_hash = compute_continuation_compatibility_hash(
            &request.subagent_type,
            request.model.as_deref(),
            request.isolation,
            &effective_cwd,
            None,
            &request
                .frozen_agent
                .as_ref()
                .map(|frozen| frozen.delegation.clone())
                .unwrap_or_default(),
            &orca_mcp::McpRegistry::default(),
            &[],
            request.frozen_agent.as_ref(),
        )
        .unwrap();
        let prepared = coordinator
            .create(CreateContinuationInput {
                continuation_id: None,
                parent_task_id: None,
                task_id: task.id.clone(),
                prompt_id: AgentPromptId::new(),
                compatibility: ContinuationCompatibility {
                    subagent_type: request.subagent_type.identifier().to_string(),
                    frozen_agent: request.frozen_agent.clone(),
                    model: request.model.clone(),
                    isolation: SubagentIsolation::None,
                    effective_cwd,
                    worktree: None,
                    compatibility_hash,
                },
            })
            .unwrap();
        PreparedDetachedSubagent {
            request,
            session,
            registry,
            task_id: task.id,
            coordinator,
            prepared,
        }
    }

    fn find_dir_named(root: &Path, name: &str) -> Option<PathBuf> {
        for entry in std::fs::read_dir(root).ok()?.flatten() {
            let path = entry.path();
            if !path.is_dir() {
                continue;
            }
            if path.file_name().is_some_and(|file_name| file_name == name) {
                return Some(path);
            }
            if let Some(found) = find_dir_named(&path, name) {
                return Some(found);
            }
        }
        None
    }

    #[test]
    fn a_heartbeat_recovers_after_a_projection_write_fails() {
        let home = tempfile::tempdir().unwrap();
        let cwd = tempfile::tempdir().unwrap();
        let _home = crate::history::redirect_test_orca_home(home.path());
        let PreparedDetachedSubagent {
            session,
            registry,
            task_id,
            coordinator,
            prepared,
            ..
        } = prepare_detached_subagent(cwd.path(), "Renew after storage recovers");
        let lease = coordinator.acquire(&prepared).unwrap();
        let store = registry.continuation_store().unwrap();

        // Make only the task projection unavailable during renewal.
        let tasks = home
            .path()
            .join("task-sessions")
            .join(session)
            .join("tasks.json");
        let parked = tasks.with_file_name("tasks.parked");
        std::fs::rename(&tasks, &parked).unwrap();
        std::fs::create_dir(&tasks).unwrap();
        let failure = coordinator.renew(&lease, lease.revision).unwrap_err();
        std::fs::remove_dir(&tasks).unwrap();
        std::fs::rename(&parked, &tasks).unwrap();
        assert!(matches!(
            failure,
            crate::agent_continuation::AgentContinuationError::Persistence { .. }
        ));
        let committed = store.load_record(&lease.continuation_id).unwrap().unwrap();
        assert_eq!(committed.revision.get(), lease.revision.get() + 1);
        assert_eq!(
            registry
                .continuation_projection(&task_id)
                .unwrap()
                .unwrap()
                .revision,
            lease.revision
        );

        // The failed renewal leaves the heartbeat holding the old revision.
        let revision = Arc::new(Mutex::new(lease.revision));
        let cancel = CancelToken::new();
        let heartbeat = SubagentLeaseHeartbeat::start(
            None,
            coordinator,
            lease.clone(),
            Arc::clone(&revision),
            Some(cancel.clone()),
        );
        let deadline = Instant::now() + Duration::from_secs(5);
        while *revision.lock().unwrap() == lease.revision
            && !cancel.is_cancelled()
            && Instant::now() < deadline
        {
            thread::sleep(Duration::from_millis(5));
        }
        drop(heartbeat);

        assert!(!cancel.is_cancelled(), "a projection failure ended the run");
        let renewed = store.load_record(&lease.continuation_id).unwrap().unwrap();
        assert!(renewed.revision > committed.revision);
        assert_eq!(renewed.revision, *revision.lock().unwrap());
        assert_eq!(renewed.current_attempt.attempt_id, lease.attempt_id);
        assert_eq!(
            renewed.current_attempt.owner_id.as_deref(),
            Some(lease.owner_id.as_str())
        );
        assert_eq!(renewed.current_attempt.lease_epoch, lease.lease_epoch);
        assert!(
            renewed.current_attempt.lease_expires_at_ms
                > committed.current_attempt.lease_expires_at_ms
        );
        assert_eq!(
            registry
                .continuation_projection(&task_id)
                .unwrap()
                .unwrap()
                .revision,
            renewed.revision
        );
    }

    #[test]
    fn a_stale_worker_cannot_renew_a_replacement_lease() {
        use crate::agent_continuation::AgentContinuationError;
        use crate::child_agent_types::ChildAgentCheckpointObservation;
        use orca_core::conversation::Conversation;

        let cwd = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        let _home = crate::history::redirect_test_orca_home(home.path());
        let PreparedDetachedSubagent {
            registry,
            coordinator,
            prepared,
            ..
        } = prepare_detached_subagent(cwd.path(), "Original worker");
        let old_lease = coordinator.acquire(&prepared).unwrap();
        let (observer, revision) =
            build_checkpoint_observer(coordinator.clone(), old_lease.clone(), &prepared);
        let mut conversation = Conversation::new();
        conversation.add_user("Inspect the workspace.".into());
        conversation.add_assistant(Some("Inspection complete.".into()), None, vec![]);
        observer
            .checkpoint(ChildAgentCheckpointObservation {
                conversation: &conversation,
                turn: 1,
                usage: Default::default(),
                last_tool_boundary: None,
            })
            .unwrap();
        coordinator
            .commit_terminal(
                &old_lease,
                *revision.lock().unwrap(),
                AgentTerminal::Completed { result: None },
            )
            .unwrap();

        let replacement =
            ChildAgentCoordinator::with_owner_id(registry.clone(), "replacement-worker".into())
                .unwrap();
        let task = registry.create_subagent("Continue inspection".into(), None);
        let resumed = replacement
            .prepare_resume(ResumeContinuationInput {
                selector: old_lease.continuation_id.to_string(),
                parent_task_id: None,
                task_id: task.id,
                prompt_id: AgentPromptId::new(),
                compatibility: prepared.compatibility,
            })
            .unwrap();
        let new_lease = replacement.acquire(&resumed).unwrap();
        assert_ne!(old_lease.attempt_id, new_lease.attempt_id);
        assert_ne!(old_lease.owner_id, new_lease.owner_id);
        assert!(new_lease.lease_epoch > old_lease.lease_epoch);
        assert!(matches!(
            coordinator.renew(&old_lease, *revision.lock().unwrap()),
            Err(AgentContinuationError::RevisionConflict { .. })
        ));

        let cancel = CancelToken::new();
        let heartbeat = SubagentLeaseHeartbeat::start(
            None,
            coordinator,
            old_lease,
            revision,
            Some(cancel.clone()),
        );
        let deadline = Instant::now() + Duration::from_secs(5);
        while !cancel.is_cancelled() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
        drop(heartbeat);

        let current = registry
            .continuation_store()
            .unwrap()
            .load_record(&new_lease.continuation_id)
            .unwrap()
            .unwrap();
        assert_eq!(
            current.revision, new_lease.revision,
            "the stale worker renewed the replacement lease"
        );
        assert_eq!(
            current.current_attempt.lease_expires_at_ms,
            Some(new_lease.expires_at_ms)
        );
        assert!(cancel.is_cancelled(), "the stale worker kept running");
    }

    #[test]
    fn a_storage_hiccup_while_renewing_the_continuation_lease_keeps_the_run_going() {
        let home = tempfile::tempdir().unwrap();
        let cwd = tempfile::tempdir().unwrap();
        let _home = crate::history::redirect_test_orca_home(home.path());
        let PreparedDetachedSubagent {
            registry,
            task_id,
            coordinator,
            prepared,
            ..
        } = prepare_detached_subagent(cwd.path(), "Beat");
        let task_lease = registry.acquire_task_lease(&task_id).unwrap();
        registry
            .mark_running_with_lease(&task_lease, &task_id)
            .unwrap();
        let continuation_lease = coordinator.acquire(&prepared).unwrap();
        let revision = Arc::new(Mutex::new(continuation_lease.revision));
        let cancel = CancelToken::new();
        let heartbeat = SubagentLeaseHeartbeat::start(
            Some((registry.clone(), task_lease, task_id.clone())),
            coordinator.clone(),
            continuation_lease,
            Arc::clone(&revision),
            Some(cancel.clone()),
        );
        thread::sleep(LEASE_HEARTBEAT_INTERVAL * 2);

        // For a few beats the continuation records' directory is not one, so
        // reading and writing a record fails the way a storage error does.
        let continuations =
            find_dir_named(home.path(), "continuations").expect("the continuation store");
        let parked = continuations.with_file_name("continuations.away");
        let blocker = continuations.with_file_name("continuations.blocker");
        // The store takes this lock before it reads or writes a record.
        let session_lock = continuations.with_file_name("tasks.lock");
        assert!(session_lock.is_file(), "the continuation session lock");
        // Swap the directory and the file by renames, holding the store's
        // session lock across each pair. Between two renames the path is
        // missing, and a renewal that read it then would find the record gone,
        // which ends the run by design; under the lock a renewal sees the
        // directory or the file, never the gap.
        std::fs::write(&blocker, b"not a directory").unwrap();
        {
            let _store_waits = ExclusiveFileLock::acquire(&session_lock).unwrap();
            std::fs::rename(&continuations, &parked).unwrap();
            std::fs::rename(&blocker, &continuations).unwrap();
        }
        thread::sleep(LEASE_HEARTBEAT_INTERVAL * 4);
        {
            let _store_waits = ExclusiveFileLock::acquire(&session_lock).unwrap();
            std::fs::rename(&continuations, &blocker).unwrap();
            std::fs::rename(&parked, &continuations).unwrap();
        }
        let before = revision.lock().unwrap().get();
        let deadline = Instant::now() + Duration::from_secs(10);
        while revision.lock().unwrap().get() == before
            && !cancel.is_cancelled()
            && Instant::now() < deadline
        {
            thread::sleep(Duration::from_millis(20));
        }
        let cancelled = cancel.is_cancelled();
        let after = revision.lock().unwrap().get();
        drop(heartbeat);

        assert!(!cancelled, "a transient storage error ended a healthy run");
        assert!(
            after > before,
            "the lease is renewed again once storage is back: {before} -> {after}"
        );
    }

    #[test]
    fn a_lease_renewal_failure_ends_the_run_only_once_the_lease_may_have_lapsed() {
        let lease = Duration::from_secs(30);
        for (storage_error, since_renewed, ends) in [
            (true, Duration::from_secs(5), false),
            (true, Duration::from_millis(29_999), false),
            (true, Duration::from_secs(30), true),
            (false, Duration::from_secs(1), true),
        ] {
            assert_eq!(
                renewal_failure_ends_run(storage_error, since_renewed, lease),
                ends,
                "{storage_error} after {since_renewed:?}"
            );
        }
    }

    #[test]
    fn a_stop_persisted_by_the_parent_ends_the_detached_run_without_a_kill() {
        let home = tempfile::tempdir().unwrap();
        let cwd = tempfile::tempdir().unwrap();
        let _home = crate::history::redirect_test_orca_home(home.path());
        let PreparedDetachedSubagent {
            request,
            session,
            registry,
            task_id,
            prepared,
            ..
        } = prepare_detached_subagent(cwd.path(), "Park");
        let task = registry.get(&task_id).unwrap();
        let binding = registry
            .register_detached_subagent_binding(
                &task.id,
                &task.id,
                prepared.attempt_id,
                TaskRevision::try_new(1).unwrap(),
                Some(crate::runtime_surface::SurfaceOperationFence {
                    thread_id: crate::runtime_surface::SurfaceThreadId::try_from_bytes(
                        *uuid::Uuid::now_v7().as_bytes(),
                    )
                    .unwrap(),
                    thread_owner_epoch: crate::runtime_surface::ThreadOwnerEpoch::new(1),
                    operation_id: crate::runtime_surface::SurfaceOperationId::try_from_bytes(
                        *uuid::Uuid::now_v7().as_bytes(),
                    )
                    .unwrap(),
                    generation_id: crate::runtime_surface::SurfaceGenerationId::new(1),
                }),
            )
            .unwrap();
        // The worker runs on a thread here, so it adopts the test's own pid.
        // Nothing below kills that pid: the stop is only persisted.
        registry
            .mark_worker_spawned(&task.id, std::process::id())
            .unwrap();
        let worker = {
            let task_id = task.id.clone();
            let cwd = cwd.path().to_path_buf();
            let home = home.path().to_path_buf();
            thread::spawn(move || {
                // The test home is a per-thread override.
                let _home = crate::history::redirect_test_orca_home(&home);
                run_async_subagent_worker_with_executor(AsyncSubagentWorkerContext {
                    input: AsyncSubagentWorkerInput {
                        config: async_test_config(cwd.clone()),
                        cwd: cwd.clone(),
                        child_cwd: cwd,
                        task_session_id: session,
                        agent_id: task_id,
                        request,
                        child_depth: 1,
                        worktree: None,
                        permission_response_public_key: binding.permission_response_public_key,
                        child_turn_id: TurnId::new(),
                        activity_start_precommitted: false,
                    },
                    child_executor: park_until_cancelled,
                })
            })
        };
        // Stop it mid-run, once the child is waiting on its provider.
        let deadline = Instant::now() + Duration::from_secs(10);
        while !CHILD_PARKED.load(std::sync::atomic::Ordering::SeqCst) {
            assert!(
                Instant::now() < deadline && !worker.is_finished(),
                "the worker never reached its child"
            );
            thread::sleep(Duration::from_millis(20));
        }

        let stopped_at = Instant::now();
        registry.signal_stop_tree(&task.id).unwrap();
        while !worker.is_finished() {
            assert!(
                stopped_at.elapsed() < Duration::from_secs(5),
                "the detached run kept going after its stop was persisted"
            );
            thread::sleep(Duration::from_millis(20));
        }
        worker.join().unwrap();
    }

    #[test]
    fn inherited_async_worktree_is_preserved() {
        let outcome = finish_async_worker_worktree(
            Some(AsyncSubagentWorktree {
                repo_root: PathBuf::from("/missing/repo"),
                path: PathBuf::from("/missing/inherited-worktree"),
            }),
            false,
        )
        .expect("worktree outcome");

        assert!(outcome.preserved);
        assert_eq!(outcome.path, PathBuf::from("/missing/inherited-worktree"));
    }

    #[test]
    fn detached_relay_sink_rejects_tampered_activity_before_append() {
        let registry = TaskRegistry::new("relay-sink-validation".to_string());
        let lease = crate::tasks::TaskLease {
            task_id: "missing-task".to_string(),
            owner_id: "worker".to_string(),
            epoch: 1,
            expires_at_ms: i64::MAX,
        };
        let sink = DetachedRelayActivitySink {
            task_registry: registry,
            task_lease: lease,
            task_id: "missing-task".to_string(),
            attempt_id: "attempt".to_string(),
        };
        let mut event = SubagentActivityEvent::new(
            SurfaceTaskId::try_new("missing-task").unwrap(),
            SurfaceSubagentId::try_new("missing-subagent").unwrap(),
            crate::agent_continuation::AgentAttemptId::new(),
            TurnId::new(),
            1,
            SubagentActivityOwner::DetachedTask {
                task_id: SurfaceTaskId::try_new("missing-task").unwrap(),
                task_revision: TaskRevision::try_new(1).unwrap(),
                authority_digest: crate::runtime_surface::Sha256Digest::new([7; 32]),
            },
            SubagentActivityPayload::Started {
                description: DisplayText::new("start"),
                batch_id: "batch-test".to_string(),
                batch_size: 1,
            },
        );
        event.digest = crate::runtime_surface::Sha256Digest::new([0; 32]);

        let error = sink
            .publish(event)
            .expect_err("tampered event must fail closed");
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn process_local_registry_rejects_async_subagent_before_spawn() {
        let cwd = tempfile::tempdir().unwrap();
        let config = async_test_config(cwd.path().to_path_buf());
        let tool_request = ToolRequest {
            id: "ephemeral-async".to_string(),
            name: ToolName::Subagent,
            action: ActionKind::Agent,
            target: Some("inspect later".to_string()),
            raw_arguments: Some(
                serde_json::json!({
                    "description": "inspect later",
                    "prompt": "inspect later",
                    "mode": "async"
                })
                .to_string(),
            ),
        };
        let request = subagent::create_subagent_request(&tool_request);
        let registry = TaskRegistry::new("ephemeral-thread".to_string());

        let output = launch_async_subagent(AsyncSubagentLaunchContext {
            config: &config,
            cwd: cwd.path(),
            tool_request: &tool_request,
            request,
            subagent_depth: 0,
            task_registry: &registry,
            root_task_id: None,
            parent_fence: None,
            activity_ingress: None,
            enforce_admission: false,
        });

        assert_eq!(output.result.status, ToolStatus::Failed);
        assert!(
            output
                .result
                .error
                .as_deref()
                .is_some_and(|error| error.contains("persistent task ownership"))
        );
        assert!(output.task.is_none());
        assert!(registry.list().is_empty());
        assert!(!cwd.path().join(".orca").exists());
    }

    fn async_test_config(cwd: PathBuf) -> RunConfig {
        RunConfig {
            app_version: "test".to_string(),
            prompt: String::new(),
            cwd: Some(cwd),
            output_format: OutputFormat::Jsonl,
            approval_mode: ApprovalMode::Suggest,
            startup_approval_mode: None,
            execution_profile: orca_core::capability::ExecutionProfile::Workspace,
            provider: ProviderKind::Mock,
            verifier: None,
            model: ModelSelection::parse(None).unwrap(),
            model_runtime: ModelRuntimeConfig::default(),
            reasoning_effort: ReasoningEffort::Max,
            api_key: None,
            base_url: None,
            mcp_servers: Vec::new(),
            mcp_credentials_path: None,
            hooks: Vec::new(),
            external_tools: Vec::new(),
            history_mode: HistoryMode::Disabled,
            show_session_picker: false,
            active_permission_profile: None,
            permission_profiles: Default::default(),
            runtime_workspace_roots: None,
            permission_rules: Default::default(),
            additional_working_directories: Vec::new(),
            budget: Default::default(),
            subagents: SubagentConfig::default(),
            computer_use: orca_core::config::ComputerUseConfig::default(),
            alarms: Default::default(),
            tools: ToolConfig::default(),
            workflows: WorkflowConfig::default(),
            theme: ThemeName::Dark,
            vim_mode: false,
            vim_insert_escape: None,
            update_check: false,
            pricing_refresh: false,
            desktop_notifications: false,
            terminal_notifications: false,
            auto_memory: false,
        }
    }

    #[test]
    fn async_subagent_worker_command_hides_key_and_owns_process_group() {
        unsafe extern "C" {
            fn getpgid(pid: i32) -> i32;
        }

        let temp = tempfile::tempdir().unwrap();
        let key_file = temp.path().join("worker-key");
        let sentinel = "orca-secret-sentinel-not-for-argv";
        let agent_id = "task-test-worker";
        let mut command = ProcessCommand::new("sh");
        prepare_async_subagent_worker_command(&mut command, agent_id);
        command
            .env("ORCA_TEST_KEY_FILE", &key_file)
            .stdin(Stdio::piped())
            .arg("-c")
            .arg("cat > \"$ORCA_TEST_KEY_FILE\"; sleep 30");
        let mut child = command.spawn().expect("spawn worker process-group fixture");
        handoff_async_subagent_worker_api_key(&mut child, Some(sentinel))
            .expect("hand off worker credential");
        let pid = child.id() as i32;
        let deadline = Instant::now() + Duration::from_secs(2);
        while std::fs::read_to_string(&key_file).ok().as_deref() != Some(sentinel)
            && Instant::now() < deadline
        {
            thread::sleep(Duration::from_millis(10));
        }
        assert!(
            key_file.exists(),
            "worker did not receive API key through private stdin"
        );

        let pgid = unsafe { getpgid(pid) };
        let pid_text = pid.to_string();
        let command_line = ProcessCommand::new("/bin/ps")
            .args(["-ww", "-p", pid_text.as_str(), "-o", "command="])
            .output()
            .expect("inspect worker command line");

        assert_eq!(
            pgid, pid,
            "async worker must lead an isolated process group"
        );
        let command_line = String::from_utf8_lossy(&command_line.stdout);
        assert!(
            command_line.starts_with(&crate::tasks::subagent_worker_process_name(agent_id)),
            "async worker must expose its persisted identity in argv0"
        );
        assert!(
            !command_line.contains(sentinel),
            "provider API key must not appear in worker argv"
        );
        assert!(
            !command_line.contains("--api-key"),
            "internal worker must not receive an API key argument"
        );
        assert_eq!(
            std::fs::read_to_string(&key_file).unwrap(),
            sentinel,
            "worker must receive the provider API key through its private stdin"
        );
        orca_tools::process::kill_child_tree(&mut child);
        let _ = child.wait();
    }
}
