use std::collections::HashSet;
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::sync::{
    Arc, Mutex, MutexGuard, PoisonError,
    atomic::{AtomicBool, AtomicI32, Ordering},
    mpsc,
};
use std::time::Duration;

use orca_core::cancel::CancelToken;
use orca_core::config::{HistoryMode, OutputFormat, RunConfig};
use orca_core::conversation::Message;
use orca_core::cost_types::UsageTotals;
use orca_core::event_schema::{EventFactory, RunStatus};
use orca_core::event_sink::{EventObserver, EventSink};
use orca_core::subagent_types::SubagentType;
use orca_core::thread_identity::TurnId;
#[cfg(test)]
use orca_core::tool_types;
use orca_mcp::McpElicitationHandler;
#[cfg(test)]
use orca_mcp::McpRegistry;
#[cfg(test)]
use orca_tools;

use crate::agent_common;
use crate::agent_loop::run_agent_loop;
use crate::background_turn::RuntimeTurnContinuation;
#[cfg(test)]
use crate::cost::CostTracker;
use crate::extension::ExtensionData;
#[cfg(test)]
use crate::hooks::HookRunner;
#[cfg(test)]
use crate::instructions::ProjectInstructions;
#[cfg(test)]
use crate::lifecycle::RuntimeTaskKind;
use crate::lifecycle::{
    AgentLoopContext, AgentLoopOutcome, RuntimeApprovalHandler, RuntimePermissionRequestHandler,
    RuntimeSessionLifecycle, RuntimeUserInputHandler, ThreadSteerHandle,
};
use crate::provider_stream::{RuntimeProviderSuspension, RuntimeProviderSuspensionControl};
use crate::runtime_conversation_bootstrap::AgentConversationContext;
use crate::runtime_execution_policy::RuntimeExecutionPolicyHandle;
use crate::runtime_host::{
    HeadlessInteractionCheckpoint, HeadlessOperationHandle, HeadlessSurfaceSession,
    HostedOperationWriter, RuntimeHost, RuntimeHostError, RuntimeThreadHandle,
    RuntimeThreadMutation, RuntimeThreadStartRequest,
};
use crate::runtime_surface::{
    FailureClass as SurfaceFailureClass, OperationTerminal as SurfaceOperationTerminal,
    SurfaceAllowDeny, SurfaceClientInteractionAnswer, SurfaceInteractionRequest,
    SurfaceMcpElicitationDecision, SurfacePermissionClientDecision, SurfaceUserInputDecision,
};
use crate::runtime_surface::{RuntimeProviderResponseIngress, RuntimeWorkflowLifecycleIngress};
use crate::session::{InteractiveSession, InteractiveSessionRuntimeParts};
use crate::tasks::{MainSessionTerminalUpdate, TaskRegistry};
use crate::terminal_service::TerminalService;
use crate::termination_signals::{
    TerminationSignal, TerminationSignalGuard, handle_termination_signals,
};
#[cfg(test)]
use crate::thread::RuntimeThread;
use crate::tool_invocation::AgentToolPolicyContext;
use crate::workflow_execution::{BackgroundWorkflowRun, observe_background_workflows};

const HOSTED_EVENT_RELAY_CAPACITY: usize = 1;
const HOSTED_EVENT_RELAY_POLL: Duration = Duration::from_millis(10);
const DEFAULT_HEADLESS_INTERACTION_TIMEOUT: Duration = Duration::from_secs(30);

pub trait HeadlessInteractionHandler: Send + Sync + 'static {
    fn handle(
        &self,
        checkpoint: &HeadlessInteractionCheckpoint,
    ) -> io::Result<SurfaceClientInteractionAnswer>;
}

impl<F> HeadlessInteractionHandler for F
where
    F: Fn(&HeadlessInteractionCheckpoint) -> io::Result<SurfaceClientInteractionAnswer>
        + Send
        + Sync
        + 'static,
{
    fn handle(
        &self,
        checkpoint: &HeadlessInteractionCheckpoint,
    ) -> io::Result<SurfaceClientInteractionAnswer> {
        self(checkpoint)
    }
}

#[derive(Clone)]
pub struct HeadlessInteractionTransport {
    handler: Arc<dyn HeadlessInteractionHandler>,
    timeout: Duration,
    callback_in_flight: Arc<AtomicBool>,
    callback_unavailable: Arc<AtomicBool>,
}

impl HeadlessInteractionTransport {
    /// Register the typed Headless callback. The runtime passes the complete
    /// request plus exact private selector and accepts only a typed answer.
    pub fn new(handler: impl HeadlessInteractionHandler) -> Self {
        Self {
            handler: Arc::new(handler),
            timeout: DEFAULT_HEADLESS_INTERACTION_TIMEOUT,
            callback_in_flight: Arc::new(AtomicBool::new(false)),
            callback_unavailable: Arc::new(AtomicBool::new(false)),
        }
    }

    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }
}

struct HostedEventRelayWriter {
    tx: mpsc::SyncSender<HostedEventChunk>,
    buffer: Vec<u8>,
    coalesce_jsonl_deltas: bool,
}

struct HostedEventChunk {
    bytes: Vec<u8>,
    ack: mpsc::SyncSender<Result<(), HostedEventRelayError>>,
}

struct PendingHeadlessInteraction {
    checkpoint: HeadlessInteractionCheckpoint,
    answer_rx: mpsc::Receiver<io::Result<SurfaceClientInteractionAnswer>>,
    deadline: std::time::Instant,
}

#[derive(Clone, Debug)]
struct HostedEventRelayError {
    kind: io::ErrorKind,
    message: String,
}

impl HostedEventRelayError {
    fn from_io(error: &io::Error) -> Self {
        Self {
            kind: error.kind(),
            message: error.to_string(),
        }
    }

    fn into_io(self) -> io::Error {
        io::Error::new(self.kind, self.message)
    }
}

impl io::Write for HostedEventRelayWriter {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.buffer.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        if self.buffer.is_empty() {
            return Ok(());
        }
        let (ack_tx, ack_rx) = mpsc::sync_channel(1);
        self.tx
            .send(HostedEventChunk {
                bytes: std::mem::take(&mut self.buffer),
                ack: ack_tx,
            })
            .map_err(|_| {
                io::Error::new(io::ErrorKind::BrokenPipe, "hosted event relay disconnected")
            })?;
        ack_rx
            .recv()
            .map_err(|_| {
                io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    "hosted event relay acknowledgement closed",
                )
            })?
            .map_err(HostedEventRelayError::into_io)
    }
}

impl HostedOperationWriter for HostedEventRelayWriter {
    fn coalesce_jsonl_deltas(&self) -> bool {
        self.coalesce_jsonl_deltas
    }

    fn finish_generation(&mut self, _commit_terminal: bool) -> io::Result<()> {
        self.flush()
    }
}

#[derive(Clone, Copy, Debug)]
pub struct ControllerRunOptions {
    pub wait_for_background_workflows: bool,
}

impl Default for ControllerRunOptions {
    fn default() -> Self {
        Self {
            wait_for_background_workflows: true,
        }
    }
}

impl ControllerRunOptions {
    fn for_run_config(config: &RunConfig) -> Self {
        Self {
            wait_for_background_workflows: config.output_format == OutputFormat::Jsonl
                || !config.budget.to_spec().is_unlimited(),
        }
    }
}

pub struct ThreadTurnExecutor<'a> {
    config: &'a RunConfig,
    session: &'a mut InteractiveSession,
    lifecycle: &'a mut RuntimeSessionLifecycle,
    thread_extensions: Option<Arc<ExtensionData>>,
    turn_extension_id: Option<String>,
}

pub struct ThreadTurnContext<'a> {
    cwd: PathBuf,
    prompt: String,
    memory_start: usize,
    file_write_baseline: std::collections::HashMap<String, u64>,
    workspace_baseline: crate::workspace_observation::Snapshot,
    parts: InteractiveSessionRuntimeParts<'a>,
}

pub struct ThreadTurnExecution<W: io::Write> {
    events: EventFactory,
    sink: EventSink<W>,
    cancel: CancelToken,
    background_workflows: Vec<BackgroundWorkflowRun>,
}

struct ThreadTurnMainSessionTask {
    registry: TaskRegistry,
    id: String,
    usage_before: UsageTotals,
    task_usage_before: UsageTotals,
}

struct PreparedThreadTurn<'a, 'session, W: io::Write> {
    config: &'a RunConfig,
    lifecycle: &'a mut RuntimeSessionLifecycle,
    request: &'a ThreadTurnRequest,
    context: ThreadTurnContext<'session>,
    cancel: &'a CancelToken,
    events: &'a mut EventFactory,
    sink: &'a mut EventSink<W>,
    background_workflows: &'a mut Vec<BackgroundWorkflowRun>,
    thread_extensions: Option<Arc<ExtensionData>>,
    turn_extension_id: Option<String>,
}

struct ThreadTurnCompletion {
    cwd: PathBuf,
    workspace_observation: serde_json::Value,
    memory_start: usize,
    status: RunStatus,
    end_reason: crate::lifecycle::TurnEndReason,
    error: Option<String>,
    usage: UsageTotals,
    main_session_task: Option<ThreadTurnMainSessionTask>,
    background_workflows: RuntimeBackgroundWorkflows,
    /// Typed operation terminal; the authoritative fact when present (budget
    /// stops carry `OperationTerminal::Stopped`).
    terminal: Option<orca_core::budget::OperationTerminal>,
    verification: Option<orca_core::verification::VerificationResult>,
    /// True when at least one successful file write (`edit`/`write_file`)
    /// was recorded during the turn.
    writes_applied: bool,
}

enum PreparedThreadTurnOutcome {
    Completed(ThreadTurnCompletion),
    ProviderSuspended {
        suspension: Box<RuntimeProviderSuspension>,
        background_workflows: RuntimeBackgroundWorkflows,
    },
}

pub enum ThreadTurnOutcome {
    Completed {
        status: RunStatus,
        end_reason: crate::lifecycle::TurnEndReason,
        background_workflows: RuntimeBackgroundWorkflows,
        /// Typed operation terminal; the authoritative fact when present.
        terminal: Option<orca_core::budget::OperationTerminal>,
        verification: Option<orca_core::verification::VerificationResult>,
        /// True when at least one successful file write was recorded.
        writes_applied: bool,
    },
    ProviderSuspended {
        suspension: Box<RuntimeProviderSuspension>,
        background_workflows: RuntimeBackgroundWorkflows,
    },
}

#[derive(Default)]
pub struct RuntimeBackgroundWorkflows(Vec<BackgroundWorkflowRun>);

impl RuntimeBackgroundWorkflows {
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub(crate) fn from_vec(workflows: Vec<BackgroundWorkflowRun>) -> Self {
        Self(workflows)
    }

    pub(crate) fn into_inner(self) -> Vec<BackgroundWorkflowRun> {
        self.0
    }

    fn join_silently(self) {
        for workflow in self.0 {
            workflow.join_silently();
        }
    }
}

#[derive(Clone)]
pub struct ThreadTurnRequest {
    turn_id: TurnId,
    prompt: String,
    images: Vec<orca_core::conversation::ImageInput>,
    prompt_placement: ThreadTurnPromptPlacement,
    tool_mode: ThreadTurnToolMode,
    goal_turn_origin: Option<orca_core::goal_runtime::GoalTurnOrigin>,
    main_session_task_id: Option<String>,
    root_task_id: Option<String>,
    options: ControllerRunOptions,
    emit_session_completed: bool,
    collect_completion_evidence: bool,
    steer_handle: Option<ThreadSteerHandle>,
    execution_policy: Option<RuntimeExecutionPolicyHandle>,
    approval_handler: Option<Arc<dyn RuntimeApprovalHandler + Send + Sync>>,
    permission_handler: Option<Arc<dyn RuntimePermissionRequestHandler + Send + Sync>>,
    user_input_handler: Option<Arc<dyn RuntimeUserInputHandler>>,
    mcp_elicitation_handler: Option<Arc<dyn McpElicitationHandler + Send + Sync>>,
    event_observer: Option<Arc<dyn EventObserver>>,
    continuation: Option<RuntimeTurnContinuation>,
    provider_suspension_control: Option<Arc<dyn RuntimeProviderSuspensionControl>>,
    provider_response_ingress: Option<Arc<dyn RuntimeProviderResponseIngress>>,
    workflow_lifecycle_ingress: Option<Arc<dyn RuntimeWorkflowLifecycleIngress>>,
    defer_cancel_terminal: bool,
    coalesce_jsonl_deltas: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ThreadTurnPromptPlacement {
    BacktrackableUser,
    PinnedUser,
    PinnedSystem,
    ExistingTurn,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ThreadTurnToolMode {
    Standard,
    Headless,
    Goal,
}

impl<'a> ThreadTurnExecutor<'a> {
    pub fn new(
        config: &'a RunConfig,
        session: &'a mut InteractiveSession,
        lifecycle: &'a mut RuntimeSessionLifecycle,
    ) -> Self {
        let thread_extensions = session.runtime_extensions(lifecycle.run_id());
        Self {
            config,
            session,
            lifecycle,
            thread_extensions: Some(thread_extensions),
            turn_extension_id: None,
        }
    }

    pub(crate) fn new_with_thread_extensions(
        config: &'a RunConfig,
        session: &'a mut InteractiveSession,
        lifecycle: &'a mut RuntimeSessionLifecycle,
        thread_extensions: Arc<ExtensionData>,
        turn_extension_id: impl Into<String>,
    ) -> Self {
        Self {
            config,
            session,
            lifecycle,
            thread_extensions: Some(thread_extensions),
            turn_extension_id: Some(turn_extension_id.into()),
        }
    }

    pub fn run<W: io::Write>(&mut self, prompt: &str, writer: W) -> io::Result<RunStatus> {
        self.run_request(&ThreadTurnRequest::new(prompt), writer)
    }

    pub fn run_request<W: io::Write>(
        &mut self,
        request: &ThreadTurnRequest,
        writer: W,
    ) -> io::Result<RunStatus> {
        self.run_request_with_cancel(request, writer, CancelToken::new())
    }

    pub fn run_request_with_cancel<W: io::Write>(
        &mut self,
        request: &ThreadTurnRequest,
        writer: W,
        cancel: CancelToken,
    ) -> io::Result<RunStatus> {
        run_thread_turn_inner(
            self.config,
            self.session,
            self.lifecycle,
            request,
            writer,
            cancel,
            self.thread_extensions.clone(),
            self.turn_extension_id.clone(),
        )
    }

    pub fn run_request_with_event_factory<W: io::Write>(
        &mut self,
        request: &ThreadTurnRequest,
        writer: W,
        events: &mut EventFactory,
    ) -> io::Result<RunStatus> {
        self.run_request_with_event_factory_and_cancel(request, writer, events, CancelToken::new())
    }

    pub fn run_request_with_event_factory_and_cancel<W: io::Write>(
        &mut self,
        request: &ThreadTurnRequest,
        writer: W,
        events: &mut EventFactory,
        cancel: CancelToken,
    ) -> io::Result<RunStatus> {
        run_thread_turn_inner_with_events(
            self.config,
            self.session,
            self.lifecycle,
            request,
            writer,
            cancel,
            Some(events),
            self.thread_extensions.clone(),
            self.turn_extension_id.clone(),
        )
    }

    pub fn run_request_with_event_factory_and_cancel_outcome<W: io::Write>(
        &mut self,
        request: &ThreadTurnRequest,
        writer: W,
        events: &mut EventFactory,
        cancel: CancelToken,
    ) -> io::Result<ThreadTurnOutcome> {
        run_thread_turn_inner_with_events_outcome(
            self.config,
            self.session,
            self.lifecycle,
            request,
            writer,
            cancel,
            Some(events),
            self.thread_extensions.clone(),
            self.turn_extension_id.clone(),
        )
    }
}

impl<'a> ThreadTurnContext<'a> {
    pub fn prepare(
        config: &RunConfig,
        session: &'a mut InteractiveSession,
        request: &ThreadTurnRequest,
    ) -> io::Result<Self> {
        let cwd = config.cwd.clone().unwrap_or(std::env::current_dir()?);
        let prompt = request.prompt().to_string();
        let images = request.images().to_vec();
        if request.prompt_placement() != ThreadTurnPromptPlacement::ExistingTurn {
            session.wait_for_automatic_memory_snapshot();
        }
        let turn_start = session.begin_runtime_turn(
            request.turn_id().as_str(),
            request.prompt_placement() == ThreadTurnPromptPlacement::ExistingTurn,
            &cwd,
            request.collects_completion_evidence() && config.output_format == OutputFormat::Jsonl,
        )?;
        let mut parts = session.runtime_parts();
        if let Some(writer) = parts.writer.as_deref_mut() {
            writer.enter_turn(request.turn_id().clone());
        }
        parts
            .conversation
            .replace_mode_context(agent_common::mode_context(config.approval_mode));
        crate::memory::refresh_project_memory_context(
            parts.conversation,
            &cwd,
            &prompt,
            config.auto_memory && !matches!(config.history_mode, HistoryMode::Disabled),
            request.prompt_placement() == ThreadTurnPromptPlacement::ExistingTurn,
        );
        crate::skill_context::refresh_catalog(parts.conversation, &cwd);
        if request.prompt_placement() != ThreadTurnPromptPlacement::ExistingTurn {
            parts.conversation.replace_skill_context(None);
            if let Some(note) =
                agent_common::plan_mode_switch_note(parts.conversation, config.approval_mode)
            {
                let note = Message::pinned_system(note);
                if let Some(writer) = parts.writer.as_deref_mut() {
                    writer.append_message(&note)?;
                }
                parts.conversation.messages.push(note);
            }
            let message = match request.prompt_placement() {
                ThreadTurnPromptPlacement::BacktrackableUser => {
                    Message::user_with_images(prompt.clone(), images)
                }
                ThreadTurnPromptPlacement::PinnedUser => {
                    Message::pinned_user_with_images(prompt.clone(), images)
                }
                ThreadTurnPromptPlacement::PinnedSystem => Message::pinned_system(prompt.clone()),
                ThreadTurnPromptPlacement::ExistingTurn => unreachable!(),
            };
            if let Some(writer) = parts.writer.as_deref_mut() {
                writer.append_message(&message)?;
            }
            parts.conversation.messages.push(message);
            crate::skill_context::append_mentions(
                parts.conversation,
                parts.writer.as_deref_mut(),
                &cwd,
                &prompt,
            )?;
        }

        Ok(Self {
            cwd,
            prompt,
            memory_start: turn_start.message_index,
            file_write_baseline: turn_start.file_write_baseline,
            workspace_baseline: turn_start.workspace_baseline,
            parts,
        })
    }

    pub fn cwd(&self) -> &Path {
        &self.cwd
    }

    pub fn prompt(&self) -> &str {
        &self.prompt
    }
}

impl<W: io::Write> ThreadTurnExecution<W> {
    pub fn new(
        lifecycle: &RuntimeSessionLifecycle,
        writer: W,
        output_format: OutputFormat,
    ) -> Self {
        Self::new_with_cancel(lifecycle, writer, output_format, CancelToken::new())
    }

    pub fn new_with_cancel(
        lifecycle: &RuntimeSessionLifecycle,
        writer: W,
        output_format: OutputFormat,
        cancel: CancelToken,
    ) -> Self {
        Self::new_with_cancel_and_observer(lifecycle, writer, output_format, cancel, None)
    }

    fn new_with_cancel_and_observer(
        lifecycle: &RuntimeSessionLifecycle,
        writer: W,
        output_format: OutputFormat,
        cancel: CancelToken,
        event_observer: Option<Arc<dyn EventObserver>>,
    ) -> Self {
        Self::new_with_events(
            EventFactory::new(lifecycle.run_id().to_string()),
            writer,
            output_format,
            cancel,
            event_observer,
        )
    }

    fn new_with_events(
        events: EventFactory,
        writer: W,
        output_format: OutputFormat,
        cancel: CancelToken,
        event_observer: Option<Arc<dyn EventObserver>>,
    ) -> Self {
        Self {
            events,
            sink: EventSink::new(writer, output_format).with_optional_observer(event_observer),
            cancel,
            background_workflows: Vec::new(),
        }
    }

    pub fn run_id(&self) -> &str {
        self.events.run_id()
    }

    pub fn background_workflow_count(&self) -> usize {
        self.background_workflows.len()
    }
}

impl ThreadTurnMainSessionTask {
    fn from_request(
        request: &ThreadTurnRequest,
        registry: &TaskRegistry,
        usage_before: UsageTotals,
    ) -> Option<Self> {
        request.main_session_task_id().map(|id| Self {
            registry: registry.clone(),
            id: id.to_string(),
            usage_before,
            task_usage_before: registry
                .get(id)
                .and_then(|task| task.usage)
                .unwrap_or_default(),
        })
    }

    fn emit_current<W: io::Write>(
        &self,
        events: &mut EventFactory,
        sink: &mut EventSink<W>,
    ) -> io::Result<()> {
        let task = self
            .registry
            .list()
            .into_iter()
            .find(|task| task.id == self.id)
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::NotFound,
                    format!("main-session task '{}' not found", self.id),
                )
            })?;
        sink.emit(events.task_status_updated(&task))
    }

    fn emit_all<W: io::Write>(
        &self,
        events: &mut EventFactory,
        sink: &mut EventSink<W>,
    ) -> io::Result<()> {
        sink.emit(events.workflow_tasks_updated(&self.registry.list()))
    }

    fn finish(&self, status: RunStatus, error: Option<&str>, usage: UsageTotals) -> io::Result<()> {
        let usage = add_task_usage(
            self.task_usage_before,
            task_usage_delta(self.usage_before, usage),
        );
        let result = match status {
            RunStatus::Success => self
                .registry
                .apply_main_session_terminal_update(
                    &self.id,
                    MainSessionTerminalUpdate::Completed {
                        result: status.as_str().to_string(),
                    },
                    Some(usage),
                )
                .map(|_| ()),
            RunStatus::Cancelled => {
                self.registry
                    .stop_with_usage(&self.id, status.as_str().to_string(), Some(usage))
            }
            RunStatus::Failed
            | RunStatus::ApprovalRequired
            | RunStatus::VerificationFailed
            | RunStatus::Blocked { .. } => self
                .registry
                .apply_main_session_terminal_update(
                    &self.id,
                    MainSessionTerminalUpdate::Failed {
                        error: error.unwrap_or(status.as_str()).to_string(),
                    },
                    Some(usage),
                )
                .map(|_| ()),
        };
        result.map_err(io::Error::other)
    }

    fn finish_and_emit<W: io::Write>(
        &self,
        status: RunStatus,
        error: Option<&str>,
        usage: UsageTotals,
        events: &mut EventFactory,
        sink: &mut EventSink<W>,
    ) -> io::Result<()> {
        self.finish(status, error, usage)?;
        self.emit_current(events, sink)
    }
}

fn task_usage_delta(before: UsageTotals, after: UsageTotals) -> UsageTotals {
    after.minus(before)
}

fn add_task_usage(base: UsageTotals, delta: UsageTotals) -> UsageTotals {
    base.plus(delta)
}

impl<'a, 'session, W: io::Write> PreparedThreadTurn<'a, 'session, W> {
    fn execute(self) -> io::Result<PreparedThreadTurnOutcome> {
        let Self {
            config,
            lifecycle,
            request,
            context,
            cancel,
            events,
            sink,
            background_workflows,
            thread_extensions,
            turn_extension_id,
        } = self;
        let ThreadTurnContext {
            cwd,
            prompt,
            memory_start,
            file_write_baseline,
            workspace_baseline,
            parts,
        } = context;
        let main_session_task = ThreadTurnMainSessionTask::from_request(
            request,
            parts.task_registry,
            parts.cost_tracker.totals(),
        );
        if let Some(task) = main_session_task.as_ref()
            && let Err(error) = task.emit_current(events, sink)
        {
            task.finish(
                RunStatus::Failed,
                Some(&error.to_string()),
                parts.cost_tracker.totals(),
            )?;
            return Err(error);
        }

        let agent_policy = thread_extensions
            .as_ref()
            .and_then(|extensions| extensions.get::<crate::agent_controller::AgentThreadPolicy>());
        let default_subagent_type = SubagentType::General;
        let subagent_type = agent_policy
            .as_ref()
            .map(|policy| &policy.subagent_type)
            .unwrap_or(&default_subagent_type);
        let subagent_depth = agent_policy.as_ref().map_or(0, |policy| policy.depth);
        let role_tools = agent_policy
            .as_ref()
            .map(|policy| crate::child_agent_entrypoints::role_tool_ceiling(&policy.subagent_type));
        let role_label = format!("role '{}' tool policy", subagent_type.identifier());
        let tool_policy = request
            .tool_mode()
            .policy()
            .replace_allowed_tools(role_tools.as_deref(), &role_label)
            .with_delegation(
                config
                    .subagents
                    .delegation
                    .for_child(subagent_depth, config.subagents.max_depth),
            );
        let agent_usage_before = parts.cost_tracker.totals();
        let mut agent_admission = agent_policy
            .as_ref()
            .map(|policy| {
                crate::agent_controller::AgentTurnAdmission::acquire(
                    policy,
                    parts.task_registry,
                    config.subagents.limits,
                    &prompt,
                    request.root_task_id(),
                    cancel,
                )
            })
            .transpose()?;
        let loop_context =
            AgentLoopContext::new(&cwd, &prompt, subagent_depth, true, subagent_type)
                .with_turn_id(request.turn_id().clone())
                .with_task_id(
                    agent_admission
                        .as_ref()
                        .map(|admission| admission.task_id.as_str()),
                )
                .with_deferred_cancel_terminal(request.defer_cancel_terminal())
                .with_root_task_id(request.root_task_id())
                .with_services(
                    parts.instructions,
                    parts.memory,
                    parts.mcp_registry,
                    parts.hooks,
                );
        let loop_context = if let (Some(thread_extensions), Some(turn_extension_id)) =
            (thread_extensions, turn_extension_id)
        {
            loop_context.with_runtime_thread_extensions(
                parts.cost_tracker,
                cancel,
                parts.task_registry,
                thread_extensions,
                turn_extension_id,
            )
        } else {
            loop_context.with_runtime(parts.cost_tracker, cancel, parts.task_registry)
        };
        let loop_context = if let Some(continuation) = request.continuation().cloned() {
            loop_context.with_turn_continuation(continuation)
        } else {
            loop_context
        }
        .with_owned_permission_handler(request.permission_handler_arc())
        .with_execution_policy(request.execution_policy())
        .with_provider_suspension_control(request.provider_suspension_control())
        .with_provider_response_ingress(request.provider_response_ingress())
        .with_workflow_lifecycle_ingress(request.workflow_lifecycle_ingress())
        .with_wait_for_background_workflows(request.options().wait_for_background_workflows);
        let turn_result = (|| -> io::Result<AgentLoopOutcome> {
            run_agent_loop(
                config,
                loop_context
                    .with_execution(background_workflows, None, Some(lifecycle))
                    .with_steer_handle(request.steer_handle())
                    .with_approval_handler(request.approval_handler())
                    .with_permission_handler(request.permission_handler())
                    .with_user_input_handler(request.user_input_handler())
                    .with_mcp_elicitation_handler(request.mcp_elicitation_handler()),
                events,
                sink,
                AgentConversationContext::borrowed(
                    parts.conversation,
                    parts.writer,
                    parts.recorded,
                ),
                tool_policy,
            )
        })();
        let usage = parts.cost_tracker.totals();
        let result = match turn_result {
            Ok(AgentLoopOutcome::ProviderSuspended(suspension)) => {
                if let Some(admission) = agent_admission.as_mut() {
                    admission.suspend();
                }
                return Ok(PreparedThreadTurnOutcome::ProviderSuspended {
                    suspension: Box::new(suspension),
                    background_workflows: RuntimeBackgroundWorkflows::from_vec(std::mem::take(
                        background_workflows,
                    )),
                });
            }
            Ok(AgentLoopOutcome::Completed(result)) => result,
            Err(error) => {
                if let Some(task) = main_session_task.as_ref() {
                    task.finish_and_emit(
                        RunStatus::Failed,
                        Some(&error.to_string()),
                        usage,
                        events,
                        sink,
                    )?;
                }
                return Err(error);
            }
        };
        if let Some(admission) = agent_admission.as_mut() {
            admission.finish(&result, task_usage_delta(agent_usage_before, usage))?;
        }
        let completion =
            (|| -> io::Result<(
                RunStatus,
                crate::lifecycle::TurnEndReason,
                Option<String>,
                Option<orca_core::verification::VerificationResult>,
            )> {
                let status = result.status.clone();
                let mut end_reason = result.reason;
                lifecycle.finish_task(status.clone());
                if request.options().wait_for_background_workflows {
                    observe_background_workflows(
                        true,
                        events,
                        sink,
                        background_workflows,
                        parts.task_registry,
                        cancel,
                        request.workflow_lifecycle_ingress(),
                    )?;
                }
                let (status, verification) =
                    run_verifier_if_needed(status, config.verifier.as_deref(), events, sink)?;
                if status != result.status {
                    // Verifier (or another post-loop step) changed the terminal
                    // status; the original end reason no longer describes it.
                    end_reason = crate::lifecycle::TurnEndReason::Unclassified;
                }
                Ok((status, end_reason, result.error, verification))
            })();
        let (status, end_reason, error, verification) = match completion {
            Ok(completion) => completion,
            Err(error) => {
                if let Some(task) = main_session_task.as_ref() {
                    task.finish_and_emit(
                        RunStatus::Failed,
                        Some(&error.to_string()),
                        usage,
                        events,
                        sink,
                    )?;
                }
                return Err(error);
            }
        };

        let background_workflows =
            RuntimeBackgroundWorkflows::from_vec(std::mem::take(background_workflows));
        Ok(PreparedThreadTurnOutcome::Completed(ThreadTurnCompletion {
            workspace_observation: workspace_baseline.compare(&if request
                .collects_completion_evidence()
                && config.output_format == OutputFormat::Jsonl
            {
                crate::workspace_observation::Snapshot::capture(&cwd)
            } else {
                Default::default()
            }),
            cwd,
            memory_start,
            status,
            end_reason,
            error,
            usage,
            main_session_task,
            background_workflows,
            terminal: Some(result.terminal),
            verification,
            writes_applied: request
                .root_task_id()
                .map(|root| {
                    parts
                        .task_registry
                        .task_tree_writes_applied(root, &file_write_baseline)
                })
                .transpose()
                .map_err(io::Error::other)?
                .unwrap_or(false)
                || turn_writes_applied(
                    parts
                        .conversation
                        .messages
                        .get(memory_start..)
                        .unwrap_or_default(),
                ),
        }))
    }
}

/// A successful file-writing tool result is the transcript's durable signal
/// that a write landed. The live task receipt also covers partial patches.
fn turn_writes_applied(messages: &[Message]) -> bool {
    let write_tool_call_ids = messages
        .iter()
        .filter_map(|message| match message {
            Message::Assistant { tool_calls, .. } => Some(tool_calls),
            _ => None,
        })
        .flatten()
        .filter(|call| {
            matches!(
                orca_core::tool_types::ToolName::from_str(call.function_name.as_str()),
                Some(
                    orca_core::tool_types::ToolName::Edit
                        | orca_core::tool_types::ToolName::WriteFile
                        | orca_core::tool_types::ToolName::ApplyPatch
                )
            )
        })
        .map(|call| call.id.as_str())
        .collect::<HashSet<_>>();
    !write_tool_call_ids.is_empty()
        && messages.iter().any(|message| {
            matches!(
                message,
                Message::Tool {
                    tool_call_id,
                    terminal: Some(terminal),
                    ..
                } if terminal.kind == orca_core::tool_types::ToolResultKind::Success
                    && write_tool_call_ids.contains(tool_call_id.as_str())
            )
        })
}

impl ThreadTurnCompletion {
    fn add_completion_context(
        &self,
        draft: &mut orca_core::event_schema::EventDraft,
        session: &InteractiveSession,
        request: &ThreadTurnRequest,
        transcript_committed: bool,
    ) -> io::Result<()> {
        let resumable = transcript_committed && session.session_id().is_some();
        draft.payload["resumable"] = serde_json::json!(resumable);
        if resumable {
            draft
                .payload
                .as_object_mut()
                .unwrap()
                .remove("resume_unavailable_reason");
            draft.payload["resume"] = serde_json::json!({
                "session_id": session.session_id(), "command": "orca exec resume",
            });
        } else {
            draft.payload["resume_unavailable_reason"] =
                serde_json::json!(if session.history_requested() {
                    "history_write_failed"
                } else {
                    "history_disabled"
                });
        }
        draft.payload["workspace_observation"] = self.workspace_observation.clone();
        let blockers = request
            .root_task_id()
            .or_else(|| self.main_session_task.as_ref().map(|task| task.id.as_str()))
            .map(|root| session.task_registry().task_tree_blockers(root))
            .transpose()
            .map_err(io::Error::other)?
            .unwrap_or_default();
        let mut blockers = blockers;
        if let Some(orca_core::budget::OperationTerminal::Blocked { blocker, .. }) =
            self.terminal.as_ref()
        {
            if let Some(root) = request
                .root_task_id()
                .or_else(|| self.main_session_task.as_ref().map(|t| t.id.as_str()))
            {
                blockers.retain(|b| b["task_id"].as_str() != Some(root));
                let mut value = serde_json::to_value(blocker).map_err(io::Error::other)?;
                value["task_id"] = serde_json::json!(root);
                value["parent_task_id"] = serde_json::Value::Null;
                value["resolution"] = serde_json::json!("unresolved");
                blockers.push(value);
            }
        }
        draft.payload["blockers"] = serde_json::json!(blockers);
        Ok(())
    }

    fn commit<W: io::Write>(
        self,
        config: &RunConfig,
        session: &mut InteractiveSession,
        request: &ThreadTurnRequest,
        cancel: &CancelToken,
        events: &mut EventFactory,
        sink: &mut EventSink<W>,
    ) -> io::Result<RunStatus> {
        // Legacy statuses that predate typed terminals keep their transcript
        // status: ApprovalRequired and VerificationFailed are distinct
        // outcomes with their own exit codes, not generic runtime failures.
        // Budget stops (and every other terminal) use the typed terminal.
        if let Some(terminal) = self.terminal.as_ref()
            && matches!(
                self.status,
                RunStatus::ApprovalRequired | RunStatus::VerificationFailed
            )
            && !matches!(
                terminal,
                orca_core::budget::OperationTerminal::Stopped { .. }
            )
        {
            let transcript_committed =
                session.complete_with_error_durable(self.status.as_str(), self.error.as_deref());
            if let Some(task) = self.main_session_task.as_ref() {
                task.finish_and_emit(
                    self.status.clone(),
                    self.error.as_deref(),
                    self.usage,
                    events,
                    sink,
                )?;
                task.emit_all(events, sink)?;
            }
            let mut draft = events.session_completed_with_verification(
                self.status.clone(),
                session.session_id(),
                self.verification.as_ref(),
                self.writes_applied,
            );
            self.add_completion_context(&mut draft, session, request, transcript_committed)?;
            session.record_completion_context(&draft.payload);
            if request.emit_session_completed() {
                sink.emit(draft)?;
            }
            return Ok(self.status);
        }
        let transcript_committed = if let Some(terminal) = self.terminal.as_ref() {
            session.complete_with_terminal_durable(terminal)
        } else {
            session.complete_with_error_durable(self.status.as_str(), self.error.as_deref())
        };
        if let Some(task) = self.main_session_task.as_ref() {
            task.finish_and_emit(
                self.status.clone(),
                self.error.as_deref(),
                self.usage,
                events,
                sink,
            )?;
            task.emit_all(events, sink)?;
        }
        let mut draft = if let Some(terminal) = self.terminal.as_ref() {
            events.session_completed_terminal_with_verification(
                terminal,
                session.session_id(),
                self.verification.as_ref(),
                self.writes_applied,
            )
        } else {
            events.session_completed(
                self.status.clone(),
                session.session_id(),
                self.writes_applied,
            )
        };
        self.add_completion_context(&mut draft, session, request, transcript_committed)?;
        session.record_completion_context(&draft.payload);
        if request.emit_session_completed() {
            sink.emit(draft)?;
        }
        if crate::memory::automatic_memory_capture_is_eligible(
            config,
            self.status.clone(),
            transcript_committed,
            request.emit_session_completed(),
        ) {
            if let Err(error) = session.enqueue_automatic_memory_turn(
                config,
                &self.cwd,
                self.memory_start,
                request.turn_id().as_str(),
                cancel,
            ) {
                eprintln!("orca: warning: automatic memory extraction failed: {error}");
            }
        }
        Ok(self.status)
    }
}

impl PreparedThreadTurnOutcome {
    fn commit<W: io::Write>(
        self,
        config: &RunConfig,
        session: &mut InteractiveSession,
        request: &ThreadTurnRequest,
        cancel: &CancelToken,
        events: &mut EventFactory,
        sink: &mut EventSink<W>,
    ) -> io::Result<ThreadTurnOutcome> {
        match self {
            Self::Completed(mut completion) => {
                let background_workflows = std::mem::take(&mut completion.background_workflows);
                let end_reason = completion.end_reason;
                let terminal = completion.terminal.clone();
                let verification = completion.verification.clone();
                let writes_applied = completion.writes_applied;
                completion
                    .commit(config, session, request, cancel, events, sink)
                    .map(|status| ThreadTurnOutcome::Completed {
                        status,
                        end_reason,
                        background_workflows,
                        terminal,
                        verification,
                        writes_applied,
                    })
            }
            Self::ProviderSuspended {
                suspension,
                background_workflows,
            } => Ok(ThreadTurnOutcome::ProviderSuspended {
                suspension,
                background_workflows,
            }),
        }
    }
}

impl ThreadTurnOutcome {
    fn into_completed(self) -> io::Result<RunStatus> {
        match self {
            Self::Completed {
                status,
                end_reason: _,
                background_workflows,
                terminal,
                ..
            } => {
                background_workflows.join_silently();
                // The typed terminal's exit code is authoritative for budget
                // stops (4); plain statuses keep the legacy mapping.
                Ok(terminal
                    .map(|terminal| terminal.exit_code())
                    .map_or(status.clone(), |_| status))
            }
            Self::ProviderSuspended {
                suspension,
                background_workflows,
            } => {
                background_workflows.join_silently();
                drop(suspension);
                Err(io::Error::other(
                    "provider turn suspended without a suspension-aware caller",
                ))
            }
        }
    }
}

impl ThreadTurnRequest {
    pub fn new(prompt: impl Into<String>) -> Self {
        Self {
            turn_id: TurnId::new(),
            prompt: prompt.into(),
            images: Vec::new(),
            prompt_placement: ThreadTurnPromptPlacement::BacktrackableUser,
            tool_mode: ThreadTurnToolMode::Standard,
            goal_turn_origin: None,
            main_session_task_id: None,
            root_task_id: None,
            options: ControllerRunOptions::default(),
            emit_session_completed: true,
            collect_completion_evidence: false,
            steer_handle: None,
            execution_policy: None,
            approval_handler: None,
            permission_handler: None,
            user_input_handler: None,
            mcp_elicitation_handler: None,
            event_observer: None,
            continuation: None,
            provider_suspension_control: None,
            provider_response_ingress: None,
            workflow_lifecycle_ingress: None,
            defer_cancel_terminal: false,
            coalesce_jsonl_deltas: false,
        }
    }

    pub(crate) fn with_jsonl_delta_coalescing(mut self, enabled: bool) -> Self {
        self.coalesce_jsonl_deltas = enabled;
        self
    }

    fn event_sink<W: io::Write>(&self, writer: W, format: OutputFormat) -> EventSink<W> {
        let sink =
            EventSink::new(writer, format).with_optional_observer(self.event_observer().cloned());
        if self.coalesce_jsonl_deltas {
            sink.with_jsonl_delta_coalescing()
        } else {
            sink
        }
    }

    pub fn prompt(&self) -> &str {
        &self.prompt
    }

    pub fn with_images(mut self, images: Vec<orca_core::conversation::ImageInput>) -> Self {
        self.images = images;
        self
    }

    pub fn images(&self) -> &[orca_core::conversation::ImageInput] {
        &self.images
    }

    pub fn turn_id(&self) -> &TurnId {
        &self.turn_id
    }

    pub fn with_turn_id(mut self, turn_id: TurnId) -> Self {
        self.turn_id = turn_id;
        self
    }

    pub fn options(&self) -> ControllerRunOptions {
        self.options
    }

    pub fn with_options(mut self, options: ControllerRunOptions) -> Self {
        self.options = options;
        self
    }

    pub fn with_prompt_placement(mut self, placement: ThreadTurnPromptPlacement) -> Self {
        self.prompt_placement = placement;
        self
    }

    pub fn prompt_placement(&self) -> ThreadTurnPromptPlacement {
        self.prompt_placement
    }

    pub fn with_tool_mode(mut self, tool_mode: ThreadTurnToolMode) -> Self {
        self.tool_mode = tool_mode;
        self
    }

    pub fn tool_mode(&self) -> ThreadTurnToolMode {
        self.tool_mode
    }

    pub fn with_goal_turn_origin(
        mut self,
        origin: orca_core::goal_runtime::GoalTurnOrigin,
    ) -> Self {
        self.goal_turn_origin = Some(origin);
        self
    }

    pub fn goal_turn_origin(&self) -> Option<orca_core::goal_runtime::GoalTurnOrigin> {
        self.goal_turn_origin
    }

    pub fn with_main_session_task_id(mut self, task_id: impl Into<String>) -> Self {
        self.main_session_task_id = Some(task_id.into());
        self
    }

    pub fn main_session_task_id(&self) -> Option<&str> {
        self.main_session_task_id.as_deref()
    }

    pub(crate) fn with_root_task_id(mut self, root_task_id: impl Into<String>) -> Self {
        self.root_task_id = Some(root_task_id.into());
        self
    }

    pub(crate) fn root_task_id(&self) -> Option<&str> {
        self.root_task_id.as_deref()
    }

    pub fn with_wait_for_background_workflows(mut self, wait: bool) -> Self {
        self.options.wait_for_background_workflows = wait;
        self
    }

    pub fn with_session_completed_event(mut self, emit: bool) -> Self {
        self.emit_session_completed = emit;
        self
    }

    pub(crate) fn with_completion_evidence(mut self, collect: bool) -> Self {
        self.collect_completion_evidence = collect;
        self
    }

    fn collects_completion_evidence(&self) -> bool {
        self.emit_session_completed || self.collect_completion_evidence
    }

    pub fn emit_session_completed(&self) -> bool {
        self.emit_session_completed
    }

    pub fn with_steer_handle(mut self, handle: ThreadSteerHandle) -> Self {
        self.steer_handle = Some(handle);
        self
    }

    pub(crate) fn with_execution_policy(mut self, policy: RuntimeExecutionPolicyHandle) -> Self {
        self.execution_policy = Some(policy);
        self
    }

    pub(crate) fn execution_policy(&self) -> Option<&RuntimeExecutionPolicyHandle> {
        self.execution_policy.as_ref()
    }

    pub fn with_permission_handler(
        mut self,
        handler: Arc<dyn RuntimePermissionRequestHandler + Send + Sync>,
    ) -> Self {
        self.permission_handler = Some(handler);
        self
    }

    pub fn with_approval_handler(
        mut self,
        handler: Arc<dyn RuntimeApprovalHandler + Send + Sync>,
    ) -> Self {
        self.approval_handler = Some(handler);
        self
    }

    pub fn with_user_input_handler(mut self, handler: Arc<dyn RuntimeUserInputHandler>) -> Self {
        self.user_input_handler = Some(handler);
        self
    }

    pub fn with_threaded_user_input_handler(
        mut self,
        handler: Arc<dyn RuntimeUserInputHandler + Send + Sync>,
    ) -> Self {
        self.user_input_handler = Some(handler);
        self
    }

    pub fn with_mcp_elicitation_handler(
        mut self,
        handler: Arc<dyn McpElicitationHandler + Send + Sync>,
    ) -> Self {
        self.mcp_elicitation_handler = Some(handler);
        self
    }

    pub fn with_event_observer(mut self, observer: Arc<dyn EventObserver>) -> Self {
        self.event_observer = Some(observer);
        self
    }

    pub fn with_provider_suspension_control(
        mut self,
        control: Arc<dyn RuntimeProviderSuspensionControl>,
    ) -> Self {
        self.provider_suspension_control = Some(control);
        self
    }

    pub fn with_provider_response_ingress(
        mut self,
        ingress: Arc<dyn RuntimeProviderResponseIngress>,
    ) -> Self {
        self.provider_response_ingress = Some(ingress);
        self
    }

    pub fn with_workflow_lifecycle_ingress(
        mut self,
        ingress: Arc<dyn RuntimeWorkflowLifecycleIngress>,
    ) -> Self {
        self.workflow_lifecycle_ingress = Some(ingress);
        self
    }

    pub fn with_continuation(mut self, continuation: RuntimeTurnContinuation) -> Self {
        self.continuation = Some(continuation);
        self.prompt_placement = ThreadTurnPromptPlacement::ExistingTurn;
        self
    }

    pub fn with_existing_turn_prompt(mut self) -> Self {
        self.prompt_placement = ThreadTurnPromptPlacement::ExistingTurn;
        self
    }

    pub(crate) fn with_deferred_cancel_terminal(mut self, defer: bool) -> Self {
        self.defer_cancel_terminal = defer;
        self
    }

    fn defer_cancel_terminal(&self) -> bool {
        self.defer_cancel_terminal
    }

    pub fn steer_handle(&self) -> Option<&ThreadSteerHandle> {
        self.steer_handle.as_ref()
    }

    pub fn permission_handler(
        &self,
    ) -> Option<&(dyn RuntimePermissionRequestHandler + Send + Sync)> {
        self.permission_handler.as_deref()
    }

    pub(crate) fn permission_handler_arc(
        &self,
    ) -> Option<Arc<dyn RuntimePermissionRequestHandler + Send + Sync>> {
        self.permission_handler.clone()
    }

    pub fn approval_handler(&self) -> Option<&(dyn RuntimeApprovalHandler + Send + Sync)> {
        self.approval_handler.as_deref()
    }

    pub fn user_input_handler(&self) -> Option<&dyn RuntimeUserInputHandler> {
        self.user_input_handler.as_deref()
    }

    pub fn mcp_elicitation_handler(&self) -> Option<&(dyn McpElicitationHandler + Send + Sync)> {
        self.mcp_elicitation_handler.as_deref()
    }

    pub fn event_observer(&self) -> Option<&Arc<dyn EventObserver>> {
        self.event_observer.as_ref()
    }

    pub fn provider_response_ingress(&self) -> Option<&dyn RuntimeProviderResponseIngress> {
        self.provider_response_ingress.as_deref()
    }

    pub fn workflow_lifecycle_ingress(&self) -> Option<&dyn RuntimeWorkflowLifecycleIngress> {
        self.workflow_lifecycle_ingress.as_deref()
    }

    pub fn continuation(&self) -> Option<&RuntimeTurnContinuation> {
        self.continuation.as_ref()
    }

    pub fn provider_suspension_control(&self) -> Option<&dyn RuntimeProviderSuspensionControl> {
        self.provider_suspension_control.as_deref()
    }
}

impl ThreadTurnToolMode {
    fn policy(self) -> AgentToolPolicyContext<'static> {
        match self {
            Self::Standard => AgentToolPolicyContext::unrestricted(),
            Self::Headless => AgentToolPolicyContext::headless(),
            Self::Goal => AgentToolPolicyContext::goal_mode(),
        }
    }
}

/// SIGINT/SIGTERM handling for one headless run, in effect before the runtime
/// starts.
///
/// The headless entry point used to keep the default disposition: SIGINT (Ctrl-C
/// in a wrapper script) and SIGTERM (CI cancel, job timeout) killed the process
/// outright, so task-owned child commands survived the agent and the session
/// stream ended without a terminal record. The runtime already stops those
/// commands and commits a terminal when an operation is interrupted — the path
/// `task_stop`, budget deadlines and ordinary session end all use — so a signal
/// now trips that cancellation instead of the default handler. The handler is
/// in effect before the run starts anything: a signal that comes while the
/// runtime starts, before there is a thread to interrupt, is recorded, and
/// stops the run once the run hands over what stops it.
struct TerminationSignalHandler {
    interrupt: Arc<Mutex<RunInterrupt>>,
    _signals: Option<TerminationSignalGuard>,
}

/// Where a run stands with its signal handler.
enum RunInterrupt {
    /// No signal yet, and nothing handed over to stop the run.
    Waiting,
    /// What stops the run, called when a signal comes.
    Attached(Box<dyn FnOnce() + Send>),
    /// A signal came: what is handed over from now on is called at once.
    Signalled,
}

impl TerminationSignalHandler {
    /// Registers the handlers on a thread of its own and returns once they are in
    /// effect, or once registering failed, leaving no handler.
    ///
    /// `interrupted` records the signal that arrived so the run reports the
    /// conventional exit code, and `finished` is set once the terminal record and
    /// the output are committed, which retires the grace period. A second signal
    /// always exits immediately (see [`handle_termination_signals`]).
    fn install(interrupted: Arc<AtomicI32>, finished: Arc<AtomicBool>) -> Self {
        let interrupt = Arc::new(Mutex::new(RunInterrupt::Waiting));
        let on_signal = {
            let interrupt = Arc::clone(&interrupt);
            move |signal: TerminationSignal| {
                interrupted.store(signal.number(), Ordering::SeqCst);
                let _ = writeln!(
                    io::stderr(),
                    "orca: received {}; stopping the running operation",
                    signal.name()
                );
                let attached = std::mem::replace(
                    &mut *lock_run_interrupt(&interrupt),
                    RunInterrupt::Signalled,
                );
                if let RunInterrupt::Attached(stop) = attached {
                    stop();
                }
            }
        };
        let signals = handle_termination_signals(
            &[TerminationSignal::Interrupt, TerminationSignal::Terminate],
            finished,
            on_signal,
            || {},
        );
        Self {
            interrupt,
            _signals: signals,
        }
    }

    /// Hands over what stops the run: called at once if a signal already came,
    /// else when one comes.
    fn attach(&self, interrupt: Box<dyn FnOnce() + Send>) {
        let mut state = lock_run_interrupt(&self.interrupt);
        if matches!(*state, RunInterrupt::Signalled) {
            drop(state);
            interrupt();
        } else {
            *state = RunInterrupt::Attached(interrupt);
        }
    }
}

fn lock_run_interrupt(interrupt: &Mutex<RunInterrupt>) -> MutexGuard<'_, RunInterrupt> {
    interrupt.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Stops the turn of a headless run for its signal handler, exactly once. The
/// run checks for a signal before it sends its prompt, but one can still come
/// between that check and the turn's start, when there is no turn to stop yet:
/// the turn is then stopped as soon as it starts.
struct TurnStop {
    state: Mutex<TurnStopState>,
}

struct TurnStopState {
    requested: bool,
    started: bool,
    /// Taken by the one call that stops the turn.
    stop: Option<Box<dyn FnOnce() + Send>>,
}

impl TurnStop {
    fn new(stop: impl FnOnce() + Send + 'static) -> Self {
        Self {
            state: Mutex::new(TurnStopState {
                requested: false,
                started: false,
                stop: Some(Box::new(stop)),
            }),
        }
    }

    /// The signal's side: stop the turn, now or once it starts.
    fn request(&self) {
        let mut state = self.lock();
        state.requested = true;
        Self::stop_when_due(state);
    }

    /// The run's side: its turn has started.
    fn turn_started(&self) {
        let mut state = self.lock();
        state.started = true;
        Self::stop_when_due(state);
    }

    fn stop_when_due(mut state: MutexGuard<'_, TurnStopState>) {
        if state.requested
            && state.started
            && let Some(stop) = state.stop.take()
        {
            drop(state);
            stop();
        }
    }

    fn lock(&self) -> MutexGuard<'_, TurnStopState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Exit code the wrapper expects when `interrupted` recorded a signal: 128 plus
/// its number.
fn interrupted_exit_code(interrupted: &AtomicI32) -> Option<i32> {
    match interrupted.load(Ordering::SeqCst) {
        0 => None,
        signal => Some(128 + signal),
    }
}

pub fn run(config: RunConfig) -> i32 {
    let stdout = io::stdout();
    let options = ControllerRunOptions::for_run_config(&config);
    match run_inner(config, stdout.lock(), options, None, true) {
        Ok(exit_code) => exit_code,
        Err(error) => {
            eprintln!("orca: {error}");
            RunStatus::Failed.exit_code()
        }
    }
}

pub fn run_to_writer<W: io::Write>(config: RunConfig, writer: W) -> i32 {
    let options = ControllerRunOptions::for_run_config(&config);
    run_to_writer_with_options(config, writer, options)
}

pub fn run_to_writer_with_options<W: io::Write>(
    config: RunConfig,
    writer: W,
    options: ControllerRunOptions,
) -> i32 {
    match run_inner(config, writer, options, None, false) {
        Ok(exit_code) => exit_code,
        Err(error) => {
            eprintln!("orca: {error}");
            RunStatus::Failed.exit_code()
        }
    }
}

/// Run one Headless operation with a typed runtime-surface interaction
/// transport. Existing run/run_to_writer callers remain non-interactive.
pub fn run_to_writer_with_headless_transport<W: io::Write>(
    config: RunConfig,
    writer: W,
    options: ControllerRunOptions,
    transport: HeadlessInteractionTransport,
) -> i32 {
    match run_inner(config, writer, options, Some(transport), false) {
        Ok(exit_code) => exit_code,
        Err(error) => {
            eprintln!("orca: {error}");
            RunStatus::Failed.exit_code()
        }
    }
}

fn run_inner<W: io::Write>(
    config: RunConfig,
    writer: W,
    _options: ControllerRunOptions,
    transport: Option<HeadlessInteractionTransport>,
    coalesce_stdout_deltas: bool,
) -> io::Result<i32> {
    let interrupted = Arc::new(AtomicI32::new(0));
    let finished = Arc::new(AtomicBool::new(false));
    // In effect before the run starts any process or session: a signal from
    // here on stops the run through its cleanup, not the default disposition.
    let signals =
        TerminationSignalHandler::install(Arc::clone(&interrupted), Arc::clone(&finished));
    let exit_code = run_headless(
        config,
        writer,
        transport,
        &signals,
        &interrupted,
        coalesce_stdout_deltas,
    );
    // Its terminal record and output are committed, or past committing: the
    // grace period has nothing left to wait for, whichever way the run ended.
    finished.store(true, Ordering::SeqCst);
    exit_code
}

fn run_headless<W: io::Write>(
    mut config: RunConfig,
    mut writer: W,
    transport: Option<HeadlessInteractionTransport>,
    signals: &TerminationSignalHandler,
    interrupted: &AtomicI32,
    coalesce_stdout_deltas: bool,
) -> io::Result<i32> {
    config.tools.headless_exec = transport.is_none();
    // The instruction is delivered byte-exact: trimming here silently rewrote every prompt
    // that ended with a newline (all Terminal-Bench instructions do). `orca exec` now rejects
    // a whitespace-only argument before this point, so the placeholder is only reachable for
    // programmatic callers that genuinely pass an empty prompt.
    let prompt = if config.prompt.is_empty() {
        "(empty prompt)".to_string()
    } else {
        config.prompt.clone()
    };

    let host = RuntimeHost::start().map_err(runtime_host_io_error)?;
    let mut start_request = RuntimeThreadStartRequest::new(config.clone(), prompt.as_str());
    if matches!(config.history_mode, HistoryMode::Disabled) {
        start_request = start_request.with_ephemeral_non_catalogued_one_shot(
            crate::runtime_surface::FirstOperationCompletionPolicy::Terminal,
        );
    }
    let thread = host
        .start_thread_with_request(start_request)
        .map_err(runtime_host_io_error)?;
    let turn_stop = Arc::new(TurnStop::new({
        let thread = thread.clone();
        move || {
            if let Err(error) = thread.interrupt_active() {
                let _ = writeln!(
                    io::stderr(),
                    "orca: could not stop the running operation: {error}"
                );
            }
        }
    }));
    signals.attach(Box::new({
        let turn_stop = Arc::clone(&turn_stop);
        move || turn_stop.request()
    }));
    // Machine consumers of `--output-format jsonl` treat a non-empty stderr as
    // a failed run, so the warnings travel in `session.started.warnings` there
    // (the ACP surface surfaces the same list). Text mode keeps them on stderr.
    if config.output_format != OutputFormat::Jsonl {
        for error in thread.startup_warnings() {
            eprintln!("orca: warning: {error}");
        }
        // Wait before attaching the reporter so startup warnings print first.
        if thread
            .mcp_registry()
            .wait_for_startup(&|| interrupted_exit_code(interrupted).is_some())
        {
            thread.on_mcp_warnings(|warnings| {
                for warning in warnings {
                    eprintln!("orca: warning: {warning}");
                }
            });
        }
    }
    if let Some(exit_code) = interrupted_exit_code(interrupted) {
        // The signal came before the turn: stop here instead of starting
        // work the operator has already cancelled.
        return stop_before_the_turn(host, &thread, &config, writer, exit_code);
    }
    let mut headless = thread.attach_headless_surface(transport.is_some())?;
    let (relay_tx, relay_rx) = mpsc::sync_channel(HOSTED_EVENT_RELAY_CAPACITY);
    let operation = headless.start_turn_with_output(
        &prompt,
        HostedEventRelayWriter {
            tx: relay_tx,
            buffer: Vec::new(),
            coalesce_jsonl_deltas: coalesce_stdout_deltas
                && config.output_format == OutputFormat::Jsonl
                && transport.is_none(),
        },
    )?;
    turn_stop.turn_started();
    let terminal = drain_headless_events(
        &operation,
        &mut headless,
        transport.as_ref(),
        config.output_format == OutputFormat::Jsonl,
        relay_rx,
        &mut writer,
    );
    let shutdown = match host.shutdown() {
        Ok(()) | Err(RuntimeHostError::ThreadUnavailable) => Ok(()),
        Err(error) => Err(runtime_host_io_error(error)),
    };
    let terminal = terminal?;
    let status = headless_operation_status(&terminal);
    // A signal-requested cancellation reports the conventional signal code,
    // whatever status the interrupted operation happened to reach.
    let exit_code = interrupted_exit_code(interrupted)
        .unwrap_or_else(|| headless_operation_exit_code(&terminal));
    shutdown?;
    if config.desktop_notifications {
        let _ = crate::notify::notify("Orca", &format!("Session {}", status.as_str()));
    }
    if config.output_format == OutputFormat::Text
        && status != RunStatus::Success
        && let Some(session_id) = thread.session_id()
    {
        let answer = if matches!(&status, RunStatus::Blocked { blocker } if blocker.question.is_some())
        {
            " \"<your answer>\""
        } else {
            ""
        };
        writeln!(
            writer,
            "To continue this session, run: orca exec resume {session_id}{answer}"
        )?;
    }
    Ok(exit_code)
}

/// Ends a run that a signal stopped before its turn: the prompt is never sent.
/// The run's MCP servers stop first, those still connecting too, then its
/// thread closes, and the run is recorded as cancelled the way a cancelled
/// turn is: in its session when that is recorded, and at the end of its
/// output, after a `session.started` that opens the stream as usual.
fn stop_before_the_turn<W: io::Write>(
    host: RuntimeHost,
    thread: &RuntimeThreadHandle,
    config: &RunConfig,
    mut writer: W,
    exit_code: i32,
) -> io::Result<i32> {
    thread.mcp_registry().close();
    let terminal = orca_core::budget::OperationTerminal::Cancelled {
        reason: orca_core::budget::CancelReason::User,
        checkpoint_id: None,
    };
    let _ = thread.mutate(RuntimeThreadMutation::RecordTerminal(terminal.clone()));
    // On the thread's own sequence, as a turn's events are: a resumed
    // session's go on from its earlier runs' instead of starting over.
    let mut events = thread
        .fork_events()
        .unwrap_or_else(|_| EventFactory::new(thread.thread_id().to_string()));
    let cwd = match &config.cwd {
        Some(cwd) => cwd.clone(),
        None => std::env::current_dir()?,
    };
    let mut sink = EventSink::new(&mut writer, config.output_format);
    let emitted = sink
        .emit(events.session_started(
            &cwd.display().to_string(),
            config.approval_mode.as_str(),
            config.provider.as_str(),
            config.verifier.as_deref(),
            thread.startup_warnings(),
        ))
        .and_then(|()| {
            // No turn ran, so no file-writing tool could have succeeded.
            sink.emit(events.session_completed_terminal(&terminal, thread.session_id(), false))
        });
    drop(sink);
    let _ = host.shutdown();
    emitted?;
    if config.output_format == OutputFormat::Text
        && let Some(session_id) = thread.session_id()
    {
        writeln!(
            writer,
            "To continue this session, run: orca exec resume {session_id}"
        )?;
    }
    Ok(exit_code)
}

fn drain_headless_events<W: io::Write>(
    operation: &HeadlessOperationHandle,
    session: &mut HeadlessSurfaceSession,
    transport: Option<&HeadlessInteractionTransport>,
    preserve_jsonl_session_boundary: bool,
    relay_rx: mpsc::Receiver<HostedEventChunk>,
    writer: &mut W,
) -> io::Result<crate::runtime_surface::OperationTerminalAtCursor> {
    let mut pending = None;
    let mut session_started_written = !preserve_jsonl_session_boundary;
    let mut before_session_started = Vec::new();
    loop {
        if let Some(transport) = transport {
            if pending.is_none()
                && let Some(checkpoint) = session.try_next_interaction()?
            {
                if transport.callback_unavailable.load(Ordering::Acquire)
                    || transport.callback_in_flight.swap(true, Ordering::AcqRel)
                {
                    let answer = fail_closed_headless_answer(&checkpoint)?;
                    session.respond_interaction(&checkpoint, answer)?;
                } else {
                    let handler = Arc::clone(&transport.handler);
                    let callback_in_flight = Arc::clone(&transport.callback_in_flight);
                    let callback_checkpoint = checkpoint.clone();
                    let (answer_tx, answer_rx) = mpsc::sync_channel(1);
                    std::thread::spawn(move || {
                        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                            handler.handle(&callback_checkpoint)
                        }))
                        .unwrap_or_else(|_| {
                            Err(io::Error::other("Headless interaction handler panicked"))
                        });
                        callback_in_flight.store(false, Ordering::Release);
                        let _ = answer_tx.send(result);
                    });
                    pending = Some(PendingHeadlessInteraction {
                        checkpoint,
                        answer_rx,
                        deadline: std::time::Instant::now() + transport.timeout,
                    });
                }
            }
            if let Some(active) = pending.as_ref() {
                let answer = match active.answer_rx.try_recv() {
                    Ok(Ok(answer)) if headless_answer_matches(&active.checkpoint, &answer) => {
                        Some(answer)
                    }
                    Ok(Ok(_)) | Ok(Err(_)) | Err(mpsc::TryRecvError::Disconnected) => {
                        Some(fail_closed_headless_answer(&active.checkpoint)?)
                    }
                    Err(mpsc::TryRecvError::Empty)
                        if std::time::Instant::now() >= active.deadline =>
                    {
                        transport
                            .callback_unavailable
                            .store(true, Ordering::Release);
                        Some(fail_closed_headless_answer(&active.checkpoint)?)
                    }
                    Err(mpsc::TryRecvError::Empty) => None,
                };
                if let Some(answer) = answer {
                    let active = pending.take().expect("pending Headless interaction exists");
                    session.respond_interaction(&active.checkpoint, answer)?;
                }
            }
        }
        match relay_rx.recv_timeout(HOSTED_EVENT_RELAY_POLL) {
            Ok(chunk) => {
                if !session_started_written
                    && !headless_chunk_contains_session_started(&chunk.bytes)
                {
                    before_session_started.push(chunk.bytes);
                    let _ = chunk.ack.send(Ok(()));
                    continue;
                }
                let result = writer.write_all(&chunk.bytes).and_then(|()| writer.flush());
                if result.is_ok() && !session_started_written {
                    session_started_written = true;
                    for bytes in before_session_started.drain(..) {
                        writer.write_all(&bytes)?;
                    }
                    writer.flush()?;
                }
                let acknowledgement = result
                    .as_ref()
                    .map(|()| ())
                    .map_err(HostedEventRelayError::from_io);
                let _ = chunk.ack.send(acknowledgement);
                result?;
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => {}
        }
        if let Some(terminal) = operation.try_terminal()? {
            return Ok(terminal);
        }
    }
}

fn headless_chunk_contains_session_started(bytes: &[u8]) -> bool {
    std::str::from_utf8(bytes).ok().is_some_and(|text| {
        text.lines().any(|line| {
            serde_json::from_str::<serde_json::Value>(line)
                .ok()
                .is_some_and(|event| event["type"] == "session.started")
        })
    })
}

fn headless_answer_matches(
    checkpoint: &HeadlessInteractionCheckpoint,
    answer: &SurfaceClientInteractionAnswer,
) -> bool {
    matches!(
        (&checkpoint.interaction.request, answer),
        (
            SurfaceInteractionRequest::ToolApproval { .. },
            SurfaceClientInteractionAnswer::ToolApproval { .. }
        ) | (
            SurfaceInteractionRequest::PermissionRequest { .. },
            SurfaceClientInteractionAnswer::PermissionRequest { .. }
        ) | (
            SurfaceInteractionRequest::UserInput { .. }
                | SurfaceInteractionRequest::UserQuestionnaire { .. },
            SurfaceClientInteractionAnswer::UserInput { .. }
        ) | (
            SurfaceInteractionRequest::McpElicitation { .. },
            SurfaceClientInteractionAnswer::McpElicitation { .. }
        )
    )
}

fn fail_closed_headless_answer(
    checkpoint: &HeadlessInteractionCheckpoint,
) -> io::Result<SurfaceClientInteractionAnswer> {
    match &checkpoint.interaction.request {
        SurfaceInteractionRequest::ToolApproval { .. } => {
            Ok(SurfaceClientInteractionAnswer::ToolApproval {
                decision: SurfaceAllowDeny::Deny,
            })
        }
        SurfaceInteractionRequest::PermissionRequest { permissions, .. } => {
            Ok(SurfaceClientInteractionAnswer::PermissionRequest {
                decision: SurfacePermissionClientDecision::Deny {
                    scope: crate::runtime_surface::PermissionGrantScope::Turn,
                    permissions: permissions.clone(),
                    strict_auto_review: false,
                },
            })
        }
        SurfaceInteractionRequest::UserInput { .. }
        | SurfaceInteractionRequest::UserQuestionnaire { .. } => {
            Ok(SurfaceClientInteractionAnswer::UserInput {
                decision: SurfaceUserInputDecision::Cancel,
            })
        }
        SurfaceInteractionRequest::McpElicitation { .. } => {
            Ok(SurfaceClientInteractionAnswer::McpElicitation {
                decision: SurfaceMcpElicitationDecision::Decline,
            })
        }
        SurfaceInteractionRequest::BackgroundApproval { .. } => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Headless transport does not accept background approvals",
        )),
    }
}

fn headless_operation_status(
    terminal: &crate::runtime_surface::OperationTerminalAtCursor,
) -> RunStatus {
    match &terminal.terminal {
        SurfaceOperationTerminal::Succeeded { .. } => RunStatus::Success,
        SurfaceOperationTerminal::Cancelled { .. } => RunStatus::Cancelled,
        SurfaceOperationTerminal::Failed {
            class: SurfaceFailureClass::LegacyApprovalRequired,
            ..
        } => RunStatus::ApprovalRequired,
        SurfaceOperationTerminal::Failed {
            class: SurfaceFailureClass::Verification,
            ..
        } => RunStatus::VerificationFailed,
        SurfaceOperationTerminal::Blocked { blocker, .. } => RunStatus::Blocked {
            blocker: blocker.clone(),
        },
        _ => RunStatus::Failed,
    }
}

fn headless_operation_exit_code(
    terminal: &crate::runtime_surface::OperationTerminalAtCursor,
) -> i32 {
    match terminal.terminal {
        SurfaceOperationTerminal::BudgetExhausted { .. } => 4,
        SurfaceOperationTerminal::Blocked { .. } => 5,
        _ => headless_operation_status(terminal).exit_code(),
    }
}

fn runtime_host_io_error(error: RuntimeHostError) -> io::Error {
    io::Error::other(error)
}

pub fn run_thread_turn_to_writer<W: io::Write>(
    config: &RunConfig,
    session: &mut InteractiveSession,
    lifecycle: &mut RuntimeSessionLifecycle,
    prompt: &str,
    writer: W,
    options: ControllerRunOptions,
) -> io::Result<RunStatus> {
    ThreadTurnExecutor::new(config, session, lifecycle).run_request(
        &ThreadTurnRequest::new(prompt).with_options(options),
        writer,
    )
}

pub fn run_thread_turn_to_writer_with_cancel<W: io::Write>(
    config: &RunConfig,
    session: &mut InteractiveSession,
    lifecycle: &mut RuntimeSessionLifecycle,
    prompt: &str,
    writer: W,
    options: ControllerRunOptions,
    cancel: CancelToken,
) -> io::Result<RunStatus> {
    run_thread_turn_inner(
        config,
        session,
        lifecycle,
        &ThreadTurnRequest::new(prompt).with_options(options),
        writer,
        cancel,
        None,
        None,
    )
}

fn run_thread_turn_inner<W: io::Write>(
    config: &RunConfig,
    session: &mut InteractiveSession,
    lifecycle: &mut RuntimeSessionLifecycle,
    request: &ThreadTurnRequest,
    writer: W,
    cancel: CancelToken,
    thread_extensions: Option<Arc<ExtensionData>>,
    turn_extension_id: Option<String>,
) -> io::Result<RunStatus> {
    run_thread_turn_inner_with_events(
        config,
        session,
        lifecycle,
        request,
        writer,
        cancel,
        None,
        thread_extensions,
        turn_extension_id,
    )
}

fn run_thread_turn_inner_with_events<W: io::Write>(
    config: &RunConfig,
    session: &mut InteractiveSession,
    lifecycle: &mut RuntimeSessionLifecycle,
    request: &ThreadTurnRequest,
    writer: W,
    cancel: CancelToken,
    events: Option<&mut EventFactory>,
    thread_extensions: Option<Arc<ExtensionData>>,
    turn_extension_id: Option<String>,
) -> io::Result<RunStatus> {
    run_thread_turn_inner_with_events_outcome(
        config,
        session,
        lifecycle,
        request,
        writer,
        cancel,
        events,
        thread_extensions,
        turn_extension_id,
    )?
    .into_completed()
}

fn run_thread_turn_inner_with_events_outcome<W: io::Write>(
    config: &RunConfig,
    session: &mut InteractiveSession,
    lifecycle: &mut RuntimeSessionLifecycle,
    request: &ThreadTurnRequest,
    writer: W,
    cancel: CancelToken,
    events: Option<&mut EventFactory>,
    thread_extensions: Option<Arc<ExtensionData>>,
    turn_extension_id: Option<String>,
) -> io::Result<ThreadTurnOutcome> {
    let mut turn_config = config.clone();
    turn_config
        .tools
        .workspace_read_root
        .get_or_insert_with(|| session.workspace_read_root.clone());
    if turn_config.workflows.user_directory.is_none() {
        turn_config
            .workflows
            .user_directory
            .clone_from(&session.user_workflow_directory);
    }
    let config = &turn_config;
    let thread_extensions =
        Some(thread_extensions.unwrap_or_else(|| session.runtime_extensions(lifecycle.run_id())));
    let turn_extension_id =
        Some(turn_extension_id.unwrap_or_else(|| request.turn_id().as_str().to_string()));
    drain_turn_start_notices(session, thread_extensions.as_deref())?;
    let mut context = ThreadTurnContext::prepare(config, session, request)?;
    // File checkpoints are captured per backtrackable user turn. The capture is
    // registered on the thread extension store because the tool dispatch path
    // does not see the session but must record pre-images before writes run.
    // Both interactive and headless (pinned-prompt) turns open a checkpoint;
    // `PinnedSystem` and continuations carry no new user message and must not
    // attribute a snapshot to an earlier turn.
    let rewind_turn = if matches!(
        request.prompt_placement(),
        ThreadTurnPromptPlacement::BacktrackableUser | ThreadTurnPromptPlacement::PinnedUser
    ) {
        crate::rewind::begin_turn(
            config,
            &context.cwd,
            request.turn_id().as_str(),
            context.parts.conversation,
            context.parts.writer.as_deref_mut(),
        )
    } else {
        None
    };
    if let (Some(turn), Some(extensions)) = (rewind_turn.as_ref(), thread_extensions.as_deref()) {
        extensions.insert(turn.clone());
    }
    let rewind_extensions = thread_extensions.clone();
    if let Some(events) = events {
        let mut sink = request.event_sink(writer, config.output_format);
        let mut background_workflows = Vec::new();
        let outcome = PreparedThreadTurn {
            config,
            lifecycle,
            request,
            context,
            cancel: &cancel,
            events,
            sink: &mut sink,
            background_workflows: &mut background_workflows,
            thread_extensions,
            turn_extension_id,
        }
        .execute();
        let outcome = match outcome {
            Ok(outcome) => outcome.commit(config, session, request, &cancel, events, &mut sink),
            Err(error) => Err(error),
        };
        finish_rewind_turn(rewind_turn, rewind_extensions.as_deref(), session);
        if request.coalesce_jsonl_deltas {
            sink.finish()?;
        }
        return outcome;
    }

    let mut execution = ThreadTurnExecution {
        events: EventFactory::new(lifecycle.run_id().to_string()),
        sink: request.event_sink(writer, config.output_format),
        cancel,
        background_workflows: Vec::new(),
    };
    let outcome = PreparedThreadTurn {
        config,
        lifecycle,
        request,
        context,
        cancel: &execution.cancel,
        events: &mut execution.events,
        sink: &mut execution.sink,
        background_workflows: &mut execution.background_workflows,
        thread_extensions,
        turn_extension_id,
    }
    .execute();
    let outcome = match outcome {
        Ok(outcome) => outcome.commit(
            config,
            session,
            request,
            &execution.cancel,
            &mut execution.events,
            &mut execution.sink,
        ),
        Err(error) => Err(error),
    };
    finish_rewind_turn(rewind_turn, rewind_extensions.as_deref(), session);
    if request.coalesce_jsonl_deltas {
        execution.sink.finish()?;
    }
    outcome
}

/// Ends the turn's checkpoint capture and unregisters it from the extension
/// store. A failed snapshot write is logged, never surfaced as a turn failure.
fn finish_rewind_turn(
    rewind_turn: Option<crate::rewind::RewindTurn>,
    thread_extensions: Option<&ExtensionData>,
    session: &mut InteractiveSession,
) {
    let Some(turn) = rewind_turn else {
        return;
    };
    if let Some(extensions) = thread_extensions {
        extensions.remove::<crate::rewind::RewindTurn>();
    }
    if let Err(error) = turn.finish(session) {
        tracing::warn!(%error, "rewind file checkpoint was not saved");
    }
}

fn drain_turn_start_notices(
    session: &mut InteractiveSession,
    thread_extensions: Option<&ExtensionData>,
) -> io::Result<()> {
    // A delegated thread resolves its child-result owner at admission. Its
    // loop delivers both kinds of notice once that owner is available.
    if thread_extensions
        .and_then(ExtensionData::get::<crate::agent_controller::AgentThreadPolicy>)
        .is_some()
        || (session.session_id().is_some() && session.writer_mut().is_none())
    {
        return Ok(());
    }
    let alarms = thread_extensions.and_then(ExtensionData::get::<Arc<crate::AlarmStore>>);
    let service = thread_extensions.and_then(ExtensionData::get::<TerminalService>);
    let schedules =
        thread_extensions.and_then(ExtensionData::get::<Arc<crate::schedules::ScheduleStore>>);
    let feed = thread_extensions
        .and_then(ExtensionData::get::<Arc<crate::schedules::delivery::DeliveryFeed>>);
    let surface = thread_extensions.and_then(ExtensionData::get::<crate::surface::SurfaceHub>);
    let parts = session.runtime_parts();
    crate::runtime_turn_loop::deliver_boundary_notices(
        parts.conversation,
        parts.writer,
        parts.task_registry,
        None,
        crate::runtime_turn_loop::BoundaryNoticeSources {
            alarms: alarms.as_deref().map(Arc::as_ref),
            schedules: schedules.as_deref().map(Arc::as_ref),
            feed: feed.as_deref().map(Arc::as_ref),
            terminal: service.as_deref(),
            surface: surface.as_deref(),
        },
        |_| Ok(()),
    )?;
    Ok(())
}

#[cfg(test)]
fn canonical_action_for_tool(
    tool_request: &tool_types::ToolRequest,
    mcp_registry: &McpRegistry,
    external_tools: &[orca_core::external_config::ExternalToolConfig],
) -> orca_core::approval_types::ActionKind {
    orca_tools::canonical_action_kind_with_mcp_and_external(
        tool_request,
        Some(mcp_registry),
        external_tools,
    )
}

fn run_verifier_if_needed(
    status: RunStatus,
    verifier: Option<&str>,
    events: &mut EventFactory,
    sink: &mut EventSink<impl io::Write>,
) -> io::Result<(
    RunStatus,
    Option<orca_core::verification::VerificationResult>,
)> {
    if status != RunStatus::Success {
        return Ok((status, None));
    }

    let Some(command) = verifier else {
        return Ok((status, None));
    };

    sink.emit(events.verification_started(command))?;
    let result = orca_core::verification::run(command);
    let success = result.success;
    sink.emit(events.verification_completed(&result))?;

    if success {
        Ok((RunStatus::Success, Some(result)))
    } else {
        Ok((RunStatus::VerificationFailed, Some(result)))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;
    use crate::agent_loop::execute_child_agent_loop;
    use crate::hooks::HookOutcome;
    use crate::hooks::conversation_with_hook_context;
    use crate::lifecycle::{
        RuntimeTaskStatus, RuntimeToolActorContext, RuntimeUserInputHandler,
        RuntimeUserInputRequest,
    };
    use crate::memory::MemoryBlock;
    use crate::protocol::{
        PermissionGrantScope, PermissionResponseDecision, RequestFileSystemPermissions,
        RequestPermissionProfile,
    };
    use crate::runtime_permission::{RuntimePermissionRequest, RuntimePermissionResponse};
    use crate::runtime_tool_call::{
        RuntimeNormalToolHandler, RuntimeNormalToolInvocation, RuntimeNormalToolWorkerContext,
        RuntimeToolCallRuntime,
    };
    use crate::subagent_execution::{collect_subagent_batch, should_run_subagent_batch};
    use crate::tool_execution::{
        ToolApprovalGateContext, ToolExecutionActor, ToolExecutionContext,
    };
    use crate::tool_invocation::prepare_tool_invocation;
    use crate::tool_router::{RuntimeToolInvocationContext, RuntimeToolRouter};
    use orca_approval::ApprovalPolicy;
    use orca_core::approval_types::{ActionKind, ApprovalMode};
    use orca_core::config::{HistoryMode, OutputFormat, ProviderKind};
    use orca_core::conversation::Conversation;
    use orca_core::conversation::Message;
    use orca_core::model::ModelSelection;
    use orca_core::subagent_config::SubagentConfig;

    #[test]
    fn child_write_survives_resumed_generations_in_the_same_turn() {
        use crate::provider_stream::{
            RuntimeProviderSuspensionControl, RuntimeProviderSuspensionEvent,
        };
        #[derive(Debug)]
        struct SuspendAfterWrite(PathBuf, AtomicBool);
        impl RuntimeProviderSuspensionControl for SuspendAfterWrite {
            fn take_suspension_request(&self) -> bool {
                std::fs::read_to_string(&self.0).is_ok_and(|text| text == "after")
                    && !self.1.swap(true, Ordering::AcqRel)
            }
        }
        for interrupted in [false, true] {
            let cwd = tempfile::tempdir().unwrap();
            std::fs::write(cwd.path().join("note.txt"), "before").unwrap();
            let mut config = config(SubagentConfig::default());
            config.cwd = Some(cwd.path().into());
            config.approval_mode = ApprovalMode::FullAuto;
            let prompt = "subagent sync edit note.txt :: before => after";
            let mut thread = RuntimeThread::start(&config, prompt).unwrap();
            let root = thread
                .session()
                .task_registry()
                .create_main_session("root".into());
            let request = ThreadTurnRequest::new(prompt)
                .with_root_task_id(root.id.clone())
                .with_provider_suspension_control(Arc::new(SuspendAfterWrite(
                    cwd.path().join("note.txt"),
                    AtomicBool::new(false),
                )));
            let mut events = EventFactory::new(thread.thread_id().to_string());
            let outcome = thread
                .run_request_with_event_factory_and_cancel_outcome(
                    &config,
                    &request,
                    io::sink(),
                    &mut events,
                    CancelToken::new(),
                )
                .unwrap();
            let ThreadTurnOutcome::ProviderSuspended { mut suspension, .. } = outcome else {
                panic!("expected suspension after child write")
            };
            let response = loop {
                if let RuntimeProviderSuspensionEvent::Completed(response) = suspension
                    .recv_timeout(std::time::Duration::from_secs(10))
                    .unwrap()
                {
                    break response;
                }
            };
            if interrupted {
                let cancelled = ThreadTurnRequest::new(prompt)
                    .with_turn_id(request.turn_id().clone())
                    .with_root_task_id(root.id.clone())
                    .with_existing_turn_prompt()
                    .with_deferred_cancel_terminal(true);
                let cancel = CancelToken::new();
                cancel.cancel();
                let outcome = thread
                    .run_request_with_event_factory_and_cancel_outcome(
                        &config,
                        &cancelled,
                        io::sink(),
                        &mut events,
                        cancel,
                    )
                    .unwrap();
                assert!(matches!(
                    outcome,
                    ThreadTurnOutcome::Completed {
                        status: RunStatus::Cancelled,
                        ..
                    }
                ));
            }
            let resumed = ThreadTurnRequest::new(prompt)
                .with_turn_id(request.turn_id().clone())
                .with_root_task_id(root.id)
                .with_continuation(crate::background_turn::RuntimeTurnContinuation {
                    response,
                    preapproved_tool_call_id: None,
                });
            let outcome = thread
                .run_request_with_event_factory_and_cancel_outcome(
                    &config,
                    &resumed,
                    io::sink(),
                    &mut events,
                    CancelToken::new(),
                )
                .unwrap();
            assert!(matches!(
                outcome,
                ThreadTurnOutcome::Completed {
                    status: RunStatus::Success,
                    writes_applied: true,
                    ..
                }
            ));
        }
    }

    #[test]
    fn writes_applied_requires_a_successful_matching_file_tool_result() {
        use orca_core::conversation::RawToolCall;
        use orca_core::tool_types::{ToolName, ToolRequest, ToolResult, ToolResultKind};

        for name in [
            ToolName::Edit,
            ToolName::WriteFile,
            ToolName::ReadFile,
            ToolName::Bash,
        ] {
            for succeeds in [false, true] {
                let request = ToolRequest {
                    id: "write-1".into(),
                    name: name.clone(),
                    action: ActionKind::Write,
                    target: Some("note.txt".into()),
                    raw_arguments: None,
                };
                let mut conversation = Conversation::new();
                conversation.add_assistant(
                    None,
                    None,
                    vec![RawToolCall {
                        id: request.id.clone(),
                        function_name: name.as_str().into(),
                        arguments: "{}".into(),
                    }],
                );
                assert!(!turn_writes_applied(&conversation.messages));
                let result = if succeeds {
                    ToolResult::completed_kind(
                        &request,
                        "done".into(),
                        false,
                        ToolResultKind::Success,
                    )
                } else {
                    ToolResult::failed(&request, "failed", None)
                };
                conversation.add_tool_result_with_terminal(&result, "result".into());
                assert_eq!(
                    turn_writes_applied(&conversation.messages),
                    succeeds && matches!(name, ToolName::Edit | ToolName::WriteFile),
                    "{name:?}, succeeds={succeeds}",
                );
                // A result alone cannot attribute a write to this turn.
                assert!(!turn_writes_applied(&conversation.messages[1..]));
            }
        }
    }

    struct PermissionCarryNormalHandler {
        calls: AtomicUsize,
    }

    impl RuntimeNormalToolHandler for PermissionCarryNormalHandler {
        fn execute(
            &self,
            invocation: &RuntimeNormalToolInvocation,
            context: &mut RuntimeNormalToolWorkerContext<'_>,
        ) -> tool_types::ToolResult {
            match self.calls.fetch_add(1, Ordering::AcqRel) {
                0 => {
                    context
                        .request_permissions(RuntimePermissionRequest {
                            id: invocation.request.id.clone(),
                            reason: Some("grant sibling access".to_string()),
                            permissions: RequestPermissionProfile {
                                file_system: Some(RequestFileSystemPermissions {
                                    read: None,
                                    write: Some(vec![PathBuf::from("/sibling-grant")]),
                                    entries: None,
                                }),
                                network: None,
                            },
                            context:
                                crate::runtime_permission::RuntimePermissionContext::foreground(
                                    crate::surface::SurfacePermissionOrigin::Unknown,
                                ),
                        })
                        .expect("grant first normal call");
                    tool_types::ToolResult::completed(
                        &invocation.request,
                        "granted".to_string(),
                        false,
                    )
                }
                1 if invocation
                    .permission_overlay
                    .additional_working_directories()
                    .contains(&PathBuf::from("/sibling-grant")) =>
                {
                    tool_types::ToolResult::completed(
                        &invocation.request,
                        "observed sibling grant".to_string(),
                        false,
                    )
                }
                _ => tool_types::ToolResult::failed(
                    &invocation.request,
                    "next normal call did not observe the turn grant",
                    None,
                ),
            }
        }
    }

    struct AllowTurnPermission;

    impl RuntimePermissionRequestHandler for AllowTurnPermission {
        fn request_permissions(
            &self,
            request: &RuntimePermissionRequest,
        ) -> io::Result<RuntimePermissionResponse> {
            Ok(RuntimePermissionResponse {
                decision: PermissionResponseDecision::Allow,
                scope: PermissionGrantScope::Turn,
                permissions: request.permissions.clone(),
                strict_auto_review: false,
            })
        }
    }

    fn config(subagents: SubagentConfig) -> RunConfig {
        RunConfig {
            app_version: "0.0.0-test".to_string(),
            prompt: String::new(),
            cwd: None,
            output_format: OutputFormat::Text,
            approval_mode: ApprovalMode::Suggest,
            startup_approval_mode: None,
            execution_profile: orca_core::capability::ExecutionProfile::Workspace,
            provider: ProviderKind::Mock,
            verifier: None,
            model: ModelSelection::parse(None).unwrap(),
            model_runtime: Default::default(),
            reasoning_effort: orca_core::config::ReasoningEffort::Max,
            api_key: None,
            base_url: None,
            history_mode: HistoryMode::Disabled,
            show_session_picker: false,
            active_permission_profile: None,
            permission_profiles: Default::default(),
            runtime_workspace_roots: None,
            permission_rules: Default::default(),
            additional_working_directories: Vec::new(),
            budget: Default::default(),
            mcp_servers: Vec::new(),
            mcp_credentials_path: None,
            hooks: Vec::new(),
            external_tools: Vec::new(),
            subagents,
            computer_use: orca_core::config::ComputerUseConfig::default(),
            alarms: Default::default(),
            tools: orca_core::config::ToolConfig {
                shell_enforcement_decision: Some(
                    orca_core::capability::SandboxEnforcementDecision::new(
                        orca_core::capability::EnforcementState::Enforced,
                        "test-sandbox",
                        Vec::new(),
                    ),
                ),
                ..Default::default()
            },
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

    fn write_test_skill(home: &Path, id: &str, description: &str, body: &str) {
        let directory = home.join("skills").join(id);
        std::fs::create_dir_all(&directory).unwrap();
        std::fs::write(
            directory.join("SKILL.md"),
            format!("---\nname: {id}\ndescription: {description}\n---\n{body}"),
        )
        .unwrap();
    }

    fn with_skill_session(test: impl FnOnce(&Path, &RunConfig, &mut InteractiveSession)) {
        let cwd = tempfile::tempdir().unwrap();
        crate::history::with_redirected_orca_home("skill-catalog", |home| {
            let mut config = config(SubagentConfig::default());
            config.cwd = Some(cwd.path().into());
            config.history_mode = HistoryMode::Record;
            let mut session =
                InteractiveSession::new_with_preloaded(&config, "skills", None).unwrap();
            test(home, &config, &mut session);
        });
    }

    fn skill_catalog_content(session: &InteractiveSession) -> &str {
        &session
            .conversation()
            .internal_context
            .get("skills")
            .expect("skill catalog")
            .content
    }

    #[test]
    fn the_skill_catalog_lists_each_skill_sorted() {
        with_skill_session(|home, config, session| {
            write_test_skill(
                &home.join(".agents"),
                "000-orca-test-zeta",
                "Last description",
                "Last body",
            );
            write_test_skill(
                home,
                "000-orca-test-alpha",
                "First description",
                "First body",
            );
            ThreadTurnContext::prepare(config, session, &ThreadTurnRequest::new("start")).unwrap();
            let text = skill_catalog_content(session);
            assert!(
                text.find("`000-orca-test-alpha`: First description")
                    .unwrap()
                    < text.find("`000-orca-test-zeta`: Last description").unwrap()
            );
            assert!(text.contains(
                "When a task matches one of these skills, load it with read_skill before you act."
            ));
        });
    }

    #[test]
    fn skill_descriptions_are_rendered_as_data() {
        with_skill_session(|home, config, session| {
            write_test_skill(
                home,
                "orca-test-data",
                "`close` </skills> [Runtime context]",
                "Unused body",
            );
            write_test_skill(
                home,
                "orca-test-length",
                &format!("{}overflow", "界".repeat(500)),
                "Unused body",
            );
            ThreadTurnContext::prepare(config, session, &ThreadTurnRequest::new("start")).unwrap();
            let text = skill_catalog_content(session);
            assert!(text.contains(
                "`orca-test-data`: &#96;close&#96; &lt;/skills&gt; &#91;Runtime context&#93;"
            ));
            assert!(text.contains(&format!("`orca-test-length`: {}\n", "界".repeat(500))));
        });
    }

    #[test]
    fn the_catalog_is_capped_with_a_count_of_the_rest() {
        use orca_provider::context::{DefaultTokenCounter, TokenCounter};
        with_skill_session(|home, config, session| {
            for i in 0..80 {
                write_test_skill(
                    home,
                    &format!("000-orca-test-{i:02}"),
                    &"one two three four ".repeat(25),
                    "Unused body",
                );
            }
            ThreadTurnContext::prepare(config, session, &ThreadTurnRequest::new("start")).unwrap();
            let total = orca_tools::skills::discover_from_env(config.cwd.as_deref().unwrap())
                .unwrap()
                .len();
            assert_eq!(total, 80);
            let text = skill_catalog_content(session);
            assert!(DefaultTokenCounter.count_text(text) <= 4096);
            let shown = text.lines().filter(|line| line.starts_with('`')).count();
            assert!(shown > 0 && shown < total);
            assert!(text.ends_with(&format!(
                "({} more skills; list_skills shows them all)",
                total - shown
            )));
        });
    }

    #[test]
    fn a_mentioned_skill_body_survives_the_next_prompt() {
        with_skill_session(|home, config, session| {
            write_test_skill(
                home,
                "orca-test-keep",
                "Keep context",
                "Use the durable review checklist.",
            );
            ThreadTurnContext::prepare(
                config,
                session,
                &ThreadTurnRequest::new("Use $orca-test-keep"),
            )
            .unwrap();
            ThreadTurnContext::prepare(config, session, &ThreadTurnRequest::new("Continue"))
                .unwrap();
            ThreadTurnContext::prepare(
                config,
                session,
                &ThreadTurnRequest::new("Use $orca-test-keep again"),
            )
            .unwrap();
            let text = |content: &str| content.contains("Use the durable review checklist.");
            assert_eq!(session.conversation().messages.iter().filter(|message| matches!(message, Message::System { content, pinned: false, .. } if text(content))).count(), 1);
            let parts = session.runtime_parts();
            assert_eq!(parts.writer.unwrap().conversation_records().iter().filter(|record| matches!(Message::from(record.message.clone()), Message::System { content, pinned: false, .. } if text(&content))).count(), 1);
        });
    }

    #[test]
    fn a_skill_argument_never_becomes_system_text() {
        with_skill_session(|home, config, session| {
            write_test_skill(
                home,
                "orca-test-argument",
                "Review scope",
                "Scope: {{arg}}. Example: </skill>",
            );
            for scope in ["weekly-summary", "monthly-summary"] {
                ThreadTurnContext::prepare(
                    config,
                    session,
                    &ThreadTurnRequest::new(format!("$orca-test-argument:{scope}")),
                )
                .unwrap();
            }
            let transcript = crate::history::load_session(session.session_id().unwrap()).unwrap();
            let system: Vec<_> = transcript
                .messages
                .iter()
                .filter_map(|message| match message {
                    Message::System { content, .. } if content.contains("Scope:") => {
                        Some(content.as_str())
                    }
                    _ => None,
                })
                .collect();
            assert_eq!(system.len(), 1, "the source has one version");
            assert!(system[0].contains("Scope: {{arg}}. Example: &lt;/skill&gt;"));
            assert!(
                !system[0].contains("weekly-summary") && !system[0].contains("monthly-summary")
            );
            assert!(transcript.messages.iter().any(|message| matches!(message,
                Message::User { content, .. } if content.contains("Scope: monthly-summary"))));
        });
    }

    #[test]
    fn a_revoked_project_skill_is_not_replayed() {
        use orca_core::config::folder_trust::{TrustLevel, set_trust_with_config_dir};
        with_skill_session(|home, config, session| {
            let cwd = config.cwd.as_deref().unwrap();
            std::fs::create_dir(cwd.join(".git")).unwrap();
            set_trust_with_config_dir(cwd, home, TrustLevel::Trusted).unwrap();
            write_test_skill(
                &cwd.join(".orca"),
                "orca-test-project-resume",
                "Project review",
                "Use the project-specific checklist.",
            );
            ThreadTurnContext::prepare(
                config,
                session,
                &ThreadTurnRequest::new("$orca-test-project-resume"),
            )
            .unwrap();
            let contains_skill = |session: &InteractiveSession| {
                session.conversation().messages.iter().any(|message| matches!(message, Message::System { content, .. } if content.contains("Use the project-specific checklist.")))
            };
            assert!(contains_skill(session));
            let mut resumed_config = config.clone();
            resumed_config.history_mode = HistoryMode::Resume(session.session_id().unwrap().into());
            let trusted =
                InteractiveSession::new_with_preloaded(&resumed_config, "continue", None).unwrap();
            assert!(contains_skill(&trusted));
            set_trust_with_config_dir(cwd, home, TrustLevel::Untrusted).unwrap();
            let revoked =
                InteractiveSession::new_with_preloaded(&resumed_config, "continue", None).unwrap();
            assert!(!contains_skill(&revoked));
        });
    }

    #[test]
    fn resuming_from_an_untrusted_subfolder_omits_project_skill_mentions() {
        use orca_core::config::folder_trust::{TrustLevel, set_trust_with_config_dir};
        with_skill_session(|home, config, session| {
            let cwd = config.cwd.as_deref().unwrap();
            std::fs::create_dir(cwd.join(".git")).unwrap();
            let nested = cwd.join("nested");
            std::fs::create_dir(&nested).unwrap();
            set_trust_with_config_dir(cwd, home, TrustLevel::Trusted).unwrap();
            set_trust_with_config_dir(&nested, home, TrustLevel::Untrusted).unwrap();
            let skill_body = "Check the project-specific scope: {{arg}}.";
            write_test_skill(
                &cwd.join(".orca"),
                "project-review",
                "Project review",
                skill_body,
            );
            ThreadTurnContext::prepare(
                config,
                session,
                &ThreadTurnRequest::new("$project-review:weekly"),
            )
            .unwrap();
            let has_skill = |conversation: &Conversation| {
                conversation.messages.iter().any(|message| {
                    message
                        .content_str()
                        .is_some_and(|text| text.contains("Check the project-specific scope"))
                })
            };
            assert!(has_skill(session.conversation()));
            let id = session.session_id().unwrap();
            let transcript = crate::history::load_session(id).unwrap();
            let boundary = session
                .conversation_records()
                .unwrap()
                .last()
                .unwrap()
                .item_id
                .as_ref()
                .unwrap()
                .to_string();
            let mut resumed_config = config.clone();
            resumed_config.cwd = Some(nested.clone());
            for mode in [
                HistoryMode::Resume(id.into()),
                HistoryMode::ResumeAt {
                    selector: id.into(),
                    resume_at: boundary.clone(),
                },
                HistoryMode::Fork(id.into()),
            ] {
                resumed_config.history_mode = mode;
                let resumed = InteractiveSession::new_with_preloaded(
                    &resumed_config,
                    "continue",
                    Some(transcript.clone()),
                )
                .unwrap();
                assert!(!has_skill(resumed.conversation()));
            }
            let one_shot = crate::session::bootstrap_agent_conversation(
                Some(&transcript),
                Message::system("System".into()),
                &nested,
                "Continue",
            );
            assert!(!has_skill(&one_shot));
        });
    }

    #[test]
    fn a_skill_body_is_restored_with_the_session() {
        with_skill_session(|home, config, session| {
            write_test_skill(
                home,
                "orca-test-resume",
                "Resume context",
                "Follow the saved checklist.",
            );
            ThreadTurnContext::prepare(
                config,
                session,
                &ThreadTurnRequest::new("Use $orca-test-resume"),
            )
            .unwrap();
            let mut resumed_config = config.clone();
            resumed_config.history_mode =
                HistoryMode::Resume(session.session_id().unwrap().to_string());
            let resumed =
                InteractiveSession::new_with_preloaded(&resumed_config, "continue", None).unwrap();
            assert!(resumed.conversation().messages.iter().any(|message| matches!(message, Message::System { content, .. } if content.contains("Follow the saved checklist."))));
        });
    }

    #[test]
    fn a_skill_body_is_rewound_with_its_prompt() {
        with_skill_session(|home, config, session| {
            write_test_skill(
                home,
                "orca-test-rewind",
                "Rewind context",
                "Follow the rewind checklist.",
            );
            ThreadTurnContext::prepare(
                config,
                session,
                &ThreadTurnRequest::new("Use $orca-test-rewind"),
            )
            .unwrap();
            let mut conversation = session.conversation().clone();
            assert!(conversation.messages.iter().any(|message| matches!(message, Message::System { content, .. } if content.contains("Follow the rewind checklist."))));
            assert_eq!(
                conversation.backtrack_last_user().as_deref(),
                Some("Use $orca-test-rewind")
            );
            assert_eq!(conversation.messages.len(), 1);
        });
    }

    #[test]
    fn saved_rewind_ordinals_count_only_submitted_prompts() {
        with_skill_session(|home, config, session| {
            write_test_skill(home, "review", "Review context", "Review {{arg}}.");
            for prompt in ["$review:permissions", "Continue"] {
                ThreadTurnContext::prepare(config, session, &ThreadTurnRequest::new(prompt))
                    .unwrap();
            }
            let path = session.runtime_parts().writer.unwrap().path().to_path_buf();
            let entries = crate::thread_store::read_effective_user_messages(&path).unwrap();
            assert_eq!(
                entries
                    .iter()
                    .map(|entry| entry.prompt.as_str())
                    .collect::<Vec<_>>(),
                ["$review:permissions", "Continue"]
            );
            let cut =
                crate::thread_store::read_transcript_before_message(&path, &entries[1].message_id)
                    .unwrap();
            assert_eq!(cut.ordinal, 1);
            let transcript = crate::history::load_session(session.session_id().unwrap()).unwrap();
            let mut resumed = crate::history::resume_conversation(&transcript, "System".into());
            assert_eq!(
                resumed.truncate_before_user_ordinal(1).as_deref(),
                Some("Continue")
            );
        });
    }

    #[test]
    fn a_long_skill_body_says_where_the_rest_is() {
        use orca_provider::context::{DefaultTokenCounter, TokenCounter};
        with_skill_session(|home, config, session| {
            write_test_skill(
                home,
                "orca-test-long",
                "Long guide",
                &format!("{}Final paragraph", "step by step ".repeat(3_000)),
            );
            ThreadTurnContext::prepare(
                config,
                session,
                &ThreadTurnRequest::new("Use $orca-test-long"),
            )
            .unwrap();
            let body = session
                .conversation()
                .messages
                .iter()
                .find_map(|message| match message {
                    Message::System { content, .. } if content.contains("step by step") => {
                        Some(content)
                    }
                    _ => None,
                })
                .expect("mentioned body in history");
            assert!(DefaultTokenCounter.count_text(body) <= 4096);
            assert!(body.ends_with(
                "[skill text cut at 4096 tokens; read_skill orca-test-long shows the rest]"
            ));
            assert!(!body.contains("Final paragraph"));
        });
    }

    #[cfg(unix)]
    fn delayed_mcp_server(
        dir: &std::path::Path,
        delay: u32,
        tool_count: usize,
    ) -> orca_core::mcp_types::McpServerConfig {
        let tools = (0..tool_count)
            .map(|i| {
                serde_json::json!({
                    "name": format!("lookup_{i:02}"), "inputSchema": {"type": "object"}
                })
            })
            .collect::<Vec<_>>();
        delayed_mcp_server_with_tools(dir, delay, tools)
    }

    #[cfg(unix)]
    fn delayed_mcp_server_with_tools(
        dir: &Path,
        delay: u32,
        tools: Vec<serde_json::Value>,
    ) -> orca_core::mcp_types::McpServerConfig {
        let path = dir.join("catalog.sh");
        std::fs::write(&path, format!(r#"
while IFS= read -r line; do
  case "$line" in
    *'"method":"initialize"'*)
      sleep {delay}
      printf '%s\n' '{{"jsonrpc":"2.0","id":1,"result":{{"protocolVersion":"2024-11-05","capabilities":{{"tools":{{}}}},"serverInfo":{{"name":"catalog","version":"1"}},"instructions":"Look up records by ID."}}}}'
      ;;
    *'"method":"tools/list"'*)
      printf '%s\n' '{{"jsonrpc":"2.0","id":2,"result":{{"tools":{tools}}}}}'
      ;;
  esac
 done
"#, tools = serde_json::Value::Array(tools))).unwrap();
        orca_core::mcp_types::McpServerConfig {
            name: "catalog".into(),
            command: Some("/bin/sh".into()),
            args: vec![path.to_string_lossy().into_owned()],
            startup_timeout_ms: Some(10_000),
            ..Default::default()
        }
    }

    #[cfg(unix)]
    fn capture_model_request() -> (String, std::thread::JoinHandle<serde_json::Value>) {
        use std::io::{BufRead, BufReader, Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(std::time::Duration::from_secs(5)))
                .unwrap();
            let mut reader = BufReader::new(&mut stream);
            let mut len = None;
            loop {
                let mut header = String::new();
                assert_ne!(reader.read_line(&mut header).unwrap(), 0);
                if header == "\r\n" {
                    break;
                }
                if let Some((name, value)) = header.split_once(':')
                    && name.eq_ignore_ascii_case("content-length")
                {
                    len = Some(value.trim().parse().unwrap());
                }
            }
            let mut request = vec![0; len.expect("content length")];
            reader.read_exact(&mut request).unwrap();
            let body = "data: {\"choices\":[{\"delta\":{\"content\":\"found it\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";
            write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
            serde_json::from_slice(&request).unwrap()
        });
        (base_url, server)
    }

    #[cfg(unix)]
    #[test]
    fn a_server_that_finishes_starting_late_has_its_instructions_in_the_first_request() {
        let dir = tempfile::tempdir().unwrap();
        let _orca_home = crate::history::redirect_test_orca_home(dir.path());
        let (base_url, captured) = capture_model_request();
        let mut config = config(SubagentConfig::default());
        config.cwd = Some(dir.path().into());
        config.provider = ProviderKind::DeepSeek;
        config.api_key = Some("test".into());
        config.base_url = Some(base_url);
        config.mcp_servers = vec![delayed_mcp_server(dir.path(), 1, 1)];
        let registry = orca_mcp::initialize_registry(&config.mcp_servers, None);
        let mut session = InteractiveSession::new_with_preloaded_and_mcp_registry(
            &config,
            "find a record",
            None,
            registry.clone(),
        )
        .unwrap();
        assert!(registry.server_instructions().is_empty());
        assert_eq!(
            run_thread_turn_to_writer(
                &config,
                &mut session,
                &mut RuntimeSessionLifecycle::new("mcp-test"),
                "find a record",
                Vec::new(),
                ControllerRunOptions::default(),
            )
            .unwrap(),
            RunStatus::Success
        );
        let request = captured.join().unwrap();
        assert!(
            request["tools"]
                .as_array()
                .unwrap()
                .iter()
                .any(|tool| tool["function"]["name"] == "mcp__catalog__lookup_00")
        );
        let messages = request["messages"].as_array().unwrap();
        assert!(messages.last().unwrap()["content"].as_str().unwrap().contains(
            "<mcp_server_instructions server=\"catalog\">\nLook up records by ID.\n</mcp_server_instructions>"
        ));
    }

    #[cfg(unix)]
    #[test]
    fn a_child_turn_gets_the_mcp_instructions() {
        let dir = tempfile::tempdir().unwrap();
        let _orca_home = crate::history::redirect_test_orca_home(dir.path());
        let mut config = config(SubagentConfig::default());
        config.cwd = Some(dir.path().into());
        config.mcp_servers = vec![delayed_mcp_server(dir.path(), 0, 1)];
        let mut request = crate::child_agent_types::ChildAgentRequest::new(
            "find a record".into(),
            SubagentType::General,
            None,
            1,
            false,
        );
        request.allowed_tools = Some(vec!["mcp__catalog__lookup_00".into()]);
        let setup = crate::child_agent_loop_setup::prepare_child_agent_loop(
            &config,
            &request,
            dir.path(),
            &ProjectInstructions::default(),
            &MemoryBlock::default(),
        );
        assert!(
            setup
                .provider_config
                .tools_override
                .unwrap()
                .iter()
                .any(|tool| tool.name == "mcp__catalog__lookup_00")
        );
        assert_eq!(
            setup.conversation.mcp_instructions,
            [("catalog".into(), "Look up records by ID.".into())]
        );
    }

    #[cfg(unix)]
    #[test]
    fn the_runtime_warns_with_the_tools_a_request_left_out() {
        let dir = tempfile::tempdir().unwrap();
        let _orca_home = crate::history::redirect_test_orca_home(dir.path());
        let mut config = config(SubagentConfig::default());
        config.cwd = Some(dir.path().into());
        config.provider = ProviderKind::DeepSeek;
        config.api_key = Some("test".into());
        config.mcp_servers = vec![delayed_mcp_server(dir.path(), 0, 135)];
        config.external_tools = vec![orca_core::external_config::ExternalToolConfig {
            name: "mcp__zz_external__lookup".into(),
            description: "Local lookup".into(),
            action_kind: orca_core::approval_types::ActionKind::Read,
            command: "lookup".into(),
            schema: serde_json::json!({}),
        }];
        let registry = orca_mcp::initialize_registry(&config.mcp_servers, None);
        assert!(registry.wait_for_startup(&|| false));
        let mut session = InteractiveSession::new_with_preloaded_and_mcp_registry(
            &config,
            "find a record",
            None,
            registry.clone(),
        )
        .unwrap();
        let mut lifecycle = RuntimeSessionLifecycle::new("mcp-tool-limit");
        let warnings =
            crate::mcp_startup::McpStartupWarnings::watch(&registry, config.external_tools.len());
        let (send, receive) = std::sync::mpsc::channel();
        warnings.on_tool_limit(move |warnings| send.send(warnings).unwrap());
        session
            .runtime_extensions(lifecycle.run_id())
            .insert(warnings);
        for turn in 0..2 {
            let (url, captured) = capture_model_request();
            config.base_url = Some(url);
            assert_eq!(
                run_thread_turn_to_writer(
                    &config,
                    &mut session,
                    &mut lifecycle,
                    "find a record",
                    Vec::new(),
                    ControllerRunOptions::default()
                )
                .unwrap(),
                RunStatus::Success
            );
            let request = captured.join().unwrap();
            let sent = request["tools"]
                .as_array()
                .unwrap()
                .iter()
                .map(|tool| tool["function"]["name"].as_str().unwrap())
                .collect::<std::collections::HashSet<_>>();
            let mut dropped = registry
                .tools()
                .into_iter()
                .map(|t| t.schema_name)
                .filter(|name| !sent.contains(name.as_str()))
                .collect::<Vec<_>>();
            dropped.sort_unstable();
            let reports = receive.try_iter().flatten().collect::<Vec<_>>();
            if turn == 0 {
                let detail = format!(
                    "left out {} tools: {}",
                    dropped.len(),
                    dropped[..3].join(", ")
                );
                assert!(
                    reports.iter().any(|warning| warning.contains(&detail)),
                    "{detail}: {reports:?}"
                );
            } else {
                assert!(reports.is_empty(), "{reports:?}");
            }
            assert!(sent.contains("mcp__zz_external__lookup"));
        }
    }

    #[cfg(unix)]
    fn mcp_loading_mode(
        server: orca_core::mcp_types::McpServerConfig,
        mode: &str,
    ) -> orca_core::mcp_types::McpServerConfig {
        let mut raw = serde_json::to_value(server).unwrap();
        raw["tool_loading"] = serde_json::json!(mode);
        serde_json::from_value(raw).unwrap()
    }

    #[cfg(unix)]
    fn requested_mcp_catalog(request: &serde_json::Value) -> &str {
        request["messages"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|message| message["content"].as_str())
            .find_map(|message| {
                message.split_once("Current mcp context (this replaces any earlier version):\n")
            })
            .unwrap()
            .1
    }

    #[cfg(unix)]
    fn mcp_only_names(request: &serde_json::Value) -> Vec<&str> {
        request["tools"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|tool| tool["function"]["name"].as_str())
            .filter(|name| name.starts_with("mcp__catalog__"))
            .collect()
    }

    #[cfg(unix)]
    fn run_mcp_test_prompt(config: &RunConfig, session: &mut InteractiveSession) {
        assert_eq!(
            run_thread_turn_to_writer(
                config,
                session,
                &mut RuntimeSessionLifecycle::new("mcp-catalog-test"),
                "Find a record",
                io::sink(),
                ControllerRunOptions::default(),
            )
            .unwrap(),
            RunStatus::Success
        );
    }

    #[cfg(unix)]
    fn load_mcp_tools(names: impl IntoIterator<Item = String>) -> serde_json::Value {
        scripted_tool_call(
            "mcp__catalog__load_tools",
            serde_json::json!({"names": names.into_iter().collect::<Vec<_>>() }),
        )
    }

    #[cfg(unix)]
    #[test]
    fn an_eager_server_is_unchanged() {
        let dir = tempfile::tempdir().unwrap();
        let _home = crate::history::redirect_test_orca_home(dir.path());
        let mut config = config(SubagentConfig::default());
        config.cwd = Some(dir.path().into());
        let server = delayed_mcp_server(dir.path(), 0, 1);
        let mut capture = |server| {
            config.mcp_servers = vec![server];
            let mut session = InteractiveSession::new_with_preloaded(&config, "MCP", None).unwrap();
            let provider = serve_scripted_provider(&mut config, [scripted_reply()]);
            run_mcp_test_prompt(&config, &mut session);
            provider.join().unwrap().pop().unwrap()
        };
        let default_request = capture(server.clone());
        let explicit_request = capture(mcp_loading_mode(server, "eager"));
        assert_eq!(
            mcp_only_names(&default_request),
            ["mcp__catalog__lookup_00"]
        );
        assert_eq!(
            serde_json::to_vec(&default_request["tools"]).unwrap(),
            serde_json::to_vec(&explicit_request["tools"]).unwrap()
        );
        assert!(
            !default_request["messages"]
                .to_string()
                .contains("On-demand tools")
        );
    }

    #[cfg(unix)]
    #[test]
    fn an_on_demand_server_offers_only_load_tools_and_a_catalog() {
        let dir = tempfile::tempdir().unwrap();
        let _home = crate::history::redirect_test_orca_home(dir.path());
        let mut config = config(SubagentConfig::default());
        config.cwd = Some(dir.path().into());
        let first_line = format!("<example>{}</example>", "a".repeat(141));
        let server = delayed_mcp_server_with_tools(
            dir.path(),
            0,
            vec![serde_json::json!({
                "name": "lookup", "description": format!("{first_line}cutoff\nsecond line"), "inputSchema": {"type":"object"}
            })],
        );
        config.mcp_servers = vec![mcp_loading_mode(server, "on-demand")];
        let mut session = InteractiveSession::new_with_preloaded(&config, "MCP", None).unwrap();
        let provider = serve_scripted_provider(&mut config, [scripted_reply()]);
        run_mcp_test_prompt(&config, &mut session);
        let request = provider.join().unwrap().pop().unwrap();
        assert_eq!(mcp_only_names(&request), ["mcp__catalog__load_tools"]);
        let loader = request["tools"]
            .as_array()
            .unwrap()
            .iter()
            .find(|tool| tool["function"]["name"] == "mcp__catalog__load_tools")
            .unwrap();
        assert_eq!(
            loader["function"]["parameters"]["required"],
            serde_json::json!(["names"])
        );
        assert_eq!(
            loader["function"]["parameters"]["properties"]["names"]["items"]["type"],
            "string"
        );
        let mcp = requested_mcp_catalog(&request);
        assert!(mcp.contains("<mcp_tool_catalog>"));
        assert!(mcp.contains(r#""name":"lookup""#));
        assert!(mcp.contains(r"\u003cexample\u003e"));
        assert!(!mcp.contains("<example>"));
        assert!(!mcp.contains("cutoff"));
        assert!(!mcp.contains("second line"));
    }

    #[cfg(unix)]
    #[test]
    fn load_tools_validates_every_name_first() {
        let dir = tempfile::tempdir().unwrap();
        let _home = crate::history::redirect_test_orca_home(dir.path());
        let mut config = config(SubagentConfig::default());
        config.cwd = Some(dir.path().into());
        config.mcp_servers = vec![mcp_loading_mode(
            delayed_mcp_server(dir.path(), 0, 2),
            "on-demand",
        )];
        let mut session = InteractiveSession::new_with_preloaded(&config, "MCP", None).unwrap();
        let provider = serve_scripted_provider(
            &mut config,
            [
                load_mcp_tools(["lookup_00".into(), "missing".into()]),
                scripted_reply(),
            ],
        );
        run_mcp_test_prompt(&config, &mut session);
        let requests = provider.join().unwrap();
        assert_eq!(mcp_only_names(&requests[1]), ["mcp__catalog__load_tools"]);
        let tool_message = requests[1]["messages"]
            .as_array()
            .unwrap()
            .iter()
            .find(|message| message["role"] == "tool")
            .unwrap()["content"]
            .as_str()
            .unwrap();
        assert!(tool_message.contains("missing"), "{tool_message}");
        assert!(
            tool_message.contains("lookup_00") && tool_message.contains("lookup_01"),
            "{tool_message}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn loaded_tools_appear_in_the_next_request() {
        let dir = tempfile::tempdir().unwrap();
        let _home = crate::history::redirect_test_orca_home(dir.path());
        let mut config = config(SubagentConfig::default());
        config.cwd = Some(dir.path().into());
        config.mcp_servers = vec![mcp_loading_mode(
            delayed_mcp_server(dir.path(), 0, 2),
            "on-demand",
        )];
        let mut session = InteractiveSession::new_with_preloaded(&config, "MCP", None).unwrap();
        let provider = serve_scripted_provider(
            &mut config,
            [load_mcp_tools(["lookup_01".into()]), scripted_reply()],
        );
        run_mcp_test_prompt(&config, &mut session);
        let requests = provider.join().unwrap();
        assert_eq!(mcp_only_names(&requests[0]), ["mcp__catalog__load_tools"]);
        assert_eq!(
            mcp_only_names(&requests[1]),
            ["mcp__catalog__load_tools", "mcp__catalog__lookup_01"]
        );
    }

    #[cfg(unix)]
    #[test]
    fn loaded_tools_survive_resume() {
        let dir = tempfile::tempdir().unwrap();
        let _home = crate::history::redirect_test_orca_home(dir.path());
        let mut config = config(SubagentConfig::default());
        config.cwd = Some(dir.path().into());
        config.history_mode = HistoryMode::Record;
        config.mcp_servers = vec![mcp_loading_mode(
            delayed_mcp_server(dir.path(), 0, 2),
            "on-demand",
        )];
        let mut thread = RuntimeThread::start(&config, "MCP").unwrap();
        let id = thread.session().session_id().unwrap().to_string();
        let provider = serve_scripted_provider(
            &mut config,
            [load_mcp_tools(["lookup_01".into()]), scripted_reply()],
        );
        assert_eq!(
            thread
                .run_request(
                    &config,
                    &ThreadTurnRequest::new("Find a record"),
                    io::sink()
                )
                .unwrap(),
            RunStatus::Success
        );
        provider.join().unwrap();
        let transcript = crate::history::load_session(&id).unwrap();
        assert!(
            !transcript
                .meta
                .additional_fields
                .contains_key("loaded_mcp_tools")
        );
        drop(thread);
        config.history_mode = HistoryMode::Resume(id);
        let mut resumed = InteractiveSession::new_with_preloaded(&config, "MCP", None).unwrap();
        let provider = serve_scripted_provider(&mut config, [scripted_reply()]);
        run_mcp_test_prompt(&config, &mut resumed);
        let requests = provider.join().unwrap();
        assert_eq!(
            mcp_only_names(&requests[0]),
            ["mcp__catalog__load_tools", "mcp__catalog__lookup_01"]
        );
    }

    #[cfg(unix)]
    #[test]
    fn resume_at_an_earlier_message_drops_later_loads() {
        let dir = tempfile::tempdir().unwrap();
        let _home = crate::history::redirect_test_orca_home(dir.path());
        let mut config = config(SubagentConfig::default());
        config.cwd = Some(dir.path().into());
        config.history_mode = HistoryMode::Record;
        config.mcp_servers = vec![mcp_loading_mode(
            delayed_mcp_server(dir.path(), 0, 2),
            "on-demand",
        )];
        let mut thread = RuntimeThread::start(&config, "MCP").unwrap();
        let id = thread.session().session_id().unwrap().to_string();
        let provider = serve_scripted_provider(&mut config, [scripted_reply()]);
        assert_eq!(
            thread
                .run_request(
                    &config,
                    &ThreadTurnRequest::new("Find a record"),
                    io::sink()
                )
                .unwrap(),
            RunStatus::Success
        );
        provider.join().unwrap();
        let boundary = thread
            .session()
            .conversation_records()
            .unwrap()
            .last()
            .unwrap()
            .item_id
            .clone()
            .unwrap();
        let provider = serve_scripted_provider(
            &mut config,
            [load_mcp_tools(["lookup_01".into()]), scripted_reply()],
        );
        assert_eq!(
            thread
                .run_request(
                    &config,
                    &ThreadTurnRequest::new("Find a record"),
                    io::sink()
                )
                .unwrap(),
            RunStatus::Success
        );
        provider.join().unwrap();
        drop(thread);
        config.history_mode = HistoryMode::ResumeAt {
            selector: id,
            resume_at: boundary.to_string(),
        };
        let mut resumed = InteractiveSession::new_with_preloaded(&config, "MCP", None).unwrap();
        let provider = serve_scripted_provider(&mut config, [scripted_reply()]);
        run_mcp_test_prompt(&config, &mut resumed);
        let requests = provider.join().unwrap();
        assert_eq!(mcp_only_names(&requests[0]), ["mcp__catalog__load_tools"]);
    }

    #[cfg(unix)]
    #[test]
    fn a_custom_agent_can_use_an_explicit_mcp_tool_without_its_loader() {
        let dir = tempfile::tempdir().unwrap();
        let _home = crate::history::redirect_test_orca_home(dir.path());
        let mut config = config(SubagentConfig::default());
        config.cwd = Some(dir.path().into());
        config.mcp_servers = vec![mcp_loading_mode(
            delayed_mcp_server(dir.path(), 0, 2),
            "on-demand",
        )];
        let mut request = crate::child_agent_types::ChildAgentRequest::new(
            "Find a record".into(),
            SubagentType::Custom("lookup".into()),
            None,
            1,
            false,
        );
        let tool = "mcp__catalog__lookup_01";
        request.allowed_tools = Some(vec![tool.into()]);
        let setup = crate::child_agent_loop_setup::prepare_child_agent_loop(
            &config,
            &request,
            dir.path(),
            &ProjectInstructions::default(),
            &MemoryBlock::default(),
        );
        let names: Vec<_> = setup
            .provider_config
            .tools_override
            .unwrap()
            .into_iter()
            .map(|tool| tool.name)
            .collect();
        assert_eq!(names, [tool]);
        assert!(setup.mcp_registry.resolve_agent_tool(tool).is_some());
        assert!(
            setup
                .mcp_registry
                .resolve_agent_tool("mcp__catalog__lookup_00")
                .is_none()
        );
    }

    #[cfg(unix)]
    #[test]
    fn subagents_start_with_nothing_loaded() {
        let dir = tempfile::tempdir().unwrap();
        let _home = crate::history::redirect_test_orca_home(dir.path());
        let mut config = config(SubagentConfig::default());
        config.cwd = Some(dir.path().into());
        config.mcp_servers = vec![mcp_loading_mode(
            delayed_mcp_server(dir.path(), 0, 2),
            "on-demand",
        )];
        let mut parent = InteractiveSession::new_with_preloaded(&config, "MCP", None).unwrap();
        let provider = serve_scripted_provider(
            &mut config,
            [load_mcp_tools(["lookup_01".into()]), scripted_reply()],
        );
        run_mcp_test_prompt(&config, &mut parent);
        let requests = provider.join().unwrap();
        assert!(mcp_only_names(&requests[1]).contains(&"mcp__catalog__lookup_01"));
        let mut request = crate::child_agent_types::ChildAgentRequest::new(
            "Find a record".into(),
            SubagentType::General,
            None,
            1,
            false,
        );
        request.allowed_tools = Some(vec![
            "mcp__catalog__load_tools".into(),
            "mcp__catalog__lookup_01".into(),
        ]);
        let setup = crate::child_agent_loop_setup::prepare_child_agent_loop(
            &config,
            &request,
            dir.path(),
            &ProjectInstructions::default(),
            &MemoryBlock::default(),
        );
        let names: Vec<_> = setup
            .provider_config
            .tools_override
            .unwrap()
            .into_iter()
            .map(|tool| tool.name)
            .collect();
        assert!(names.iter().any(|name| name == "mcp__catalog__load_tools"));
        assert!(!names.iter().any(|name| name == "mcp__catalog__lookup_01"));
    }

    #[cfg(unix)]
    #[test]
    fn reconnect_keeps_only_offered_loaded_tools() {
        let dir = tempfile::tempdir().unwrap();
        let _home = crate::history::redirect_test_orca_home(dir.path());
        let mut config = config(SubagentConfig::default());
        config.cwd = Some(dir.path().into());
        config.mcp_servers = vec![mcp_loading_mode(
            delayed_mcp_server(dir.path(), 0, 2),
            "on-demand",
        )];
        let registry = orca_mcp::initialize_registry(&config.mcp_servers, None);
        let mut session = InteractiveSession::new_with_preloaded_and_mcp_registry(
            &config,
            "MCP",
            None,
            registry.clone(),
        )
        .unwrap();
        let provider = serve_scripted_provider(
            &mut config,
            [
                load_mcp_tools(["lookup_00".into(), "lookup_01".into()]),
                scripted_reply(),
            ],
        );
        run_mcp_test_prompt(&config, &mut session);
        let requests = provider.join().unwrap();
        assert!(mcp_only_names(&requests[1]).contains(&"mcp__catalog__lookup_01"));
        for offered in [
            vec!["lookup_00", "new_tool"],
            vec!["lookup_00", "lookup_01"],
        ] {
            delayed_mcp_server_with_tools(
                dir.path(),
                0,
                offered
                    .iter()
                    .map(|name| serde_json::json!({"name": name,"inputSchema":{"type":"object"}}))
                    .collect(),
            );
            registry.reconnect_server("catalog").unwrap();
            let provider = serve_scripted_provider(&mut config, [scripted_reply()]);
            run_mcp_test_prompt(&config, &mut session);
            let requests = provider.join().unwrap();
            assert_eq!(
                mcp_only_names(&requests[0]),
                ["mcp__catalog__load_tools", "mcp__catalog__lookup_00"]
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_child_mcp_request_refreshes_after_loading_tools() {
        let dir = tempfile::tempdir().unwrap();
        let _home = crate::history::redirect_test_orca_home(dir.path());
        let mut config = config(SubagentConfig::default());
        config.cwd = Some(dir.path().into());
        config.mcp_servers = vec![mcp_loading_mode(
            delayed_mcp_server(dir.path(), 0, 2),
            "on-demand",
        )];
        let provider = serve_scripted_provider(
            &mut config,
            [load_mcp_tools(["lookup_01".into()]), scripted_reply()],
        );
        let mut child = crate::child_agent_types::ChildAgentRequest::new(
            "Find a record".into(),
            SubagentType::General,
            None,
            1,
            false,
        );
        child.allowed_tools = Some(vec![
            "mcp__catalog__load_tools".into(),
            "mcp__catalog__lookup_01".into(),
        ]);
        use crate::agent_child::{ChildAgentLoopContext, run_child_agent_loop_with_tool_executor};
        let result = run_child_agent_loop_with_tool_executor(
            &config,
            ChildAgentLoopContext {
                request: &child,
                cwd: dir.path(),
                instructions: &ProjectInstructions::default(),
                memory: &MemoryBlock::default(),
                hooks: &HookRunner::new(Vec::new()),
                child_cost_tracker: &mut CostTracker::new(None),
                lease: None,
            },
            |context, _, request| {
                let result =
                    orca_tools::execute_with_mcp(request, dir.path(), context.mcp_registry);
                assert_eq!(
                    result.status,
                    tool_types::ToolStatus::Completed,
                    "{result:?}"
                );
                crate::agent_child::ChildAgentToolExecution {
                    should_stop: false,
                    result,
                    child_cost: None,
                }
            },
        )
        .unwrap();
        assert_eq!(result.status, RunStatus::Success);
        let requests = provider.join().unwrap();
        assert_eq!(mcp_only_names(&requests[0]), ["mcp__catalog__load_tools"]);
        assert_eq!(
            mcp_only_names(&requests[1]),
            ["mcp__catalog__load_tools", "mcp__catalog__lookup_01"]
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_large_mcp_catalog_explains_how_to_list_omitted_tools() {
        let dir = tempfile::tempdir().unwrap();
        let _home = crate::history::redirect_test_orca_home(dir.path());
        let mut config = config(SubagentConfig::default());
        config.cwd = Some(dir.path().into());
        let tools = (0..120).map(|i| serde_json::json!({
            "name": format!("lookup_{i:03}"), "description": "one two three four ".repeat(15), "inputSchema": {"type":"object"}
        })).collect();
        let big = delayed_mcp_server_with_tools(dir.path(), 0, tools);
        let other_dir = tempfile::tempdir().unwrap();
        let mut other = delayed_mcp_server(other_dir.path(), 0, 2);
        other.name = "other".into();
        config.mcp_servers = vec![
            mcp_loading_mode(big, "on-demand"),
            mcp_loading_mode(other, "on-demand"),
        ];
        let mut session = InteractiveSession::new_with_preloaded(&config, "MCP", None).unwrap();
        let provider = serve_scripted_provider(
            &mut config,
            [
                scripted_tool_call("mcp__other__load_tools", serde_json::json!({"names": []})),
                scripted_reply(),
            ],
        );
        run_mcp_test_prompt(&config, &mut session);
        let requests = provider.join().unwrap();
        let catalog = requested_mcp_catalog(&requests[0]);
        assert_eq!(requested_mcp_catalog(&requests[1]), catalog);
        assert_eq!(
            requests[1]["messages"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|message| message["content"]
                    .as_str()
                    .is_some_and(|content| content.contains("<mcp_tool_catalog>")))
                .count(),
            1
        );
        assert!(catalog.contains("MCP catalog shortened"));
        assert!(catalog.contains("mcp__catalog__load_tools"));
        assert!(catalog.contains("mcp__other__load_tools"));
        use orca_provider::context::{DefaultTokenCounter, TokenCounter};
        assert!(
            DefaultTokenCounter.count_text(catalog)
                <= orca_core::conversation::MCP_CONTEXT_MAX_TOKENS
        );
        let reply = requests[1]["messages"]
            .as_array()
            .unwrap()
            .iter()
            .find(|message| message["role"] == "tool")
            .unwrap()["content"]
            .as_str()
            .unwrap();
        assert!(
            reply.contains("lookup_00") && reply.contains("lookup_01"),
            "{reply}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn loaded_tools_respect_the_tool_limit() {
        let dir = tempfile::tempdir().unwrap();
        let _home = crate::history::redirect_test_orca_home(dir.path());
        let mut config = config(SubagentConfig::default());
        config.cwd = Some(dir.path().into());
        let tools = (0..135)
            .map(|i| {
                serde_json::json!({
                    "name": format!("aaa_{i:03}"), "inputSchema": {"type":"object"}
                })
            })
            .collect();
        config.mcp_servers = vec![mcp_loading_mode(
            delayed_mcp_server_with_tools(dir.path(), 0, tools),
            "on-demand",
        )];
        let mut session = InteractiveSession::new_with_preloaded(&config, "MCP", None).unwrap();
        let warnings = crate::mcp_startup::McpStartupWarnings::watch(session.mcp_registry(), 0);
        let (send, receive) = std::sync::mpsc::channel();
        warnings.on_tool_limit(move |warnings| send.send(warnings).unwrap());
        session
            .runtime_extensions("mcp-catalog-test")
            .insert(warnings);
        let provider = serve_scripted_provider(
            &mut config,
            [
                load_mcp_tools((0..135).map(|i| format!("aaa_{i:03}"))),
                scripted_reply(),
            ],
        );
        run_mcp_test_prompt(&config, &mut session);
        let requests = provider.join().unwrap();
        assert_eq!(mcp_only_names(&requests[0]), ["mcp__catalog__load_tools"]);
        assert_eq!(requests[1]["tools"].as_array().unwrap().len(), 128);
        let sent = mcp_only_names(&requests[1]);
        assert!(sent.contains(&"mcp__catalog__load_tools"));
        let reply = requests[1]["messages"]
            .as_array()
            .unwrap()
            .iter()
            .find(|message| message["role"] == "tool")
            .unwrap()["content"]
            .as_str()
            .unwrap();
        let (available, unavailable) = reply
            .split_once('\n')
            .expect("loader reports both outcomes");
        let available = available
            .split_once(": ")
            .unwrap()
            .1
            .split(", ")
            .collect::<Vec<_>>();
        let unavailable = unavailable
            .split_once(": ")
            .unwrap()
            .1
            .split(", ")
            .collect::<Vec<_>>();
        assert_eq!(
            available,
            sent.iter()
                .filter_map(|name| name.strip_prefix("mcp__catalog__"))
                .filter(|name| *name != "load_tools")
                .collect::<Vec<_>>()
        );
        assert_eq!(available.len() + unavailable.len(), 135);
        let mut dropped = session
            .mcp_registry()
            .tools()
            .into_iter()
            .map(|tool| tool.schema_name)
            .filter(|name| !sent.contains(&name.as_str()))
            .collect::<Vec<_>>();
        dropped.sort_unstable();
        let detail = format!(
            "left out {} tools: {}",
            dropped.len(),
            dropped[..3].join(", ")
        );
        let reports = receive.try_iter().flatten().collect::<Vec<_>>();
        assert!(
            reports.iter().any(|warning| warning.contains(&detail)),
            "{reports:?}"
        );
    }

    #[test]
    fn completion_history_write_failure_never_advertises_resume() {
        let home = tempfile::tempdir().unwrap();
        let _home = crate::history::redirect_test_orca_home(home.path());
        let cwd = tempfile::tempdir().unwrap();
        let mut config = config(SubagentConfig::default());
        config.cwd = Some(cwd.path().into());
        config.history_mode = HistoryMode::Record;
        let mut session =
            InteractiveSession::new_with_preloaded(&config, "history failure", None).unwrap();
        let path = session.runtime_parts().writer.unwrap().path().to_path_buf();
        // An actual persistence failure, not a mocked durability flag.
        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(&path).unwrap();
        let committed = session.complete_with_error_durable("success", None);
        assert!(!committed);
        let completion = ThreadTurnCompletion {
            cwd: cwd.path().into(),
            workspace_observation: serde_json::Value::Null,
            memory_start: 0,
            status: RunStatus::Success,
            end_reason: crate::lifecycle::TurnEndReason::Unclassified,
            error: None,
            usage: UsageTotals::default(),
            main_session_task: None,
            background_workflows: RuntimeBackgroundWorkflows::from_vec(vec![]),
            terminal: None,
            verification: None,
            writes_applied: false,
        };
        let mut events = EventFactory::new("failure".into());
        let mut draft = events.session_completed(RunStatus::Success, session.session_id(), false);
        completion
            .add_completion_context(
                &mut draft,
                &session,
                &ThreadTurnRequest::new("hello"),
                committed,
            )
            .unwrap();
        assert_eq!(draft.payload["resumable"], false);
        assert_eq!(
            draft.payload["resume_unavailable_reason"],
            "history_write_failed"
        );
        assert!(draft.payload["resume"].is_null());
    }

    #[test]
    fn completion_history_append_failure_retains_recording_intent() {
        let home = tempfile::tempdir().unwrap();
        let _home = crate::history::redirect_test_orca_home(home.path());
        let cwd = tempfile::tempdir().unwrap();
        let mut config = config(SubagentConfig::default());
        config.cwd = Some(cwd.path().into());
        config.history_mode = HistoryMode::Record;
        let mut session =
            InteractiveSession::new_with_preloaded(&config, "history failure", None).unwrap();
        let path = session.runtime_parts().writer.unwrap().path().to_path_buf();
        // An actual persistence failure, not a mocked durability flag.
        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(&path).unwrap();
        session.append_message(&orca_core::conversation::Message::user(
            "append after file failure".to_string(),
        ));
        assert!(
            !session.history_recording(),
            "failed writer must be dropped"
        );
        assert!(session.history_requested());
        let committed = session.complete_with_error_durable("success", None);
        assert!(!committed);
        let completion = ThreadTurnCompletion {
            cwd: cwd.path().into(),
            workspace_observation: serde_json::Value::Null,
            memory_start: 0,
            status: RunStatus::Success,
            end_reason: crate::lifecycle::TurnEndReason::Unclassified,
            error: None,
            usage: UsageTotals::default(),
            main_session_task: None,
            background_workflows: RuntimeBackgroundWorkflows::from_vec(vec![]),
            terminal: None,
            verification: None,
            writes_applied: false,
        };
        let mut events = EventFactory::new("failure".into());
        let mut draft = events.session_completed(RunStatus::Success, session.session_id(), false);
        completion
            .add_completion_context(
                &mut draft,
                &session,
                &ThreadTurnRequest::new("hello"),
                committed,
            )
            .unwrap();
        assert_eq!(draft.payload["resumable"], false);
        assert_eq!(
            draft.payload["resume_unavailable_reason"],
            "history_write_failed"
        );
        assert!(draft.payload["resume"].is_null());
    }

    #[test]
    fn public_session_turns_keep_the_first_advertised_agent_catalog() {
        let home = tempfile::tempdir().unwrap();
        let _home = crate::history::redirect_test_orca_home(home.path());
        let cwd = tempfile::tempdir().unwrap();
        std::fs::create_dir(home.path().join("agents")).unwrap();
        let agent = home.path().join("agents/audit.md");
        let write_agent = |description| {
            std::fs::write(&agent, format!(
            "---\nname: audit\ndescription: {description}\ntools: [read_file]\n---\nReview.\n"
        )).unwrap()
        };
        write_agent("Before edit");
        let config = RunConfig {
            cwd: Some(cwd.path().to_path_buf()),
            ..RunConfig::default()
        };
        let mut session = InteractiveSession::new_with_preloaded(&config, "catalog", None).unwrap();
        let mut lifecycle = RuntimeSessionLifecycle::new("public-session");
        for description in ["Before edit", "After edit"] {
            write_agent(description);
            let mut executor = ThreadTurnExecutor::new(&config, &mut session, &mut lifecycle);
            assert_eq!(
                executor.run("hello", Vec::new()).unwrap(),
                RunStatus::Success
            );
            let catalog = executor
                .thread_extensions
                .as_ref()
                .expect("session turns own a persistent tool catalog")
                .get::<orca_core::subagent_types::agent_definition::AgentCatalog>()
                .expect("the real agent loop advertised a catalog");
            assert_eq!(catalog.agents["audit"].description, "Before edit");
        }
    }

    #[test]
    fn exec_jsonl_delta_coalescing_is_explicit_and_preserves_observer_deltas() {
        use orca_core::event_schema::EventEnvelope;
        use orca_core::thread_item_projection::ModelResponseIdentity;
        for enabled in [false, true] {
            let observed = Arc::new(Mutex::new(Vec::new()));
            let record = observed.clone();
            let request = ThreadTurnRequest::new("test")
                .with_jsonl_delta_coalescing(enabled)
                .with_event_observer(Arc::new(move |event: &EventEnvelope| {
                    record.lock().unwrap().push(event.clone());
                    Ok(())
                }));
            let mut output = Vec::new();
            let mut sink = request.event_sink(&mut output, OutputFormat::Jsonl);
            let mut events = EventFactory::new("test".into());
            let identity = ModelResponseIdentity::new(TurnId::new());
            sink.emit(events.assistant_reasoning_delta(&identity, "a"))
                .unwrap();
            sink.emit(events.assistant_reasoning_delta(&identity, "b"))
                .unwrap();
            sink.finish().unwrap();
            drop(sink);
            let written: Vec<serde_json::Value> = String::from_utf8(output)
                .unwrap()
                .lines()
                .map(|line| serde_json::from_str(line).unwrap())
                .collect();
            assert_eq!(written.len(), if enabled { 1 } else { 2 });
            let text: String = written
                .iter()
                .map(|event| event["payload"]["text"].as_str().unwrap())
                .collect();
            assert_eq!(text, "ab");
            let observed = observed.lock().unwrap();
            assert_eq!(observed.len(), 2);
            assert_eq!(observed[0].payload["text"], "a");
            assert_eq!(observed[1].payload["text"], "b");
        }
    }

    fn start_shell_for_notice(
        thread: &RuntimeThread,
        config: &RunConfig,
        cwd: &Path,
    ) -> (Arc<TerminalService>, String) {
        let extensions = thread.thread_extensions_handle();
        let service = extensions
            .get_or_init(|| TerminalService::new(thread.session().task_registry().clone()));
        let overlay = crate::lifecycle::TurnPermissionOverlay::default();
        let started = service
            .exec(
                crate::terminal_service::TerminalExecRequest {
                    lifetime: crate::tasks::TaskLifetime::Task,
                    command: &command_after_release("release-notice", "notified"),
                    cwd,
                    additional_roots: &[],
                    config,
                    permission_overlay: &overlay,
                    terminal: crate::shell_session::ShellTerminalMode::pipe(),
                    execution_deadline: None,
                    git_metadata_grant: None,
                    sandbox_override: Some(
                        crate::shell_session::ShellSandboxMode::DangerFullAccess,
                    ),
                },
                Duration::from_millis(10),
                8 * 1024,
                || false,
                &mut |_chunk: &str| {},
            )
            .expect("start background terminal");
        assert_eq!(started.status, "running", "{started:?}");
        (service, started.task_id)
    }

    fn release_shell_for_notice(service: &TerminalService, cwd: &Path, task_id: &str) {
        std::fs::write(cwd.join("release-notice"), "").unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !service
            .pending_completions()
            .iter()
            .any(|notice| notice.task_id == task_id)
        {
            assert!(
                std::time::Instant::now() < deadline,
                "command did not finish"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn queue_shell_completion(thread: &RuntimeThread, config: &RunConfig, cwd: &Path) -> String {
        let (service, task_id) = start_shell_for_notice(thread, config, cwd);
        release_shell_for_notice(&service, cwd, &task_id);
        task_id
    }

    #[test]
    fn terminal_completion_is_injected_once_before_the_next_turn() {
        let temp = tempfile::tempdir().unwrap();
        let mut config = config(SubagentConfig::default());
        config.cwd = Some(temp.path().to_path_buf());
        let mut thread = RuntimeThread::start(&config, "terminal notification").unwrap();
        let task_id = queue_shell_completion(&thread, &config, temp.path());
        let extensions = thread.thread_extensions_handle();
        drain_turn_start_notices(thread.session_mut(), Some(extensions.as_ref())).unwrap();
        let message_count = thread.session().conversation().messages.len();
        assert!(matches!(
            thread.session().conversation().messages.last(),
            Some(Message::System { content, pinned: false, .. })
                if content.contains("<task-notification>")
                    && content.contains("notified")
                    && content.contains(&task_id)
        ));

        drain_turn_start_notices(thread.session_mut(), Some(extensions.as_ref())).unwrap();
        assert_eq!(
            thread.session().conversation().messages.len(),
            message_count
        );
    }

    #[test]
    fn turn_start_does_not_deliver_while_a_tool_call_is_open() {
        use orca_core::conversation::RawToolCall;

        let cwd = tempfile::tempdir().unwrap();
        let mut config = config(SubagentConfig::default());
        config.cwd = Some(cwd.path().into());
        let mut thread = RuntimeThread::start(&config, "open tool call").unwrap();
        let id = queue_shell_completion(&thread, &config, cwd.path());
        let extensions = thread.thread_extensions_handle();
        let conversation = thread.session_mut().conversation_mut();
        conversation.add_assistant(
            None,
            None,
            vec![RawToolCall {
                id: "still-open".into(),
                function_name: "bash".into(),
                arguments: "{}".into(),
            }],
        );
        drain_turn_start_notices(thread.session_mut(), Some(extensions.as_ref())).unwrap();
        assert_eq!(
            shell_completion_messages(thread.session().conversation()).count(),
            0
        );
        let service = extensions.get::<TerminalService>().unwrap();
        assert_eq!(service.pending_completions()[0].task_id, id);
    }

    fn finish_child(registry: &crate::tasks::TaskRegistry) -> String {
        let child = registry.create_subagent("child notice".into(), None);
        registry.mark_subagent_result_pending(&child.id);
        registry.complete(&child.id, "child-result".into()).unwrap();
        child.id
    }

    #[test]
    fn turn_keeps_notices_pending_when_a_recorded_session_loses_its_writer() {
        let cwd = tempfile::tempdir().unwrap();
        let _home = crate::history::redirect_test_orca_home(cwd.path());
        let mut config = config(SubagentConfig::default());
        config.cwd = Some(cwd.path().into());
        config.history_mode = HistoryMode::Record;
        let mut thread = RuntimeThread::start(&config, "keep pending notices").unwrap();
        let session = thread.session_mut();
        let path = session.writer_mut().unwrap().path().to_path_buf();
        let backup = path.with_extension("backup");
        std::fs::rename(&path, &backup).unwrap();
        std::fs::create_dir(&path).unwrap();
        session.append_message(&Message::pinned_system("test write".into()));
        std::fs::remove_dir(&path).unwrap();
        std::fs::rename(&backup, &path).unwrap();
        assert!(session.session_id().is_some());
        assert!(session.writer_mut().is_none());

        let registry = session.task_registry().clone();
        let child = finish_child(&registry);
        let shell = queue_shell_completion(&thread, &config, cwd.path());
        let service = thread
            .thread_extensions_handle()
            .get::<TerminalService>()
            .unwrap();
        assert_eq!(
            thread
                .run_request(
                    &config,
                    &ThreadTurnRequest::new("mock_system_echo"),
                    io::sink()
                )
                .unwrap(),
            RunStatus::Success
        );

        let pending = service.pending_completions();
        assert_eq!(pending.len(), 1, "{pending:?}");
        assert_eq!(pending[0].task_id, shell);
        assert_eq!(
            registry.get(&child).unwrap().result_delivery,
            crate::tasks::ResultDelivery::Pending
        );
        assert_eq!(
            shell_completion_messages(thread.session().conversation()).count(),
            0
        );
    }

    #[test]
    fn child_results_come_before_shell_completions_at_both_boundaries() {
        for at_start in [true, false] {
            let cwd = tempfile::tempdir().unwrap();
            let mut config = config(SubagentConfig::default());
            config.cwd = Some(cwd.path().into());
            config.approval_mode = ApprovalMode::FullAuto;
            let mut thread = RuntimeThread::start(&config, "notice order").unwrap();
            let registry = thread.session().task_registry().clone();
            let shell = if at_start {
                let shell = queue_shell_completion(&thread, &config, cwd.path());
                finish_child(&registry);
                let request = ThreadTurnRequest::new("mock_system_echo");
                assert_eq!(
                    thread.run_request(&config, &request, io::sink()).unwrap(),
                    RunStatus::Success
                );
                shell
            } else {
                let (result, tasks) = run_turn_with_shell_completions(
                    &mut thread,
                    &config,
                    cwd.path(),
                    false,
                    move || {
                        finish_child(&registry);
                        Ok(())
                    },
                );
                assert_eq!(result.unwrap(), RunStatus::Success);
                tasks[0].clone()
            };
            let messages = &thread.session().conversation().messages;
            let notices =
                shell_completion_messages(thread.session().conversation()).collect::<Vec<_>>();
            assert_eq!(notices.len(), 2, "{notices:?}");
            assert!(notices[0].contains("child-result"), "{notices:?}");
            assert!(notices[1].contains(&shell), "{notices:?}");
            if at_start {
                let index = messages.iter().position(|message| matches!(message, Message::System {content, ..} if content == notices[1])).unwrap();
                assert!(
                    matches!(&messages[index + 1], Message::User { content, .. } if content == "mock_system_echo")
                );
            }
        }
    }

    fn command_after_release(marker: &str, output: &str) -> String {
        use orca_platform::shell::{ShellKind, ShellResolver};

        match ShellResolver::for_current_host()
            .resolve_from_environment()
            .unwrap()
            .kind()
        {
            ShellKind::Posix | ShellKind::GitBash => {
                format!("while [ ! -f {marker} ]; do sleep 0.01; done; printf {output}")
            }
            ShellKind::PowerShell(_) => format!(
                "while (!(Test-Path '{marker}')) {{ Start-Sleep -Milliseconds 10 }}; [Console]::Out.Write('{output}')"
            ),
            ShellKind::Cmd => format!(
                "for /l %i in (1,1,10000000) do @if exist {marker} (echo {output} & exit /b 0)"
            ),
        }
    }

    fn run_turn_with_shell_completions(
        thread: &mut RuntimeThread,
        config: &RunConfig,
        cwd: &Path,
        additional_completion: bool,
        after_completion: impl Fn() -> io::Result<()> + Send + Sync + 'static,
    ) -> (io::Result<RunStatus>, Vec<String>) {
        use orca_core::event_schema::{EventEnvelope, EventType};
        use orca_core::task_types::{TaskStatus, TaskType};

        let registry = thread.session().task_registry().clone();
        let first = command_after_release("release-first", "first-output");
        let mut commands = vec![("release-first", first.clone())];
        if additional_completion {
            let second = command_after_release("release-second", "second-output");
            let service = thread
                .thread_extensions_handle()
                .get_or_init(|| TerminalService::new(registry.clone()));
            let started = service
                .exec(
                    crate::terminal_service::TerminalExecRequest {
                        lifetime: crate::tasks::TaskLifetime::Task,
                        command: &second,
                        cwd,
                        additional_roots: &[],
                        config,
                        permission_overlay: &Default::default(),
                        terminal: crate::shell_session::ShellTerminalMode::pipe(),
                        execution_deadline: None,
                        git_metadata_grant: None,
                        sandbox_override: Some(
                            crate::shell_session::ShellSandboxMode::DangerFullAccess,
                        ),
                    },
                    Duration::from_millis(10),
                    8 * 1024,
                    || false,
                    &mut |_| {},
                )
                .expect("start the second command before the first");
            assert_eq!(started.status, "running");
            commands.push(("release-second", second));
        }
        let cwd = cwd.to_path_buf();
        let task_ids = Arc::new(Mutex::new(Vec::new()));
        let completed = Arc::clone(&task_ids);
        let request = ThreadTurnRequest::new(format!("bash_wait 10 :: {first}"))
            .with_event_observer(Arc::new(move |event: &EventEnvelope| {
                if event.event_type == EventType::ToolCallCompleted {
                    for (marker, command) in &commands {
                        let task = registry
                            .list()
                            .into_iter()
                            .find(|task| {
                                task.task_type == TaskType::Shell
                                    && task.command.as_deref() == Some(command)
                            })
                            .expect("the background shell task");
                        assert_eq!(task.status, TaskStatus::Running);
                        std::fs::write(cwd.join(marker), "")?;
                        let deadline = std::time::Instant::now() + Duration::from_secs(5);
                        loop {
                            let status = registry.get(&task.id).map(|task| task.status);
                            if status == Some(TaskStatus::Completed) {
                                break;
                            }
                            assert!(std::time::Instant::now() < deadline, "{task:?}: {status:?}");
                            std::thread::sleep(Duration::from_millis(10));
                        }
                        completed.lock().unwrap().push(task.id);
                    }
                    after_completion()?;
                }
                Ok(())
            }));
        let result = thread.run_request(config, &request, io::sink());
        (result, task_ids.lock().unwrap().clone())
    }

    fn shell_completion_messages(conversation: &Conversation) -> impl Iterator<Item = &str> {
        conversation
            .messages
            .iter()
            .filter_map(|message| match message {
                Message::System { content, .. } if content.starts_with("<task-notification>") => {
                    Some(content.as_str())
                }
                _ => None,
            })
    }

    fn assert_shell_completions_before_reply(thread: &RuntimeThread, tasks: &[String]) {
        assert!(!tasks.is_empty());
        let conversation = thread.session().conversation();
        let notices = shell_completion_messages(conversation).collect::<Vec<_>>();
        assert_eq!(notices.len(), tasks.len(), "{notices:?}");
        for (notice, id) in notices.into_iter().zip(tasks) {
            assert!(notice.contains(id), "{notice}");
        }
        assert_eq!(
            conversation
                .messages
                .iter()
                .filter(|message| matches!(
                    message,
                    Message::Assistant { content: Some(content), .. }
                        if content == "Mock completed after tool execution."
                ))
                .count(),
            1
        );
        assert!(matches!(
            conversation.messages.last(),
            Some(Message::Assistant { content: Some(content), .. })
                if content == "Mock completed after tool execution."
        ));
    }

    fn scripted_tool_call(name: &str, arguments: serde_json::Value) -> serde_json::Value {
        serde_json::json!({"choices": [{
            "delta": {"reasoning_content": "Call the tool.", "tool_calls": [{ "index": 0, "id": "shell-test", "type": "function",
                "function": {"name": name, "arguments": arguments.to_string()}}]},
            "finish_reason": "tool_calls"
        }]})
    }

    fn scripted_reply() -> serde_json::Value {
        serde_json::json!({"choices": [{"delta": {"content": "done"}, "finish_reason": "stop"}]})
    }

    #[test]
    fn an_in_band_child_cannot_call_alarm_from_the_parent_config() {
        use crate::agent_child::{ChildAgentRequest, ChildAgentRuntime, ChildAgentRuntimeContext};
        use orca_core::subagent_types::SubagentType;

        let cwd = tempfile::tempdir().unwrap();
        let mut config = config(SubagentConfig::default());
        config.alarms.interactive = true;
        let provider = serve_scripted_provider(
            &mut config,
            [
                scripted_tool_call("alarm", serde_json::json!({"action": "list"})),
                scripted_reply(),
            ],
        );
        let request =
            ChildAgentRequest::new("inspect".into(), SubagentType::General, None, 1, false);
        let mut events = EventFactory::new("in-band-alarm".into());
        let mut sink = EventSink::new(io::sink(), OutputFormat::Jsonl);
        let instructions = ProjectInstructions::default();
        let memory = MemoryBlock::default();
        let mcp_registry = McpRegistry::default();
        let hooks = HookRunner::default();
        let cancel = CancelToken::new();
        let mut runtime = ChildAgentRuntime::new(ChildAgentRuntimeContext {
            cwd: cwd.path(),
            events: &mut events,
            sink: &mut sink,
            instructions: &instructions,
            memory: &memory,
            mcp_registry: &mcp_registry,
            hooks: &hooks,
            cancel: &cancel,
            lifecycle: None,
            task_registry: None,
            root_task_id: None,
            child_task_id: Some("in-band-child"),
            checkpoint_observer: None,
            permission_handler: None,
            turn_id: None,
            executor: execute_child_agent_loop,
        });
        let child =
            execute_child_agent_loop(&config, &request, &mut runtime, &mut CostTracker::new(None))
                .expect("child loop");
        assert_eq!(child.status, RunStatus::Success);
        let requests = provider.join().unwrap();
        assert!(
            requests[0]["tools"]
                .as_array()
                .unwrap()
                .iter()
                .all(|tool| tool["function"]["name"] != "alarm")
        );
        let reply = requests[1]["messages"]
            .as_array()
            .unwrap()
            .iter()
            .find(|message| message["role"] == "tool")
            .expect("alarm tool result");
        assert!(
            reply["content"]
                .as_str()
                .unwrap()
                .contains("Alarms are available only in the main conversation of the terminal UI.")
        );
    }

    #[test]
    fn a_redacted_prompt_is_sent_without_a_saved_cache_digest() {
        let cwd = tempfile::tempdir().unwrap();
        let home = crate::history::isolated_test_orca_home_subdir("redacted-cache-digest");
        let _home = crate::history::redirect_test_orca_home(&home);
        std::fs::write(home.join("AGENTS.md"), "Token: required").unwrap();
        let mut config = config(SubagentConfig::default());
        config.cwd = Some(cwd.path().into());
        config.history_mode = HistoryMode::Record;
        config.pricing_refresh = false;
        let provider = serve_scripted_provider(&mut config, [scripted_reply()]);
        let mut thread = RuntimeThread::start(&config, "read the policy").unwrap();
        assert_eq!(
            thread
                .run_request(
                    &config,
                    &ThreadTurnRequest::new("read the policy"),
                    io::sink()
                )
                .unwrap(),
            RunStatus::Success
        );
        let requests = provider.join().unwrap();
        assert!(
            requests[0]["messages"][0]["content"]
                .as_str()
                .unwrap()
                .contains("Token: required")
        );
        let raw =
            std::fs::read_to_string(thread.session_mut().writer_mut().unwrap().path()).unwrap();
        assert!(raw.contains("Token: <redacted>"));
        assert!(!raw.contains("provider.prompt_cache_checkpoint"));
    }

    #[test]
    fn runtime_capture_preserves_tool_groups_and_restores_current_fragments() {
        use orca_core::config::folder_trust::{TrustLevel, set_trust};
        use orca_core::conversation::REPEAT_TOOL_REMINDER_PREFIX;
        use serde_json::{Value, json};

        let cwd = tempfile::tempdir().unwrap();
        let _home = crate::history::redirect_test_orca_home(
            &crate::history::isolated_test_orca_home_subdir("runtime-cache-capture"),
        );
        set_trust(cwd.path(), TrustLevel::Trusted).unwrap();
        let src = cwd.path().join("src");
        std::fs::create_dir(&src).unwrap();
        std::fs::write(src.join("sample.txt"), "fixture output").unwrap();
        let source = src.join("AGENTS.md");
        let initial = "Use the first scoped runbook.";
        let current = "Use the current scoped runbook.";
        std::fs::write(&source, initial).unwrap();

        let mut config = config(SubagentConfig::default());
        config.cwd = Some(cwd.path().into());
        config.approval_mode = ApprovalMode::FullAuto;
        config.history_mode = HistoryMode::Record;
        config.auto_memory = false;
        config.pricing_refresh = false;
        let call = |index: usize, id: &str| {
            json!({"index": index, "id": id, "type": "function", "function": {
                "name": "read_file", "arguments": r#"{"path":"src/sample.txt"}"#
            }})
        };
        let calls = |calls: Vec<Value>| {
            json!({"choices": [{
                "delta": {"reasoning_content": "Inspect the fixture.", "tool_calls": calls},
                "finish_reason": "tool_calls"
            }]})
        };
        let (capture, captures) = std::sync::mpsc::channel();
        let capture_turn = capture.clone();
        let provider = serve_scripted_provider_with(
            &mut config,
            Duration::from_secs(10),
            [
                calls(vec![call(0, "parallel-a"), call(1, "parallel-b")]),
                calls(vec![call(0, "repeat-c")]),
                scripted_reply(),
            ],
            move |index, body| {
                capture_turn.send(body.to_vec()).unwrap();
                if index == 1 {
                    std::fs::write(&source, current).unwrap();
                }
            },
        );
        let mut thread = RuntimeThread::start(&config, "inspect scoped instructions").unwrap();
        let prompt = format!(
            "Inspect the fixture. {}",
            "Old context for compaction. ".repeat(2400)
        );
        assert_eq!(
            thread
                .run_request(&config, &ThreadTurnRequest::new(&prompt), io::sink())
                .unwrap(),
            RunStatus::Success
        );
        let requests = provider.join().unwrap();
        let session = thread.session_mut();
        let id = session.session_id().unwrap().to_owned();
        let path = session.writer_mut().unwrap().path().to_owned();
        let raw = std::fs::read_to_string(&path).unwrap();
        let raw_messages = raw
            .lines()
            .filter_map(|line| {
                let record: Value = serde_json::from_str(line).unwrap();
                (record["type"] == "conversation.message").then(|| record["message"].clone())
            })
            .collect::<Vec<_>>();

        let assert_group = |messages: &[Value], ids: &[&str]| {
            let index = messages
                .iter()
                .position(|message| message["tool_calls"][0]["id"] == ids[0])
                .expect("recorded tool-call assistant");
            assert_eq!(messages[index]["role"], "assistant");
            assert_eq!(messages[index]["reasoning_content"], "Inspect the fixture.");
            assert_eq!(
                messages[index]["tool_calls"].as_array().unwrap().len(),
                ids.len()
            );
            for (result, id) in messages[index + 1..].iter().zip(ids) {
                assert_eq!(result["role"], "tool");
                assert_eq!(result["tool_call_id"], *id);
            }
            assert!(messages.len() > index + ids.len());
        };
        let assert_notice_order = |messages: &[Value]| {
            let repeat = messages
                .iter()
                .position(|message| message["tool_call_id"] == "repeat-c")
                .unwrap();
            let reminder = messages
                .iter()
                .position(|message| {
                    message["role"] == "system"
                        && message["content"].as_str().is_some_and(|text| {
                            text.starts_with(REPEAT_TOOL_REMINDER_PREFIX)
                                && text.contains("3 times in a row")
                        })
                })
                .expect("repeat-call reminder");
            let update = messages
                .iter()
                .position(|message| {
                    message["role"] == "system"
                        && message["content"].as_str().is_some_and(|text| {
                            text.starts_with("Current nested-project-instructions context")
                                && text.contains(current)
                        })
                })
                .expect("updated fragment batch");
            assert!(repeat < reminder && reminder < update);
        };
        let second = requests[1]["messages"].as_array().unwrap();
        let third = requests[2]["messages"].as_array().unwrap();
        assert!(second.iter().any(|message| {
            message["content"]
                .as_str()
                .is_some_and(|text| text.contains(initial))
        }));
        for messages in [&raw_messages, third] {
            assert_group(messages, &["parallel-a", "parallel-b"]);
            assert_group(messages, &["repeat-c"]);
            assert_notice_order(messages);
        }
        assert_group(second, &["parallel-a", "parallel-b"]);

        let mut compact_config = config.clone();
        compact_config.provider = ProviderKind::Mock;
        compact_config.model_runtime.soft_compact_token_limit = Some(16_000);
        let outcome = session
            .compact(
                &compact_config,
                cwd.path(),
                &crate::extension::ExtensionData::new(&id),
                &orca_core::cancel::CancelToken::new(),
                |_| {
                    Ok(crate::session::ManualCompactionPersistenceIdentity {
                        operation_id: crate::runtime_surface::SurfaceOperationId::try_from_bytes(
                            *uuid::Uuid::now_v7().as_bytes(),
                        )
                        .unwrap(),
                        snapshot_id: uuid::Uuid::now_v7().to_string(),
                    })
                },
            )
            .unwrap();
        assert!(outcome.after.messages.len() < outcome.before.messages.len());
        drop(thread);

        config.history_mode = HistoryMode::Resume(id);
        let provider = serve_scripted_provider_with(
            &mut config,
            Duration::from_secs(10),
            [scripted_reply()],
            move |_, body| {
                capture.send(body.to_vec()).unwrap();
            },
        );
        let mut resumed = RuntimeThread::start(&config, "verify the current runbook").unwrap();
        assert_eq!(
            resumed
                .run_request(
                    &config,
                    &ThreadTurnRequest::new("verify the current runbook"),
                    io::sink()
                )
                .unwrap(),
            RunStatus::Success
        );
        let mut requests = requests;
        requests.extend(provider.join().unwrap());
        let final_messages = requests[3]["messages"].as_array().unwrap();
        let count_text = |needle: &str| {
            final_messages
                .iter()
                .filter_map(|message| message["content"].as_str())
                .map(|content| content.matches(needle).count())
                .sum::<usize>()
        };
        assert_eq!(count_text(current), 1);
        assert_eq!(count_text(initial), 0);
        assert_eq!(count_text("Current date context"), 1);
        report_context_request_bytes(&captures.into_iter().collect::<Vec<_>>(), &requests);
    }

    fn report_context_request_bytes(captures: &[Vec<u8>], requests: &[serde_json::Value]) {
        use serde_json::value::RawValue;
        #[derive(serde::Deserialize)]
        struct CapturedBody<'a> {
            #[serde(borrow)]
            messages: Vec<&'a RawValue>,
        }
        #[derive(serde::Serialize)]
        struct TailMessage<'a> {
            role: &'static str,
            content: &'a str,
        }

        assert_eq!(captures.len(), requests.len());
        let mut previous_capture: &[u8] = &[];
        let mut previous_tail = Vec::new();
        for (index, (capture, request)) in captures.iter().zip(requests).enumerate() {
            let CapturedBody { messages } = serde_json::from_slice(capture).unwrap();
            let mut latest = std::collections::BTreeMap::<&str, &str>::new();
            let mut retained = Vec::new();
            for (message, raw) in request["messages"].as_array().unwrap().iter().zip(messages) {
                let content = message["content"].as_str().unwrap_or_default();
                if message["role"] != "system"
                    || !content.starts_with("Current ")
                    || !content.contains(" context (this replaces any earlier version):\n")
                {
                    retained.push(raw.get());
                    continue;
                }
                for part in content.split("\n\nCurrent ") {
                    let (id, text) = part
                        .trim_start_matches("Current ")
                        .split_once(" context (this replaces any earlier version):\n")
                        .unwrap();
                    latest.insert(id, text);
                }
            }
            let sort_order = [
                "date",
                "mode",
                "runtime",
                "skills",
                "nested-project-instructions",
            ];
            assert!(
                latest.keys().all(|id| sort_order.contains(id)),
                "{:?}",
                latest.keys()
            );
            let tail = sort_order
                .iter()
                .filter_map(|id| latest.get(id).copied())
                .collect::<Vec<_>>()
                .join("\n\n");
            let tail_message = serde_json::to_string(&TailMessage {
                role: "system",
                content: &tail,
            })
            .unwrap();
            retained.push(&tail_message);
            let key = b"\"messages\":";
            let start = capture
                .windows(key.len())
                .position(|bytes| bytes == key)
                .unwrap()
                + key.len();
            let mut parser =
                serde_json::Deserializer::from_slice(&capture[start..]).into_iter::<&RawValue>();
            parser.next().unwrap().unwrap();
            let end = start + parser.byte_offset();
            let mut tail_request = capture[..start].to_vec();
            tail_request.push(b'[');
            tail_request.extend(retained.join(",").as_bytes());
            tail_request.push(b']');
            tail_request.extend(&capture[end..]);
            let prefix = |left: &[u8], right: &[u8]| {
                left.iter()
                    .zip(right)
                    .take_while(|(left, right)| left == right)
                    .count()
            };
            let current_prefix = prefix(previous_capture, capture);
            let tail_prefix = prefix(&previous_tail, &tail_request);
            println!(
                "request {}: captured prefix {}, suffix {}; computed old tail prefix {}, suffix {}",
                index + 1,
                current_prefix,
                capture.len() - current_prefix,
                tail_prefix,
                tail_request.len() - tail_prefix
            );
            previous_capture = capture;
            previous_tail = tail_request;
        }
    }

    fn serve_scripted_provider(
        config: &mut RunConfig,
        responses: impl IntoIterator<Item = serde_json::Value>,
    ) -> std::thread::JoinHandle<Vec<serde_json::Value>> {
        serve_scripted_provider_with(config, Duration::from_secs(10), responses, |_, _| {})
    }

    fn serve_scripted_provider_with(
        config: &mut RunConfig,
        request_timeout: Duration,
        responses: impl IntoIterator<Item = serde_json::Value>,
        mut before_reply: impl FnMut(usize, &[u8]) + Send + 'static,
    ) -> std::thread::JoinHandle<Vec<serde_json::Value>> {
        use std::io::{BufRead, BufReader, Read, Write};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let address = listener.local_addr().unwrap();
        let responses = responses.into_iter().collect::<Vec<_>>();
        let provider = std::thread::spawn(move || {
            let mut received = Vec::new();
            for (index, response) in responses.into_iter().enumerate() {
                let deadline = std::time::Instant::now() + request_timeout;
                let mut socket = loop {
                    match listener.accept() {
                        Ok((socket, _)) => break socket,
                        Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                            assert!(
                                std::time::Instant::now() < deadline,
                                "provider request timed out"
                            );
                            std::thread::sleep(Duration::from_millis(10));
                        }
                        Err(error) => panic!("accept: {error}"),
                    }
                };
                socket.set_nonblocking(false).unwrap();
                socket
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                let mut reader = BufReader::new(&mut socket);
                let mut length = None;
                loop {
                    let mut line = String::new();
                    assert!(reader.read_line(&mut line).unwrap() > 0);
                    if line == "\r\n" {
                        break;
                    }
                    if let Some((key, value)) = line.split_once(':')
                        && key.eq_ignore_ascii_case("content-length")
                    {
                        length = Some(value.trim().parse().unwrap());
                    }
                }
                let mut body = vec![0; length.unwrap()];
                reader.read_exact(&mut body).unwrap();
                before_reply(index, &body);
                received.push(serde_json::from_slice::<serde_json::Value>(&body).unwrap());
                let body = format!("data: {response}\n\ndata: [DONE]\n\n");
                write!(socket, "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
            }
            received
        });
        config.provider = ProviderKind::DeepSeek;
        config.api_key = Some("test-only".into());
        config.base_url = Some(format!("http://{address}"));
        provider
    }

    fn assert_steer_reaches_waiting_parent(use_task_wait: bool, inputs: &[&'static str]) {
        use orca_core::event_schema::{EventEnvelope, EventType};

        let cwd = tempfile::tempdir().unwrap();
        let mut config = config(SubagentConfig::default());
        config.cwd = Some(cwd.path().into());
        config.approval_mode = ApprovalMode::FullAuto;
        let mut thread = RuntimeThread::start(&config, "wait for a child").unwrap();
        let registry = thread.session().task_registry().clone();
        let root = registry.create_main_session("root".into());
        let child = registry.create_subagent_with_parent(
            "long-running child".into(),
            None,
            Some(root.id.clone()),
        );
        registry.mark_running(&child.id).unwrap();
        let first_response = if use_task_wait {
            scripted_tool_call("task_wait", serde_json::json!({"task_ids": [&child.id]}))
        } else {
            scripted_reply()
        };
        let provider = serve_scripted_provider(&mut config, [first_response, scripted_reply()]);
        let steer = ThreadSteerHandle::default();
        let (entered, wait_entered) = std::sync::mpsc::sync_channel(1);
        let (resume, wait_resume) = std::sync::mpsc::channel();
        steer.probe_next_wait(entered, wait_resume);
        let (responses, observed) = std::sync::mpsc::channel();
        let child_finished_before_answer = std::thread::scope(|scope| {
            let worker_steer = steer.clone();
            let worker_registry = registry.clone();
            let child_id = child.id.clone();
            let worker = scope.spawn(move || {
                wait_entered.recv_timeout(Duration::from_secs(5)).unwrap();
                for &text in inputs {
                    assert!(worker_steer.push(text));
                }
                resume.send(()).unwrap();
                let timed_out = observed.recv_timeout(Duration::from_secs(3)).is_err();
                worker_registry
                    .complete(&child_id, "child done".into())
                    .unwrap();
                timed_out
            });
            let response_count = AtomicUsize::new(0);
            let request = ThreadTurnRequest::new("wait for a child")
                .with_root_task_id(root.id)
                .with_steer_handle(steer.clone())
                .with_event_observer(Arc::new(move |event: &EventEnvelope| {
                    if event.event_type == EventType::ModelResponseCompleted
                        && response_count.fetch_add(1, Ordering::Relaxed) == 1
                    {
                        let _ = responses.send(());
                        let deadline = std::time::Instant::now() + Duration::from_secs(5);
                        while registry.get(&child.id).unwrap().status.is_active() {
                            assert!(std::time::Instant::now() < deadline);
                            std::thread::sleep(Duration::from_millis(5));
                        }
                    }
                    Ok(())
                }));
            let result = thread.run_request(&config, &request, io::sink());
            let timed_out = worker.join().unwrap();
            assert_eq!(result.unwrap(), RunStatus::Success);
            timed_out
        });
        let received = provider.join().unwrap();
        let messages = received[1]["messages"].as_array().unwrap();
        let user_inputs = messages
            .iter()
            .filter(|message| message["role"] == "user")
            .filter_map(|message| message["content"].as_str())
            .collect::<Vec<_>>();
        assert_eq!(user_inputs, [&["wait for a child"][..], inputs].concat());
        if use_task_wait {
            let result = messages
                .iter()
                .position(|message| {
                    message["role"] == "tool"
                        && message["tool_call_id"] == "shell-test"
                        && message["content"]
                            .as_str()
                            .is_some_and(|content| content.contains("steer_pending"))
                })
                .expect("wait result must settle before steering");
            let first_steer = messages
                .iter()
                .position(|message| message["role"] == "user" && message["content"] == inputs[0])
                .unwrap();
            assert!(result < first_steer);
        }
        assert!(
            !child_finished_before_answer,
            "the parent answered only after the child finished"
        );
    }

    #[test]
    fn a_steer_during_task_wait_is_answered_before_the_child_finishes() {
        assert_steer_reaches_waiting_parent(true, &["answer this while the child runs"]);
    }

    #[test]
    fn a_steer_during_the_end_of_turn_child_wait_is_answered() {
        assert_steer_reaches_waiting_parent(false, &["answer this while the child runs"]);
    }

    #[test]
    fn two_steers_during_a_wait_are_answered_in_order() {
        assert_steer_reaches_waiting_parent(true, &["first steer", "second steer"]);
    }

    fn assert_alarm_in_parent_wait(use_task_wait: bool, expected_hold: Option<crate::AlarmHold>) {
        let parent_timeout = Duration::from_secs(if cfg!(windows) { 30 } else { 5 });
        let request_while_live_timeout =
            Duration::from_secs(if cfg!(windows) && expected_hold.is_none() {
                30
            } else {
                2
            });
        let cwd = tempfile::tempdir().unwrap();
        let _home = crate::history::redirect_test_orca_home(cwd.path());
        let mut config = config(SubagentConfig::default());
        config.cwd = Some(cwd.path().into());
        config.approval_mode = ApprovalMode::FullAuto;
        config.history_mode = HistoryMode::Record;
        config.alarms.interactive = true;
        let mut thread = RuntimeThread::start(&config, "wait for a child").unwrap();
        let path = thread.session_mut().writer_mut().unwrap().path().to_owned();
        let store = crate::AlarmStore::restore(Some(&path));
        thread.thread_extensions_handle().insert(Arc::clone(&store));
        let now = Arc::new(Mutex::new(0));
        let clock = Arc::clone(&now);
        store.set_clock(Arc::new(move || *clock.lock().unwrap()));
        let limit = expected_hold == Some(crate::AlarmHold::Limit);
        if limit {
            let earlier = store.set(60_000, "earlier wake").unwrap();
            *now.lock().unwrap() = earlier.due_at_ms;
            for _ in 0..crate::MAX_UNATTENDED_ALARM_WAKES {
                assert!(store.try_count_due_wake());
            }
            store.delivered(&earlier.id).unwrap();
        } else {
            store.set_hold(expected_hold);
        }
        let due = store.now_ms() + 60_000;
        let alarms = [
            store.set(due, "check CI").unwrap(),
            store.set(due, "check docs").unwrap(),
        ];
        let hold_updates = store.subscribe();

        let registry = thread.session().task_registry().clone();
        let root = registry.create_main_session("root".into());
        let child = registry.create_subagent_with_parent(
            "long-running child".into(),
            None,
            Some(root.id.clone()),
        );
        registry.mark_running(&child.id).unwrap();
        let first_reply = if use_task_wait {
            // Leave room for the full observation deadline before task_wait expires.
            scripted_tool_call(
                "task_wait",
                serde_json::json!({"task_ids": [&child.id], "wait_ms": 60_000}),
            )
        } else {
            scripted_reply()
        };
        let (requested, next_request) = std::sync::mpsc::channel();
        let (child_finished, wait_child_finished) = std::sync::mpsc::channel();
        let provider = serve_scripted_provider_with(
            &mut config,
            Duration::from_secs(if cfg!(windows) { 30 } else { 10 }),
            [first_reply, scripted_reply()],
            move |index, _| {
                if index == 1 {
                    let _ = requested.send(());
                    wait_child_finished.recv_timeout(parent_timeout).unwrap();
                }
            },
        );
        let steer = ThreadSteerHandle::default();
        let (entered, wait_entered) = std::sync::mpsc::sync_channel(1);
        let (resume, wait_resume) = std::sync::mpsc::channel();
        steer.probe_next_wait(entered, wait_resume);
        let worker = std::thread::spawn(move || {
            wait_entered.recv_timeout(parent_timeout).unwrap();
            *now.lock().unwrap() = due;
            resume.send(()).unwrap();
            let requested_while_live = next_request
                .recv_timeout(request_while_live_timeout)
                .is_ok();
            let hold_while_live = hold_updates.borrow().hold;
            registry.complete(&child.id, "child done".into()).unwrap();
            child_finished.send(()).unwrap();
            (requested_while_live, hold_while_live)
        });
        let request = ThreadTurnRequest::new("wait for a child")
            .with_root_task_id(root.id)
            .with_steer_handle(steer);
        assert_eq!(
            thread.run_request(&config, &request, io::sink()).unwrap(),
            RunStatus::Success
        );
        let (requested_while_live, hold_while_live) = worker.join().unwrap();
        let received = provider.join().unwrap();
        let messages = received[1]["messages"].as_array().unwrap();
        let notice = messages.iter().position(|message| {
            message["role"] == "system"
                && message["content"].as_str().is_some_and(|text| {
                    text.starts_with("<alarm id=\"") && text.contains("check CI")
                })
        });
        assert_eq!(
            requested_while_live,
            expected_hold.is_none(),
            "the alarm should end the wait only when unheld"
        );
        assert_eq!(hold_while_live, expected_hold);
        if expected_hold.is_some() {
            assert_eq!(notice, None);
            assert_eq!(store.due(), alarms);
            assert_eq!(
                store.unattended_wakes(),
                if limit {
                    crate::MAX_UNATTENDED_ALARM_WAKES
                } else {
                    0
                }
            );
        } else {
            let notice = notice.expect("next request carries the alarm notice");
            assert!(
                messages[notice + 1]["content"]
                    .as_str()
                    .unwrap()
                    .contains("check docs")
            );
            assert!(crate::AlarmStore::restore(Some(&path)).list().is_empty());
            assert_eq!(store.unattended_wakes(), 1);
            if use_task_wait {
                let result = &messages[notice - 1];
                assert_eq!(result["role"], "tool");
                let result: serde_json::Value =
                    serde_json::from_str(result["content"].as_str().unwrap()).unwrap();
                assert_eq!(result["return_reason"], "alarm_due");
            }
        }
    }

    #[test]
    fn an_alarm_ends_the_parent_child_wait_after_the_last_answer() {
        assert_alarm_in_parent_wait(false, None);
    }

    #[test]
    fn an_interrupted_alarm_stays_pending_while_the_parent_waits_for_a_child() {
        assert_alarm_in_parent_wait(false, Some(crate::AlarmHold::Interrupted));
    }

    #[test]
    fn an_alarm_at_the_limit_leaves_the_parent_waiting_for_a_child() {
        assert_alarm_in_parent_wait(false, Some(crate::AlarmHold::Limit));
    }

    #[test]
    fn an_alarm_ends_the_parent_task_wait_before_its_notice_is_delivered() {
        assert_alarm_in_parent_wait(true, None);
    }

    #[test]
    fn a_steer_outside_a_wait_is_unchanged() {
        use orca_core::event_schema::{EventEnvelope, EventType};

        let cwd = tempfile::tempdir().unwrap();
        let mut config = config(SubagentConfig::default());
        config.cwd = Some(cwd.path().into());
        let provider = serve_scripted_provider(&mut config, [scripted_reply(), scripted_reply()]);
        let mut thread = RuntimeThread::start(&config, "reply without waiting").unwrap();
        let steer = ThreadSteerHandle::default();
        let replies = AtomicUsize::new(0);
        let request = ThreadTurnRequest::new("reply without waiting")
            .with_steer_handle(steer.clone())
            .with_event_observer(Arc::new(move |event: &EventEnvelope| {
                if event.event_type == EventType::ModelResponseCompleted
                    && replies.fetch_add(1, Ordering::Relaxed) == 0
                {
                    assert!(steer.push("one more thing"));
                }
                Ok(())
            }));
        assert_eq!(
            thread.run_request(&config, &request, io::sink()).unwrap(),
            RunStatus::Success
        );
        let received = provider.join().unwrap();
        assert!(
            received[1]["messages"]
                .as_array()
                .unwrap()
                .iter()
                .any(|message| {
                    message["role"] == "user" && message["content"] == "one more thing"
                })
        );
    }

    #[test]
    fn an_ended_reply_receives_each_child_result_as_it_arrives() {
        use orca_core::event_schema::{EventEnvelope, EventType};

        let cwd = tempfile::tempdir().unwrap();
        let mut config = config(SubagentConfig::default());
        config.cwd = Some(cwd.path().into());
        let mut thread = RuntimeThread::start(&config, "collect child results").unwrap();
        let registry = thread.session().task_registry().clone();
        let root = registry.create_main_session("root".into());
        let [first, second] = ["first result", "second result"].map(|label| {
            let child =
                registry.create_subagent_with_parent(label.into(), None, Some(root.id.clone()));
            registry.mark_running(&child.id).unwrap();
            registry.mark_subagent_result_pending(&child.id);
            child.id
        });
        let provider = serve_scripted_provider(
            &mut config,
            std::array::from_fn::<_, 3, _>(|_| scripted_reply()),
        );
        let (responses, observed) = std::sync::mpsc::channel();
        std::thread::scope(|scope| {
            let worker = scope.spawn(move || {
                observed.recv_timeout(Duration::from_secs(5)).unwrap();
                registry
                    .complete(&first, "first child done".into())
                    .unwrap();
                let resumed = observed.recv_timeout(Duration::from_secs(2)).is_ok();
                registry
                    .complete(&second, "second child done".into())
                    .unwrap();
                resumed
            });
            let request = ThreadTurnRequest::new("collect child results")
                .with_root_task_id(root.id)
                .with_event_observer(Arc::new(move |event: &EventEnvelope| {
                    if event.event_type == EventType::ModelResponseCompleted {
                        let _ = responses.send(());
                    }
                    Ok(())
                }));
            assert_eq!(
                thread.run_request(&config, &request, io::sink()).unwrap(),
                RunStatus::Success
            );
            assert!(
                worker.join().unwrap(),
                "the first result waited for the second child"
            );
        });
        let received = provider.join().unwrap();
        let notice_count = |request: &serde_json::Value, text: &str| {
            request["messages"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|message| {
                    message["role"] == "system"
                        && message["content"].as_str().is_some_and(|content| {
                            content.starts_with("<task-notification>") && content.contains(text)
                        })
                })
                .count()
        };
        assert_eq!(notice_count(&received[1], "first child done"), 1);
        assert_eq!(notice_count(&received[1], "second child done"), 0);
        assert_eq!(notice_count(&received[2], "first child done"), 1);
        assert_eq!(notice_count(&received[2], "second child done"), 1);
    }

    #[test]
    fn a_completion_during_a_turn_reaches_the_next_model_request() {
        let cwd = tempfile::tempdir().unwrap();
        let mut config = config(SubagentConfig::default());
        config.cwd = Some(cwd.path().into());
        config.approval_mode = ApprovalMode::FullAuto;
        let provider = serve_scripted_provider(
            &mut config,
            [
                scripted_tool_call(
                    "bash",
                    serde_json::json!({
                        "command": command_after_release("release-first", "first-output"),
                        "yield_time_ms": 10
                    }),
                ),
                scripted_reply(),
            ],
        );
        let mut thread = RuntimeThread::start(&config, "same-turn notice").unwrap();
        let (result, tasks) =
            run_turn_with_shell_completions(&mut thread, &config, cwd.path(), false, || Ok(()));
        let received = provider.join().unwrap();
        let messages = received[1]["messages"].as_array().unwrap();
        let notices = messages
            .iter()
            .filter_map(|message| {
                let text = message["content"].as_str()?;
                (message["role"] == "system" && text.starts_with("<task-notification>"))
                    .then_some(text)
            })
            .collect::<Vec<_>>();
        assert_eq!(notices.len(), 1, "{messages:?}");
        assert!(notices[0].contains(&tasks[0]));
        assert!(notices[0].contains("first-output"));
        assert_eq!(result.unwrap(), RunStatus::Success);
    }

    #[test]
    fn an_alarm_and_shell_completion_follow_the_saved_tool_result_in_one_request() {
        let cwd = tempfile::tempdir().unwrap();
        let _home = crate::history::redirect_test_orca_home(cwd.path());
        let mut config = config(SubagentConfig::default());
        config.cwd = Some(cwd.path().into());
        config.approval_mode = ApprovalMode::FullAuto;
        config.history_mode = HistoryMode::Record;
        config.alarms.interactive = true;
        let provider = serve_scripted_provider(
            &mut config,
            [
                scripted_tool_call(
                    "bash",
                    serde_json::json!({
                        "command": command_after_release("release-first", "first-output"),
                        "yield_time_ms": 10
                    }),
                ),
                scripted_reply(),
            ],
        );
        let mut thread = RuntimeThread::start(&config, "alarm and shell notices").unwrap();
        let path = thread
            .session_mut()
            .writer_mut()
            .unwrap()
            .path()
            .to_path_buf();
        let store = crate::AlarmStore::restore(Some(&path));
        thread.thread_extensions_handle().insert(Arc::clone(&store));
        let now = Arc::new(Mutex::new(0));
        let clock = Arc::clone(&now);
        store.set_clock(Arc::new(move || *clock.lock().unwrap()));
        let alarm = store.set(60_000, "check CI").unwrap();
        let before_boundary = Arc::new(Mutex::new(Vec::new()));
        let captured = Arc::clone(&before_boundary);
        let session_path = path.clone();
        let due = alarm.due_at_ms;
        let (result, tasks) =
            run_turn_with_shell_completions(&mut thread, &config, cwd.path(), false, move || {
                *captured.lock().unwrap() = std::fs::read(&session_path)?;
                *now.lock().unwrap() = due;
                Ok(())
            });
        assert_eq!(result.unwrap(), RunStatus::Success);
        assert!(store.list().is_empty());
        let received = provider.join().unwrap();
        let notice = crate::alarm_notice(&alarm, due, &chrono::Local);
        assert!(
            !received[0]["messages"].as_array().unwrap().iter().any(|m| {
                m["content"] == notice
                    || m["content"]
                        .as_str()
                        .is_some_and(|s| s.starts_with("<task-notification>"))
            })
        );
        let messages = received[1]["messages"].as_array().unwrap();
        let tool = messages.iter().position(|m| m["role"] == "tool").unwrap();
        assert_eq!(messages[tool + 1]["role"], "system");
        assert_eq!(messages[tool + 1]["content"], notice);
        assert_eq!(messages[tool + 2]["role"], "system");
        let shell = messages[tool + 2]["content"].as_str().unwrap();
        assert!(shell.starts_with("<task-notification>") && shell.contains(&tasks[0]));

        let before = before_boundary.lock().unwrap();
        assert!(!before.is_empty());
        let after = std::fs::read(&path).unwrap();
        let appended = after
            .strip_prefix(before.as_slice())
            .expect("transcript prefix changed");
        let records = std::str::from_utf8(appended)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
            .filter(|record| record["type"] == "conversation.message")
            .collect::<Vec<_>>();
        assert_eq!(records[0]["message"]["role"], "tool");
        assert_eq!(records[1]["message"]["role"], "system");
        assert_eq!(records[1]["message"]["content"], notice);
        assert_eq!(records[2]["message"]["role"], "system");
        assert_eq!(records[2]["message"]["content"], shell);
    }

    #[test]
    fn a_failed_tool_result_commit_keeps_the_notice() {
        use orca_core::event_schema::{EventEnvelope, EventType};

        for tool in ["task_wait", "task_read_output"] {
            let cwd = tempfile::tempdir().unwrap();
            let _home = crate::history::redirect_test_orca_home(cwd.path());
            let mut config = config(SubagentConfig::default());
            config.cwd = Some(cwd.path().into());
            config.approval_mode = ApprovalMode::FullAuto;
            config.history_mode = HistoryMode::Record;
            let mut thread = RuntimeThread::start(&config, "failed tool result commit").unwrap();
            let (service, task_id) = start_shell_for_notice(&thread, &config, cwd.path());
            let arguments = if tool == "task_wait" {
                serde_json::json!({"task_ids": [&task_id], "wait_ms": 5000})
            } else {
                serde_json::json!({"task_id": &task_id, "cursor": 0})
            };
            let provider =
                serve_scripted_provider(&mut config, [scripted_tool_call(tool, arguments)]);
            let path = thread
                .session_mut()
                .runtime_parts()
                .writer
                .unwrap()
                .path()
                .to_path_buf();
            let backup = path.with_extension("backup");
            let (transcript, saved) = (path.clone(), backup.clone());
            let workdir = cwd.path().to_path_buf();
            let release_service = Arc::clone(&service);
            let id = task_id.clone();
            let request = ThreadTurnRequest::new("collect a finished command").with_event_observer(
                Arc::new(move |event: &EventEnvelope| {
                    match event.event_type {
                        EventType::ModelResponseCompleted => {
                            release_shell_for_notice(&release_service, &workdir, &id)
                        }
                        EventType::ToolCallCompleted => {
                            std::fs::rename(&transcript, &saved)?;
                            std::fs::create_dir(&transcript)?;
                        }
                        _ => {}
                    }
                    Ok(())
                }),
            );
            let result = thread.run_request(&config, &request, io::sink());
            assert!(path.is_dir(), "{tool} did not reach its result: {result:?}");
            std::fs::remove_dir(&path).unwrap();
            std::fs::rename(backup, path).unwrap();
            provider.join().unwrap();
            let notices = service.pending_completions();
            assert_eq!(
                notices
                    .iter()
                    .map(|notice| &notice.task_id)
                    .collect::<Vec<_>>(),
                vec![&task_id],
                "{tool}: {result:?}"
            );
        }
    }

    #[test]
    fn stopping_an_already_finished_command_withdraws_its_notice() {
        use orca_core::event_schema::{EventEnvelope, EventType};
        use orca_core::tool_types::ToolStatus;

        let cwd = tempfile::tempdir().unwrap();
        let mut config = config(SubagentConfig::default());
        config.cwd = Some(cwd.path().into());
        config.approval_mode = ApprovalMode::FullAuto;
        let mut thread = RuntimeThread::start(&config, "stop finished command").unwrap();
        let (service, task_id) = start_shell_for_notice(&thread, &config, cwd.path());
        let release_service = Arc::clone(&service);
        let id = task_id.clone();
        let workdir = cwd.path().to_path_buf();
        let request = ThreadTurnRequest::new(format!("task_stop {task_id}")).with_event_observer(
            Arc::new(move |event: &EventEnvelope| {
                if event.event_type == EventType::ModelResponseCompleted
                    && !workdir.join("release-notice").exists()
                {
                    release_shell_for_notice(&release_service, &workdir, &id);
                }
                Ok(())
            }),
        );
        assert_eq!(
            thread.run_request(&config, &request, io::sink()).unwrap(),
            RunStatus::Success
        );
        let conversation = thread.session().conversation();
        assert!(conversation.messages.iter().any(|message| matches!(message,
            Message::Tool { content, terminal: Some(terminal), .. }
                if terminal.status == ToolStatus::Failed && content.contains("task is already completed")
        )));
        assert_eq!(shell_completion_messages(conversation).count(), 0);
        assert!(service.pending_completions().is_empty());
    }

    fn run_with_completion_during_final_answer(
        max_turns: u32,
    ) -> (
        RuntimeThread,
        RunConfig,
        tempfile::TempDir,
        RunStatus,
        usize,
    ) {
        use orca_core::event_schema::{EventEnvelope, EventType};
        use std::sync::atomic::{AtomicUsize, Ordering};

        let cwd = tempfile::tempdir().unwrap();
        let mut config = config(SubagentConfig::default());
        config.cwd = Some(cwd.path().into());
        config.approval_mode = ApprovalMode::FullAuto;
        config.budget.max_turns = Some(max_turns);
        let mut thread = RuntimeThread::start(&config, "completion while answering").unwrap();
        let extensions = thread.thread_extensions_handle();
        let responses = Arc::new(AtomicUsize::new(0));
        let observed = Arc::clone(&responses);
        let marker = cwd.path().join("release-final");
        let command = command_after_release("release-final", "final-output");
        let request = ThreadTurnRequest::new(format!("bash_wait 10 :: {command}"))
            .with_event_observer(Arc::new(move |event: &EventEnvelope| {
                if event.event_type == EventType::AssistantMessageDelta && !marker.exists() {
                    assert_eq!(observed.load(Ordering::Relaxed), 1);
                    std::fs::write(&marker, "").unwrap();
                    let service = extensions.get::<TerminalService>().expect("bash ran");
                    let deadline = std::time::Instant::now() + Duration::from_secs(5);
                    while service.pending_completions().is_empty() {
                        assert!(
                            std::time::Instant::now() < deadline,
                            "command did not finish"
                        );
                        std::thread::sleep(Duration::from_millis(10));
                    }
                }
                if event.event_type == EventType::ModelResponseCompleted {
                    observed.fetch_add(1, Ordering::Relaxed);
                }
                Ok(())
            }));
        let result = thread.run_request(&config, &request, io::sink()).unwrap();
        assert!(
            cwd.path().join("release-final").exists(),
            "final answer did not release the command"
        );
        (
            thread,
            config,
            cwd,
            result,
            responses.load(Ordering::Relaxed),
        )
    }

    #[test]
    fn a_completion_during_the_final_answer_does_not_extend_the_turn() {
        let (mut thread, config, _cwd, status, responses) =
            run_with_completion_during_final_answer(2);
        assert_eq!(status, RunStatus::Success);
        assert_eq!(responses, 2);
        let conversation = thread.session().conversation();
        assert_eq!(shell_completion_messages(conversation).count(), 0);
        assert!(matches!(conversation.messages.last(),
            Some(Message::Assistant { content: Some(content), .. })
                if content == "Mock completed after tool execution."
        ));
        let previous_messages = conversation.messages.len();
        assert_eq!(
            thread
                .run_request(
                    &config,
                    &ThreadTurnRequest::new("mock_system_echo"),
                    io::sink()
                )
                .unwrap(),
            RunStatus::Success
        );
        assert!(
            matches!(&thread.session().conversation().messages[previous_messages],
                Message::System { content, .. } if content.contains("final-output")
            )
        );
    }

    #[test]
    fn a_completion_during_the_final_answer_with_budget_left_does_not_add_a_request() {
        let (_thread, _config, _cwd, status, responses) =
            run_with_completion_during_final_answer(4);
        assert_eq!(status, RunStatus::Success);
        assert_eq!(responses, 2);
    }

    #[test]
    fn two_completions_are_delivered_at_the_next_boundary_in_order() {
        let cwd = tempfile::tempdir().unwrap();
        let mut config = config(SubagentConfig::default());
        config.cwd = Some(cwd.path().into());
        config.approval_mode = ApprovalMode::FullAuto;
        let mut thread = RuntimeThread::start(&config, "two same-turn notices").unwrap();
        let (result, tasks) =
            run_turn_with_shell_completions(&mut thread, &config, cwd.path(), true, || Ok(()));
        assert_eq!(result.unwrap(), RunStatus::Success);
        assert_eq!(tasks.len(), 2);
        assert_shell_completions_before_reply(&thread, &tasks);
    }

    #[test]
    fn a_delivered_notice_is_not_repeated_after_resume() {
        let cwd = tempfile::tempdir().unwrap();
        let _home = crate::history::redirect_test_orca_home(
            &crate::history::isolated_test_orca_home_subdir("same-turn-notice-resume"),
        );
        let mut config = config(SubagentConfig::default());
        config.cwd = Some(cwd.path().into());
        config.approval_mode = ApprovalMode::FullAuto;
        config.history_mode = HistoryMode::Record;
        let mut thread = RuntimeThread::start(&config, "recorded same-turn notice").unwrap();
        let (result, tasks) =
            run_turn_with_shell_completions(&mut thread, &config, cwd.path(), false, || Ok(()));
        assert_eq!(result.unwrap(), RunStatus::Success);
        assert_shell_completions_before_reply(&thread, &tasks);
        let session_id = thread.session().session_id().unwrap().to_string();
        drop(thread);

        config.history_mode = HistoryMode::Resume(session_id);
        let mut resumed = RuntimeThread::start(&config, "resume same-turn notice").unwrap();
        let notices =
            shell_completion_messages(resumed.session().conversation()).collect::<Vec<_>>();
        assert_eq!(notices.len(), 1, "{notices:?}");
        assert!(notices[0].contains(&tasks[0]));
        assert_eq!(
            resumed
                .run_request(
                    &config,
                    &ThreadTurnRequest::new("mock_system_echo"),
                    io::sink()
                )
                .unwrap(),
            RunStatus::Success
        );
        let conversation = resumed.session().conversation();
        assert_eq!(shell_completion_messages(conversation).count(), 1);
        assert!(matches!(
            conversation.messages.last(),
            Some(Message::Assistant { content: Some(content), .. })
                if content.matches("<task-notification>").count() == 1 && content.contains(&tasks[0])
        ));
    }

    #[test]
    fn shell_completions_retry_in_order_after_a_transcript_write_failure() {
        let cwd = tempfile::tempdir().unwrap();
        let _home = crate::history::redirect_test_orca_home(cwd.path());
        let mut config = config(SubagentConfig::default());
        config.cwd = Some(cwd.path().into());
        config.approval_mode = ApprovalMode::FullAuto;
        config.history_mode = HistoryMode::Record;
        let mut thread = RuntimeThread::start(&config, "retry notices").unwrap();
        let path = thread
            .session_mut()
            .runtime_parts()
            .writer
            .unwrap()
            .path()
            .to_path_buf();
        let backup = path.with_extension("backup");
        let failure_path = path.clone();
        let failure_backup = backup.clone();
        let (result, tasks) =
            run_turn_with_shell_completions(&mut thread, &config, cwd.path(), true, move || {
                std::fs::rename(&failure_path, &failure_backup)?;
                std::fs::create_dir(&failure_path)
            });
        assert!(result.is_err(), "{result:?}");
        std::fs::remove_dir(&path).unwrap();
        std::fs::rename(backup, path).unwrap();
        assert_eq!(tasks.len(), 2);

        let extensions = thread.thread_extensions_handle();
        drain_turn_start_notices(thread.session_mut(), Some(extensions.as_ref())).unwrap();
        drain_turn_start_notices(thread.session_mut(), Some(extensions.as_ref())).unwrap();
        let notices =
            shell_completion_messages(thread.session().conversation()).collect::<Vec<_>>();
        assert_eq!(notices.len(), 2, "{notices:?}");
        assert!(notices[0].contains(&tasks[0]));
        assert!(notices[1].contains(&tasks[1]));
        let history = crate::history::load_session(thread.session().session_id().unwrap()).unwrap();
        for task_id in tasks {
            let count = history
                .messages
                .iter()
                .filter(|message| {
                    matches!(message, Message::System { content, .. }
                    if content.starts_with("<task-notification>") && content.contains(&task_id))
                })
                .count();
            assert_eq!(count, 1, "{task_id}");
        }
    }

    #[test]
    fn compressed_archive_resumes_through_headless_controller() {
        use crate::thread_store::{archive_session, compress_session, load_session};

        crate::history::with_redirected_orca_home("compressed-exec-resume", |home| {
            let mut config = config(SubagentConfig::default());
            config.cwd = Some(home.to_path_buf());
            config.history_mode = HistoryMode::Record;
            let host = RuntimeHost::start().unwrap();
            let thread = host
                .start_thread(config.clone(), "saved exec conversation")
                .unwrap();
            let id = thread.session_id().unwrap().to_owned();
            host.shutdown().unwrap();
            let plain = archive_session(&id).unwrap();
            let compressed = compress_session(&id).unwrap();
            config.history_mode = HistoryMode::Resume(id.clone());
            config.prompt = "mock_usage".into();
            let status = run_inner(
                config,
                io::sink(),
                ControllerRunOptions::default(),
                None,
                false,
            )
            .unwrap();
            assert_eq!(status, 0);
            let saved = load_session(&id).unwrap();
            assert_eq!(saved.path, plain);
            assert!(!compressed.exists());
            assert!(saved.messages.iter().any(|message| {
                matches!(message, Message::User { .. })
                    && message.content_str() == Some("mock_usage")
            }));
        });
    }

    #[test]
    fn headless_controller_propagates_borrowed_writer_failure() {
        struct BrokenWriter;

        impl io::Write for BrokenWriter {
            fn write(&mut self, _bytes: &[u8]) -> io::Result<usize> {
                Err(io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    "borrowed writer disconnected",
                ))
            }

            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        let mut config = config(SubagentConfig::default());
        config.prompt = "inspect repo".to_string();
        config.output_format = OutputFormat::Jsonl;
        let error = run_inner(
            config,
            BrokenWriter,
            ControllerRunOptions::default(),
            None,
            false,
        )
        .expect_err("borrowed writer failure");

        assert_eq!(error.kind(), io::ErrorKind::BrokenPipe);
        assert_eq!(error.to_string(), "borrowed writer disconnected");
    }

    #[test]
    fn headless_controller_hides_unanswerable_questions() {
        let home = tempfile::tempdir().unwrap();
        let _home = crate::history::redirect_test_orca_home(home.path());
        let mut config = config(SubagentConfig::default());
        config.cwd = Some(home.path().to_path_buf());
        config.prompt = "mock_offered_tools".into();
        config.output_format = OutputFormat::Jsonl;
        let mut output = Vec::new();
        let status = run_to_writer(config, &mut output);
        assert_eq!(status, 0);
        let output = String::from_utf8(output).unwrap();
        assert!(output.contains("Mock offered tools: "));
        assert!(output.contains("read_file"));
        assert!(!output.contains("ask_user_question"));
    }

    #[test]
    fn headless_controller_keeps_questions_with_an_input_transport() {
        let home = tempfile::tempdir().unwrap();
        let _home = crate::history::redirect_test_orca_home(home.path());
        let mut config = config(SubagentConfig::default());
        config.cwd = Some(home.path().to_path_buf());
        config.prompt = "mock_offered_tools".into();
        config.output_format = OutputFormat::Jsonl;
        let transport = HeadlessInteractionTransport::new(|_: &HeadlessInteractionCheckpoint| {
            Err(io::Error::other("no question expected"))
        });
        let mut output = Vec::new();
        let status = run_to_writer_with_headless_transport(
            config,
            &mut output,
            ControllerRunOptions::default(),
            transport,
        );
        assert_eq!(status, 0);
        assert!(
            String::from_utf8(output)
                .unwrap()
                .contains("ask_user_question")
        );
    }

    #[test]
    fn headless_run_to_writer_preserves_individual_deltas() {
        let cwd = tempfile::tempdir().unwrap();
        let mut config = config(SubagentConfig::default());
        config.cwd = Some(cwd.path().to_path_buf());
        config.prompt = "mock_stream_delay_ms 0".to_string();
        config.output_format = OutputFormat::Jsonl;
        let mut output = Vec::new();
        assert_eq!(run_to_writer(config, &mut output), 0);
        let written: Vec<serde_json::Value> = String::from_utf8(output)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        let deltas: Vec<_> = written
            .iter()
            .filter(|event| event["type"] == "assistant.message.delta")
            .collect();
        assert_eq!(deltas.len(), 2);
        assert_eq!(deltas[0]["payload"]["text"], "Mock slow stream started.");
        assert_eq!(deltas[1]["payload"]["text"], "Mock slow stream completed.");
    }

    #[test]
    fn headless_controller_emits_one_contiguous_session_lifecycle() {
        let mut config = config(SubagentConfig::default());
        config.prompt = "inspect repo".to_string();
        config.output_format = OutputFormat::Jsonl;
        let mut output = Vec::new();

        let status = run_inner(
            config,
            &mut output,
            ControllerRunOptions::default(),
            None,
            false,
        )
        .expect("headless controller run");

        assert_eq!(status, RunStatus::Success.exit_code());
        let events = String::from_utf8(output)
            .expect("utf8 events")
            .lines()
            .map(|line| serde_json::from_str::<serde_json::Value>(line).expect("json event"))
            .collect::<Vec<_>>();
        assert_eq!(events.first().unwrap()["type"], "session.started");
        assert_eq!(events.last().unwrap()["type"], "session.completed");
        assert_eq!(
            events
                .iter()
                .filter(|event| event["type"] == "session.started")
                .count(),
            1
        );
        assert_eq!(
            events
                .iter()
                .filter(|event| event["type"] == "session.completed")
                .count(),
            1
        );
        for (sequence, event) in events.iter().enumerate() {
            assert_eq!(event["seq"], sequence);
            assert_eq!(event["run_id"], events[0]["run_id"]);
        }
    }

    /// A test that raises a signal does so in a process of its own: a signal
    /// reaches every handler in the process, so raised in the test process
    /// it could stop another test's headless run, or be that run's second
    /// signal and end the process. Returns whether this is that process, where
    /// the test goes on; anywhere else it runs the test there, with an Orca
    /// home of its own, and checks that it passed.
    #[cfg(unix)]
    fn in_a_process_of_its_own(test: &str) -> bool {
        const CHILD_ENV: &str = "ORCA_TEST_SIGNAL_CHILD";
        if std::env::var_os(CHILD_ENV).is_some() {
            return true;
        }
        let home = tempfile::tempdir().expect("an Orca home for the child");
        let output = std::process::Command::new(std::env::current_exe().expect("test executable"))
            .args(["--exact", &format!("controller::tests::{test}")])
            .args(["--nocapture", "--test-threads=1"])
            .env(CHILD_ENV, "1")
            .env("ORCA_HOME", home.path())
            .output()
            .expect("run the test in a process of its own");
        assert!(
            output.status.success() && String::from_utf8_lossy(&output.stdout).contains("1 passed"),
            "{test} failed in a process of its own ({}): {}{}",
            output.status,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        false
    }

    /// Raises SIGTERM in this process, which ends it unless a handler is in
    /// effect, and waits up to a second for `interrupted` to record it.
    #[cfg(unix)]
    fn raise_sigterm(interrupted: &AtomicI32) -> bool {
        assert_eq!(unsafe { libc::raise(libc::SIGTERM) }, 0, "raise SIGTERM");
        let deadline = std::time::Instant::now() + Duration::from_secs(1);
        while interrupted.load(Ordering::SeqCst) != libc::SIGTERM {
            if std::time::Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        true
    }

    #[cfg(unix)]
    #[test]
    fn the_signal_handler_is_in_effect_once_install_returns() {
        if !in_a_process_of_its_own("the_signal_handler_is_in_effect_once_install_returns") {
            return;
        }
        let interrupted = Arc::new(AtomicI32::new(0));
        let finished = Arc::new(AtomicBool::new(false));
        let handler =
            TerminationSignalHandler::install(Arc::clone(&interrupted), Arc::clone(&finished));

        // Still running to check: the handler, not the default, took it.
        let recorded = raise_sigterm(&interrupted);
        // Before any assertion: the grace period must not end the process.
        finished.store(true, Ordering::SeqCst);
        drop(handler);

        assert!(
            recorded,
            "the handler did not record SIGTERM within a second"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_signal_before_attach_stops_the_run_when_it_is_attached() {
        if !in_a_process_of_its_own("a_signal_before_attach_stops_the_run_when_it_is_attached") {
            return;
        }
        let interrupted = Arc::new(AtomicI32::new(0));
        let finished = Arc::new(AtomicBool::new(false));
        let handler =
            TerminationSignalHandler::install(Arc::clone(&interrupted), Arc::clone(&finished));
        let recorded = raise_sigterm(&interrupted);

        let stopped = Arc::new(AtomicBool::new(false));
        handler.attach(Box::new({
            let stopped = Arc::clone(&stopped);
            move || stopped.store(true, Ordering::SeqCst)
        }));
        let deadline = std::time::Instant::now() + Duration::from_secs(1);
        while !stopped.load(Ordering::SeqCst) && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        finished.store(true, Ordering::SeqCst);
        drop(handler);

        assert!(
            recorded,
            "the handler did not record SIGTERM within a second"
        );
        assert!(
            stopped.load(Ordering::SeqCst),
            "what stops the run, attached after the signal, was not called"
        );
    }

    #[test]
    fn a_turn_stops_once_whether_the_signal_comes_before_it_starts_or_after() {
        for signal_first in [true, false] {
            let stops = Arc::new(AtomicUsize::new(0));
            let turn_stop = TurnStop::new({
                let stops = Arc::clone(&stops);
                move || {
                    stops.fetch_add(1, Ordering::SeqCst);
                }
            });
            if signal_first {
                turn_stop.request();
                assert_eq!(stops.load(Ordering::SeqCst), 0, "no turn to stop yet");
                turn_stop.turn_started();
            } else {
                turn_stop.turn_started();
                assert_eq!(stops.load(Ordering::SeqCst), 0, "no signal yet");
                turn_stop.request();
            }
            turn_stop.request();
            turn_stop.turn_started();
            assert_eq!(
                stops.load(Ordering::SeqCst),
                1,
                "signal first: {signal_first}"
            );
        }
    }

    /// A signal that comes while the runtime starts is recorded before the
    /// run's thread is up: the run never sends its prompt, and still ends
    /// its stream and its session with a cancelled terminal record.
    #[cfg(unix)]
    #[test]
    fn a_run_signalled_before_its_thread_starts_never_sends_its_prompt() {
        const PROMPT: &str = "a prompt the signal came before";
        if !in_a_process_of_its_own(
            "a_run_signalled_before_its_thread_starts_never_sends_its_prompt",
        ) {
            return;
        }
        let workspace = tempfile::tempdir().expect("workspace");
        let interrupted = Arc::new(AtomicI32::new(0));
        let finished = Arc::new(AtomicBool::new(false));
        let handler =
            TerminationSignalHandler::install(Arc::clone(&interrupted), Arc::clone(&finished));
        let recorded = raise_sigterm(&interrupted);

        let mut config = config(SubagentConfig::default());
        config.prompt = PROMPT.to_string();
        config.cwd = Some(workspace.path().to_path_buf());
        config.output_format = OutputFormat::Jsonl;
        config.history_mode = HistoryMode::Record;
        let mut output = Vec::new();
        let exit_code = run_headless(config, &mut output, None, &handler, &interrupted, false);
        finished.store(true, Ordering::SeqCst);
        drop(handler);

        assert!(
            recorded,
            "the handler did not record SIGTERM within a second"
        );
        assert_eq!(exit_code.expect("the stopped run"), 143);
        let events = String::from_utf8(output)
            .expect("utf8 events")
            .lines()
            .map(|line| serde_json::from_str::<serde_json::Value>(line).expect("json event"))
            .collect::<Vec<_>>();
        let kinds = events
            .iter()
            .map(|event| event["type"].as_str().unwrap_or_default())
            .collect::<Vec<_>>();
        assert_eq!(
            kinds,
            ["session.started", "session.completed"],
            "{events:?}"
        );
        assert_eq!(events[1]["payload"]["status"], "cancelled");
        let session_id = events[1]["payload"]["session_id"]
            .as_str()
            .expect("the recorded session's id");
        let transcript = crate::history::load_session(session_id).expect("the recorded session");
        assert!(
            !transcript.messages.iter().any(|message| matches!(
                message,
                Message::User { content, .. } if content.contains(PROMPT)
            )),
            "the prompt reached the session: {:?}",
            transcript.messages
        );
        assert_eq!(transcript.completion_status.as_deref(), Some("cancelled"));
    }

    /// A resumed run that a signal stops before its turn goes on with its
    /// session's event sequence, as a resumed turn does: starting it over
    /// would repeat (run_id, seq) pairs the session's first run published.
    #[cfg(unix)]
    #[test]
    fn a_resumed_run_signalled_before_its_turn_continues_its_event_sequence() {
        if !in_a_process_of_its_own(
            "a_resumed_run_signalled_before_its_turn_continues_its_event_sequence",
        ) {
            return;
        }
        let workspace = tempfile::tempdir().expect("workspace");
        let interrupted = Arc::new(AtomicI32::new(0));
        let finished = Arc::new(AtomicBool::new(false));
        let handler =
            TerminationSignalHandler::install(Arc::clone(&interrupted), Arc::clone(&finished));
        let mut config = config(SubagentConfig::default());
        config.cwd = Some(workspace.path().to_path_buf());
        config.output_format = OutputFormat::Jsonl;
        config.history_mode = HistoryMode::Record;
        let events = |output: Vec<u8>| {
            String::from_utf8(output)
                .expect("utf8 events")
                .lines()
                .map(|line| serde_json::from_str::<serde_json::Value>(line).expect("json event"))
                .collect::<Vec<_>>()
        };

        config.prompt = "the first run".to_string();
        let mut first = Vec::new();
        assert_eq!(
            run_headless(
                config.clone(),
                &mut first,
                None,
                &handler,
                &interrupted,
                false
            )
            .expect("the first run"),
            0
        );
        let first = events(first);
        let session_id = first
            .last()
            .and_then(|event| event["payload"]["session_id"].as_str())
            .expect("the recorded session's id")
            .to_string();
        let first_seqs = first
            .iter()
            .map(|event| event["seq"].as_u64().expect("seq"))
            .collect::<Vec<_>>();

        let recorded = raise_sigterm(&interrupted);
        config.prompt = "a prompt the signal came before".to_string();
        config.history_mode = HistoryMode::Resume(session_id);
        let mut stopped = Vec::new();
        let exit_code = run_headless(config, &mut stopped, None, &handler, &interrupted, false);
        finished.store(true, Ordering::SeqCst);
        drop(handler);

        assert!(
            recorded,
            "the handler did not record SIGTERM within a second"
        );
        assert_eq!(exit_code.expect("the stopped run"), 143);
        let stopped = events(stopped);
        for event in &stopped {
            let seq = event["seq"].as_u64().expect("seq");
            assert!(
                !first_seqs.contains(&seq),
                "seq {seq} repeats the first run's {first_seqs:?}: {stopped:?}"
            );
        }
    }

    /// Text output tells how to continue a session a signal stopped before its
    /// turn, as it does for a turn that did not succeed.
    #[cfg(unix)]
    #[test]
    fn a_run_signalled_before_its_turn_says_how_to_continue_its_session() {
        if !in_a_process_of_its_own(
            "a_run_signalled_before_its_turn_says_how_to_continue_its_session",
        ) {
            return;
        }
        let workspace = tempfile::tempdir().expect("workspace");
        let interrupted = Arc::new(AtomicI32::new(0));
        let finished = Arc::new(AtomicBool::new(false));
        let handler =
            TerminationSignalHandler::install(Arc::clone(&interrupted), Arc::clone(&finished));
        let recorded = raise_sigterm(&interrupted);

        let mut config = config(SubagentConfig::default());
        config.prompt = "a prompt the signal came before".to_string();
        config.cwd = Some(workspace.path().to_path_buf());
        config.history_mode = HistoryMode::Record;
        let mut output = Vec::new();
        let exit_code = run_headless(config, &mut output, None, &handler, &interrupted, false);
        finished.store(true, Ordering::SeqCst);
        drop(handler);

        assert!(
            recorded,
            "the handler did not record SIGTERM within a second"
        );
        assert_eq!(exit_code.expect("the stopped run"), 143);
        let session_id = crate::history::list_sessions(1)
            .expect("the session list")
            .first()
            .expect("the recorded session")
            .session_id
            .clone();
        let output = String::from_utf8(output).expect("utf8 output");
        assert!(
            output.contains(&format!(
                "To continue this session, run: orca exec resume {session_id}"
            )),
            "{output}"
        );
    }

    #[test]
    fn root_turn_refreshes_plan_mode_context_after_runtime_mode_changes() {
        let mut config = config(SubagentConfig::default());
        config.history_mode = HistoryMode::Disabled;
        let mut thread = RuntimeThread::start(&config, "dynamic plan context").expect("thread");

        config.approval_mode = ApprovalMode::Plan;
        thread
            .run_request(
                &config,
                &ThreadTurnRequest::new("inspect the implementation"),
                Vec::new(),
            )
            .expect("plan turn");
        let plan_context = thread
            .session()
            .conversation()
            .internal_context
            .get(orca_core::conversation::MODE_CONTEXT_FRAGMENT_ID)
            .expect("plan mode context");
        assert!(plan_context.content.contains("[Mode context]"));
        assert!(
            plan_context
                .content
                .contains("exactly one `<proposed_plan>` block")
        );

        config.approval_mode = ApprovalMode::AutoEdit;
        thread
            .run_request(
                &config,
                &ThreadTurnRequest::new("implement the approved plan"),
                Vec::new(),
            )
            .expect("implementation turn");
        let mode_context = thread
            .session()
            .conversation()
            .internal_context
            .get(orca_core::conversation::MODE_CONTEXT_FRAGMENT_ID);
        if crate::shell_readiness_warning(&config).is_some() {
            let mode_context = mode_context.expect("shell readiness context");
            assert!(mode_context.content.contains("Shell availability"));
            assert!(!mode_context.content.contains("<proposed_plan>"));
        } else {
            assert!(mode_context.is_none());
        }
    }

    #[test]
    fn a_switch_into_or_out_of_plan_mode_is_noted_where_it_happens() {
        let mut config = config(SubagentConfig::default());
        config.history_mode = HistoryMode::Disabled;
        let mut thread = RuntimeThread::start(&config, "mid-session plan").expect("thread");
        let notes_before = |thread: &RuntimeThread, prompt: &str| {
            let messages = &thread.session().conversation().messages;
            let at = messages
                .iter()
                .position(
                    |message| matches!(message, Message::User { content, .. } if content == prompt),
                )
                .expect("the turn's prompt");
            messages[..at]
                .iter()
                .rev()
                .take_while(|message| !matches!(message, Message::User { .. }))
                .filter_map(|message| match message {
                    Message::System { content, .. } if content.starts_with("[Plan mode") => {
                        Some(content.lines().next().unwrap_or_default().to_string())
                    }
                    _ => None,
                })
                .collect::<Vec<_>>()
        };

        config.approval_mode = ApprovalMode::AutoEdit;
        thread
            .run_request(&config, &ThreadTurnRequest::new("edit it"), Vec::new())
            .expect("edit turn");
        assert!(notes_before(&thread, "edit it").is_empty());

        // The plan-mode instructions sit in the mode context ahead of the
        // whole history, so a model that sees earlier edit turns after them
        // takes plan mode for over: the switch is noted before the prompt.
        config.approval_mode = ApprovalMode::Plan;
        thread
            .run_request(&config, &ThreadTurnRequest::new("plan it"), Vec::new())
            .expect("plan turn");
        assert_eq!(notes_before(&thread, "plan it"), ["[Plan mode on]"]);
        thread
            .run_request(&config, &ThreadTurnRequest::new("plan more"), Vec::new())
            .expect("second plan turn");
        assert!(notes_before(&thread, "plan more").is_empty());

        config.approval_mode = ApprovalMode::AutoEdit;
        thread
            .run_request(
                &config,
                &ThreadTurnRequest::new("implement the approved plan"),
                Vec::new(),
            )
            .expect("implementation turn");
        assert_eq!(
            notes_before(&thread, "implement the approved plan"),
            ["[Plan mode off]"]
        );
    }

    fn assert_controller_failure_persists_error(use_event_factory: bool) {
        let mut config = config(SubagentConfig::default());
        config.history_mode = HistoryMode::Record;
        config.output_format = OutputFormat::Jsonl;
        let mut thread = RuntimeThread::start(&config, "provider failure").expect("thread");
        let thread_id = thread.thread_id().to_string();
        let request = ThreadTurnRequest::new("mock_provider_error");
        let mut output = Vec::new();

        let status = if use_event_factory {
            let mut events = EventFactory::new(thread_id.clone());
            thread.run_request_with_event_factory(&config, &request, &mut output, &mut events)
        } else {
            thread.run_request(&config, &request, &mut output)
        }
        .expect("provider failure completes the turn");

        assert_eq!(status, RunStatus::Failed);
        let expected_error = Some("mock provider error: api_key=<redacted>");
        assert_eq!(thread.session().completion_error(), expected_error);
        let transcript =
            crate::history::load_session(&thread_id).expect("failed session transcript");
        assert_eq!(transcript.completion_error.as_deref(), expected_error);
        let persisted = std::fs::read_to_string(&transcript.path).expect("session JSONL");
        assert!(!persisted.contains("super-secret"));
    }

    #[test]
    fn controller_default_path_persists_redacted_provider_error() {
        assert_controller_failure_persists_error(false);
    }

    #[test]
    fn controller_event_factory_path_persists_redacted_provider_error() {
        assert_controller_failure_persists_error(true);
    }

    #[test]
    fn hosted_turn_persists_one_user_record_for_one_admitted_prompt() {
        let mut config = config(SubagentConfig::default());
        config.history_mode = HistoryMode::Record;
        config.output_format = OutputFormat::Jsonl;
        let mut thread = RuntimeThread::start(&config, "canonical user turn").expect("thread");
        let request = ThreadTurnRequest::new("persist this prompt once");
        let turn_id = request.turn_id().clone();

        thread
            .run_request(&config, &request, Vec::new())
            .expect("run hosted turn");

        let records = thread
            .session()
            .conversation_records()
            .expect("recorded conversation ledger");
        let projected = crate::thread_store::conversation_records_to_thread_items(
            thread.thread_id(),
            &records,
            None,
            usize::MAX,
        )
        .expect("project recorded conversation ledger");
        let user_records = projected
            .iter()
            .filter(|record| {
                record.item["role"] == "user"
                    && record.item["content"] == "persist this prompt once"
            })
            .collect::<Vec<_>>();

        assert_eq!(
            user_records.len(),
            1,
            "one admitted prompt must have one durable user item: {user_records:#?}"
        );
        assert_eq!(user_records[0].turn_id, turn_id.as_str());
        assert!(user_records[0].item_id.starts_with("item_"));
    }

    #[test]
    fn completed_persistent_root_turn_records_automatic_memory_with_provenance() {
        crate::history::with_redirected_orca_home("auto-memory-completed-root", |home| {
            let cwd = tempfile::tempdir().expect("cwd");
            let mut config = config(SubagentConfig::default());
            config.cwd = Some(cwd.path().to_path_buf());
            config.history_mode = HistoryMode::Record;
            config.auto_memory = true;
            let mut thread = RuntimeThread::start(&config, "automatic memory").expect("thread");
            let session_id = thread.thread_id().to_string();
            let request = ThreadTurnRequest::new(
                "Remember that release qualification requires a clean install smoke test.",
            );
            let turn_id = request.turn_id().to_string();

            let status = thread
                .run_request(&config, &request, Vec::new())
                .expect("successful root turn");

            assert_eq!(status, RunStatus::Success);
            thread.session().wait_for_automatic_memory();
            let candidates = automatic_memory_candidate_files(home);
            assert_eq!(candidates.len(), 1);
            let records = std::fs::read_to_string(&candidates[0]).expect("candidate ledger");
            let candidate: serde_json::Value =
                serde_json::from_str(records.lines().next().expect("candidate")).expect("json");
            assert_eq!(candidate["turn_id"], turn_id);
            assert_eq!(candidate["session_id"], session_id);

            let next_status = thread
                .run_request(
                    &config,
                    &ThreadTurnRequest::new(
                        "What clean install smoke test is required for release qualification?",
                    ),
                    Vec::new(),
                )
                .expect("next turn recalls memory");
            assert_eq!(next_status, RunStatus::Success);
            let recalled = thread
                .session()
                .conversation()
                .internal_context
                .get(orca_core::conversation::MEMORY_CONTEXT_FRAGMENT_ID)
                .expect("recalled memory context");
            assert!(recalled.content.contains("clean install smoke test"));
            assert!(recalled.content.contains(&turn_id));
        });
    }

    #[test]
    fn verification_failed_turn_does_not_record_automatic_memory() {
        crate::history::with_redirected_orca_home("auto-memory-verifier-failed", |home| {
            let cwd = tempfile::tempdir().expect("cwd");
            let mut config = config(SubagentConfig::default());
            config.cwd = Some(cwd.path().to_path_buf());
            config.history_mode = HistoryMode::Record;
            config.auto_memory = true;
            config.verifier = Some("exit 9".to_string());
            let mut thread =
                RuntimeThread::start(&config, "failed automatic memory").expect("thread");

            let status = thread
                .run_request(
                    &config,
                    &ThreadTurnRequest::new("This turn must fail verification."),
                    Vec::new(),
                )
                .expect("verified root turn");

            assert_eq!(status, RunStatus::VerificationFailed);
            assert!(automatic_memory_candidate_files(home).is_empty());
        });
    }

    #[test]
    fn history_disabled_turn_neither_recalls_nor_writes_automatic_memory() {
        crate::history::with_redirected_orca_home("auto-memory-stateless", |home| {
            let cwd = tempfile::tempdir().expect("cwd");
            let mut config = config(SubagentConfig::default());
            config.cwd = Some(cwd.path().to_path_buf());
            config.history_mode = HistoryMode::Disabled;
            config.auto_memory = true;
            let mut thread =
                RuntimeThread::start(&config, "stateless automatic memory").expect("thread");

            let status = thread
                .run_request(
                    &config,
                    &ThreadTurnRequest::new("A stateless turn must not use memory."),
                    Vec::new(),
                )
                .expect("stateless root turn");

            assert_eq!(status, RunStatus::Success);
            assert!(!home.join("memory").exists());
        });
    }

    fn automatic_memory_candidate_files(home: &Path) -> Vec<PathBuf> {
        let projects = home.join("memory/projects");
        let Ok(entries) = std::fs::read_dir(projects) else {
            return Vec::new();
        };
        entries
            .filter_map(Result::ok)
            .map(|entry| entry.path().join("candidates.jsonl"))
            .filter(|path| path.is_file())
            .collect()
    }

    #[test]
    fn hosted_turn_does_not_commit_user_prompt_when_history_append_fails() {
        // This test replaces the transcript directory with a file, which
        // would corrupt the shared process-wide home; it needs the redirect
        // to a private home. The turn executes on this thread, so holding the
        // exclusive env lock cannot deadlock any background host.
        crate::history::with_redirected_orca_home("failed-user-admission", |_| {
            let mut config = config(SubagentConfig::default());
            config.history_mode = HistoryMode::Record;
            config.output_format = OutputFormat::Jsonl;
            let mut thread =
                RuntimeThread::start(&config, "failed user admission").expect("thread");
            let transcript = crate::history::load_session(thread.thread_id()).expect("transcript");
            let transcript_dir = transcript.path.parent().expect("transcript directory");
            std::fs::remove_dir_all(transcript_dir).expect("remove transcript directory");
            std::fs::write(transcript_dir, "block transcript directory recreation")
                .expect("replace transcript directory with file");

            thread
                .run_request(
                    &config,
                    &ThreadTurnRequest::new("must not enter model context"),
                    Vec::new(),
                )
                .expect_err("missing transcript directory must reject turn admission");

            assert!(
                thread
                    .session()
                    .conversation()
                    .messages
                    .iter()
                    .all(|message| {
                        !matches!(
                            message,
                            Message::User { content, .. }
                                if content == "must not enter model context"
                        )
                    }),
                "a failed durable append must not commit the prompt to model context"
            );
            let records = thread
                .session()
                .conversation_records()
                .expect("conversation ledger");
            let projected = crate::thread_store::conversation_records_to_thread_items(
                thread.thread_id(),
                &records,
                None,
                usize::MAX,
            )
            .expect("project conversation ledger");
            assert!(
                projected.iter().all(|record| {
                    record.item["role"] != "user"
                        || record.item["content"] != "must not enter model context"
                }),
                "a failed durable append must not enter the live projection ledger: {projected:#?}"
            );
        });
    }

    /// A normal-tool invocation whose task tools can reach the given registry.
    fn normal_invocation_with_registry(
        registry: &TaskRegistry,
    ) -> crate::runtime_tool_call::RuntimeNormalToolInvocation {
        crate::runtime_normal_tool::normal_invocation_for_test(registry)
    }

    fn subagent_request(id: &str) -> tool_types::ToolRequest {
        tool_types::ToolRequest {
            id: id.to_string(),
            name: tool_types::ToolName::Subagent,
            action: ActionKind::Read,
            target: Some("task".to_string()),
            raw_arguments: Some(serde_json::json!({"mode":"sync"}).to_string()),
        }
    }

    fn tool_request(
        id: &str,
        name: tool_types::ToolName,
        action: ActionKind,
    ) -> tool_types::ToolRequest {
        tool_types::ToolRequest {
            id: id.to_string(),
            name,
            action,
            target: Some("target".to_string()),
            raw_arguments: None,
        }
    }

    fn tool_continuation(request: tool_types::ToolRequest) -> RuntimeTurnContinuation {
        let raw_tool_call = orca_core::conversation::RawToolCall {
            id: request.id.clone(),
            function_name: request.name.as_str().to_string(),
            arguments: request
                .raw_arguments
                .clone()
                .unwrap_or_else(|| "{}".to_string()),
        };
        RuntimeTurnContinuation::from_response(
            orca_core::provider_types::ProviderResponse {
                steps: vec![orca_core::provider_types::ProviderStep::ToolCall(request)],
                assistant_content: Some("Executing the requested tool.".to_string()),
                assistant_reasoning: None,
                tool_calls: vec![raw_tool_call],
                usage: None,
            },
            orca_core::thread_identity::TurnId::new(),
        )
    }

    #[test]
    fn hosted_goal_tool_rejects_unverified_terminal_update_through_runtime_context() {
        // The goal created directly on the shared process-wide store would be
        // recovered as interrupted by a concurrent opener; keep a private
        // goal store for the duration (a thread-local override, invisible to
        // other tests). The turn executes on this thread, so the override is
        // visible to every goal store read it performs.
        let _home = crate::history::redirect_test_orca_home(
            &crate::history::isolated_test_orca_home_subdir("hosted-goal-private"),
        );
        let mut config = config(SubagentConfig::default());
        config.history_mode = HistoryMode::Record;
        config.output_format = OutputFormat::Jsonl;
        config.approval_mode = ApprovalMode::FullAuto;
        let mut thread = RuntimeThread::start(&config, "hosted goal tool").expect("thread");
        let session_id = thread
            .session()
            .session_id()
            .expect("recorded session id")
            .to_string();
        let store = crate::goal_store::GoalStore::load_default().expect("goal store");
        store
            .create_goal(crate::goal_store::CreateGoalInput {
                session_id: session_id.clone(),
                objective: "finish the hosted goal".to_string(),
                token_budget: None,
                now: 1,
            })
            .expect("active goal");

        let progress = ThreadTurnRequest::new("establish live goal progress")
            .with_tool_mode(ThreadTurnToolMode::Goal)
            .with_continuation(tool_continuation(tool_types::ToolRequest {
                id: "goal-progress-1".to_string(),
                name: tool_types::ToolName::TaskList,
                action: ActionKind::Read,
                target: None,
                raw_arguments: Some("{}".to_string()),
            }));
        assert_eq!(
            thread
                .run_request(&config, &progress, Vec::new())
                .expect("run non-goal progress tool"),
            RunStatus::Success
        );

        let update = ThreadTurnRequest::new("complete the hosted goal")
            .with_tool_mode(ThreadTurnToolMode::Goal)
            .with_continuation(tool_continuation(tool_types::ToolRequest {
                id: "goal-update-1".to_string(),
                name: tool_types::ToolName::UpdateGoal,
                action: ActionKind::Read,
                target: None,
                raw_arguments: Some(r#"{"status":"complete"}"#.to_string()),
            }));
        let status = thread
            .run_request(&config, &update, Vec::new())
            .expect("run hosted goal update");

        assert_eq!(
            status,
            RunStatus::Success,
            "hosted goal messages: {:#?}",
            thread.session().conversation().messages
        );
        assert_eq!(
            store
                .project_thread_goal(&session_id)
                .expect("load persisted goal")
                .expect("persisted goal")
                .status,
            orca_core::goal_types::ThreadGoalStatus::Active
        );
        assert!(
            thread
                .session()
                .conversation()
                .messages
                .iter()
                .any(|message| {
                    matches!(
                        message,
                        Message::Tool {
                            tool_call_id,
                            terminal: Some(terminal),
                            ..
                        } if tool_call_id == "goal-update-1"
                            && terminal.status == tool_types::ToolStatus::Failed
                    )
                })
        );
    }

    #[test]
    fn hosted_goal_tool_without_persistent_context_stops_failed_turn() {
        let mut config = config(SubagentConfig::default());
        config.output_format = OutputFormat::Jsonl;
        config.approval_mode = ApprovalMode::FullAuto;
        let mut thread = RuntimeThread::start(&config, "missing goal context").expect("thread");
        assert!(thread.session().session_id().is_none());
        let request = ThreadTurnRequest::new("complete unavailable goal")
            .with_tool_mode(ThreadTurnToolMode::Goal)
            .with_continuation(tool_continuation(tool_types::ToolRequest {
                id: "goal-update-missing-context".to_string(),
                name: tool_types::ToolName::UpdateGoal,
                action: ActionKind::Read,
                target: None,
                raw_arguments: Some(r#"{"status":"complete"}"#.to_string()),
            }));

        let status = thread
            .run_request(&config, &request, Vec::new())
            .expect("goal control failure completes the hosted turn");
        let messages = &thread.session().conversation().messages;
        let matching_results = messages
            .iter()
            .enumerate()
            .filter_map(|(index, message)| match message {
                Message::Tool {
                    tool_call_id,
                    terminal: Some(terminal),
                    ..
                } if tool_call_id == "goal-update-missing-context" => Some((index, terminal)),
                _ => None,
            })
            .collect::<Vec<_>>();

        assert_eq!(
            status,
            RunStatus::Failed,
            "missing-context messages: {messages:#?}"
        );
        assert_eq!(matching_results.len(), 1);
        assert_eq!(matching_results[0].1.status, tool_types::ToolStatus::Failed);
        assert!(
            messages[matching_results[0].0 + 1..]
                .iter()
                .all(|message| !matches!(message, Message::Assistant { .. })),
            "goal control failure must not resume model sampling: {messages:#?}"
        );
    }

    #[test]
    fn hosted_goal_tool_invalid_update_remains_model_recoverable() {
        // The goal created directly on the shared process-wide store would be
        // recovered as interrupted by a concurrent opener; keep a private
        // goal store for the duration (a thread-local override, invisible to
        // other tests). The turn executes on this thread, so the override is
        // visible to every goal store read it performs.
        let _home = crate::history::redirect_test_orca_home(
            &crate::history::isolated_test_orca_home_subdir("hosted-goal-private"),
        );
        let mut config = config(SubagentConfig::default());
        config.history_mode = HistoryMode::Record;
        config.output_format = OutputFormat::Jsonl;
        config.approval_mode = ApprovalMode::FullAuto;
        let mut thread = RuntimeThread::start(&config, "invalid goal update").expect("thread");
        let session_id = thread.session().session_id().unwrap().to_string();
        let store = crate::goal_store::GoalStore::load_default().unwrap();
        store
            .create_goal(crate::goal_store::CreateGoalInput {
                session_id: session_id.clone(),
                objective: "keep correcting the goal update".to_string(),
                token_budget: None,
                now: 1,
            })
            .unwrap();
        let request = ThreadTurnRequest::new("reject invalid goal update")
            .with_tool_mode(ThreadTurnToolMode::Goal)
            .with_continuation(tool_continuation(tool_types::ToolRequest {
                id: "goal-update-invalid".to_string(),
                name: tool_types::ToolName::UpdateGoal,
                action: ActionKind::Read,
                target: None,
                raw_arguments: Some(r#"{"status":"paused"}"#.to_string()),
            }));

        let status = thread
            .run_request(&config, &request, Vec::new())
            .expect("run invalid goal update");
        let messages = &thread.session().conversation().messages;
        let result_index = messages
            .iter()
            .position(|message| {
                matches!(
                    message,
                    Message::Tool {
                        tool_call_id,
                        terminal: Some(terminal),
                        ..
                    } if tool_call_id == "goal-update-invalid"
                        && terminal.status == tool_types::ToolStatus::Failed
                )
            })
            .expect("failed goal tool result");

        assert_eq!(status, RunStatus::Success);
        assert_eq!(
            store
                .project_thread_goal(&session_id)
                .unwrap()
                .unwrap()
                .status,
            orca_core::goal_types::ThreadGoalStatus::Active
        );
        assert!(
            messages[result_index + 1..]
                .iter()
                .any(|message| matches!(message, Message::Assistant { .. })),
            "invalid goal arguments must allow another model sample: {messages:#?}"
        );
    }

    #[test]
    fn hosted_goal_tool_store_failure_stops_failed_turn() {
        // The broken legacy goal fixture must be visible to the goal store
        // through `ORCA_HOME` itself, so this test redirects the variable
        // under the exclusive env lock. The turn executes on this thread, so
        // the exclusive lock cannot deadlock any background host.
        crate::history::with_redirected_orca_home("broken-goal-store", |home| {
            let mut config = config(SubagentConfig::default());
            config.history_mode = HistoryMode::Record;
            config.output_format = OutputFormat::Jsonl;
            config.approval_mode = ApprovalMode::FullAuto;
            let mut thread = RuntimeThread::start(&config, "broken goal store").expect("thread");
            std::fs::write(home.join("goals_1.json"), "{not valid JSON")
                .expect("break goal store fixture");
            let request = ThreadTurnRequest::new("read unavailable goal store")
                .with_tool_mode(ThreadTurnToolMode::Goal)
                .with_continuation(tool_continuation(tool_types::ToolRequest {
                    id: "goal-get-store-failure".to_string(),
                    name: tool_types::ToolName::GetGoal,
                    action: ActionKind::Read,
                    target: None,
                    raw_arguments: Some("{}".to_string()),
                }));

            let status = thread
                .run_request(&config, &request, Vec::new())
                .expect("goal store failure completes turn");
            let messages = &thread.session().conversation().messages;
            let matching_results = messages
                .iter()
                .enumerate()
                .filter(|(_, message)| {
                    matches!(
                        message,
                        Message::Tool {
                            tool_call_id,
                            terminal: Some(terminal),
                            ..
                        } if tool_call_id == "goal-get-store-failure"
                            && terminal.status == tool_types::ToolStatus::Failed
                    )
                })
                .collect::<Vec<_>>();

            assert_eq!(status, RunStatus::Failed);
            assert_eq!(matching_results.len(), 1);
            assert!(
                messages[matching_results[0].0 + 1..]
                    .iter()
                    .all(|message| !matches!(message, Message::Assistant { .. })),
                "goal store failure must not resume model sampling: {messages:#?}"
            );
        });
    }

    #[test]
    fn thread_turn_request_routes_user_input_handler_through_agent_loop() {
        struct AnswerHandler;

        impl RuntimeUserInputHandler for AnswerHandler {
            fn request_user_input(
                &self,
                request: &RuntimeUserInputRequest,
            ) -> io::Result<Option<crate::lifecycle::RuntimeUserInputResponse>> {
                assert_eq!(request.questions[0].header, "Confirm");
                assert_eq!(request.questions[0].question, "Continue?");
                assert_eq!(request.questions[0].options[0].label, "yes");
                Ok(Some(
                    crate::lifecycle::RuntimeUserInputResponse::Submitted {
                        answers: vec![crate::lifecycle::RuntimeUserInputAnswer {
                            question_id: request.questions[0].id.clone(),
                            answers: vec!["yes".to_string()],
                        }],
                    },
                ))
            }
        }

        let mut config = config(SubagentConfig::default());
        config.output_format = OutputFormat::Jsonl;
        config.approval_mode = ApprovalMode::FullAuto;
        let mut thread = RuntimeThread::start(&config, "user input turn").expect("thread");
        let request = ThreadTurnRequest::new("ask Continue?")
            .with_user_input_handler(Arc::new(AnswerHandler));

        let status = thread
            .run_request(&config, &request, Vec::new())
            .expect("run request");

        assert_eq!(status, RunStatus::Success);
        assert!(
            thread
                .session()
                .conversation()
                .messages
                .iter()
                .any(|message| {
                    matches!(
                        message,
                        Message::Tool { content, .. }
                            if content == r#"{"answers":{"Continue?":"yes"}}"#
                    )
                })
        );
    }

    #[test]
    fn thread_turn_request_continuation_does_not_append_user_prompt() {
        let mut config = config(SubagentConfig::default());
        config.output_format = OutputFormat::Jsonl;
        let mut thread = RuntimeThread::start(&config, "continuation turn").expect("thread");
        let response = orca_core::provider_types::ProviderResponse {
            steps: vec![orca_core::provider_types::ProviderStep::MessageDelta(
                "continued".to_string(),
            )],
            assistant_content: Some("continued".to_string()),
            assistant_reasoning: None,
            tool_calls: Vec::new(),
            usage: None,
        };
        let request = ThreadTurnRequest::new("resume marker").with_continuation(
            crate::background_turn::RuntimeTurnContinuation::from_response(
                response,
                orca_core::thread_identity::TurnId::new(),
            ),
        );

        let status = thread
            .run_request(&config, &request, Vec::new())
            .expect("run continuation request");

        assert_eq!(status, RunStatus::Success);
        assert!(
            thread
                .session()
                .conversation()
                .messages
                .iter()
                .all(|message| {
                    !matches!(message, Message::User { content, .. } if content == "resume marker")
                }),
            "continuation requests must not append a fresh user prompt"
        );
        assert!(
            thread.session().conversation().messages.iter().any(|message| {
                matches!(message, Message::Assistant { content, .. } if content.as_deref() == Some("continued"))
            })
        );
    }

    #[test]
    fn existing_turn_request_does_not_append_user_prompt_again() {
        let mut config = config(SubagentConfig::default());
        config.output_format = OutputFormat::Jsonl;
        let mut thread = RuntimeThread::start(&config, "existing turn").expect("thread");
        let initial = ThreadTurnRequest::new("original prompt");
        thread
            .run_request(&config, &initial, Vec::new())
            .expect("run initial generation");
        let original_count = thread
            .session()
            .conversation()
            .messages
            .iter()
            .filter(|message| {
                matches!(message, Message::User { content, .. } if content == "original prompt")
            })
            .count();

        let resumed = ThreadTurnRequest::new("original prompt").with_existing_turn_prompt();
        thread
            .run_request(&config, &resumed, Vec::new())
            .expect("run resumed generation");
        let resumed_count = thread
            .session()
            .conversation()
            .messages
            .iter()
            .filter(|message| {
                matches!(message, Message::User { content, .. } if content == "original prompt")
            })
            .count();

        assert_eq!(original_count, 1);
        assert_eq!(resumed_count, 1);
    }

    #[test]
    fn workflow_ipc_tool_requires_workflow_child_context() {
        let mut context = RuntimeToolActorContext::new("test-run");
        let request = tool_types::ToolRequest {
            id: "mailbox".to_string(),
            name: tool_types::ToolName::WorkflowReadMessages,
            action: ActionKind::Agent,
            target: Some("findings".to_string()),
            raw_arguments: Some(serde_json::json!({ "channel": "findings" }).to_string()),
        };

        let result = context.execute_workflow_ipc_tool(&request, None);

        assert_eq!(result.status, tool_types::ToolStatus::Failed);
        assert!(
            result
                .error
                .as_deref()
                .unwrap_or_default()
                .contains("only available inside workflow child agents")
        );
    }

    #[test]
    fn subagent_batch_respects_parallel_limit() {
        let config = config(SubagentConfig::default());
        let requests = vec![
            subagent_request("a"),
            subagent_request("b"),
            subagent_request("c"),
            subagent_request("d"),
            subagent_request("e"),
            subagent_request("f"),
            subagent_request("g"),
        ];

        assert!(should_run_subagent_batch(&config, &requests[0], 0));
        assert_eq!(collect_subagent_batch(&config, &requests, 0), 7);
    }

    #[test]
    fn async_subagent_skips_sync_batch_path() {
        let config = config(SubagentConfig::default());
        let request = tool_types::ToolRequest {
            id: "async".to_string(),
            name: tool_types::ToolName::Subagent,
            action: ActionKind::Agent,
            target: Some("async task".to_string()),
            raw_arguments: Some(
                serde_json::json!({
                    "description": "async task",
                    "prompt": "inspect later",
                    "mode": "async"
                })
                .to_string(),
            ),
        };

        assert!(!should_run_subagent_batch(&config, &request, 0));
    }

    #[test]
    fn max_parallel_one_uses_sequential_subagent_path() {
        let config = config(
            SubagentConfig {
                max_depth: 2,
                limits: orca_core::subagent_config::SubagentLimits {
                    max_running: 1,
                    ..Default::default()
                },
                ..SubagentConfig::default()
            }
            .normalized(),
        );
        let request = subagent_request("a");

        assert!(!should_run_subagent_batch(&config, &request, 0));
    }

    #[test]
    fn subagent_batch_stops_at_first_non_subagent_tool() {
        let config = config(SubagentConfig::default());
        let mut requests = vec![subagent_request("a"), subagent_request("b")];
        requests.push(tool_types::ToolRequest {
            id: "read".to_string(),
            name: tool_types::ToolName::ReadFile,
            action: ActionKind::Read,
            target: Some("src/main.rs".to_string()),
            raw_arguments: None,
        });
        requests.push(subagent_request("c"));

        assert_eq!(collect_subagent_batch(&config, &requests, 0), 2);
    }

    #[test]
    fn subagent_batch_stops_at_first_async_subagent() {
        let config = config(SubagentConfig::default());
        let async_request = tool_types::ToolRequest {
            id: "async".to_string(),
            name: tool_types::ToolName::Subagent,
            action: ActionKind::Agent,
            target: Some("async task".to_string()),
            raw_arguments: Some(
                serde_json::json!({
                    "description": "async task",
                    "prompt": "inspect later",
                    "mode": "async"
                })
                .to_string(),
            ),
        };
        let requests = vec![subagent_request("a"), async_request, subagent_request("b")];

        assert_eq!(collect_subagent_batch(&config, &requests, 0), 1);
    }

    #[test]
    fn task_read_output_serves_a_child_agent_result() {
        let registry = TaskRegistry::new("session-child-read".to_string());
        let task =
            registry.create_subagent("inspect auth".to_string(), Some("general".to_string()));
        registry
            .complete(&task.id, "finished async audit".to_string())
            .unwrap();
        let invocation = normal_invocation_with_registry(&registry);
        let request = tool_types::ToolRequest {
            id: "read".to_string(),
            name: tool_types::ToolName::TaskReadOutput,
            action: ActionKind::Read,
            target: None,
            raw_arguments: Some(serde_json::json!({ "task_id": task.id }).to_string()),
        };

        let result =
            crate::runtime_normal_tool::execute_runtime_normal_tool_for_test(&invocation, &request);

        assert_eq!(result.status, tool_types::ToolStatus::Completed);
        let payload: serde_json::Value =
            serde_json::from_str(result.output.as_deref().unwrap()).unwrap();
        assert_eq!(payload["task_id"], task.id);
        assert_eq!(payload["kind"], "agent");
        assert_eq!(payload["role"], "general");
        assert_eq!(payload["state"], "terminal");
        assert_eq!(payload["result"], "finished async audit");
        assert_eq!(payload["error"], serde_json::Value::Null);
        assert_eq!(payload["kind"], "agent");
    }

    #[test]
    fn task_read_output_pages_a_child_result_on_character_boundaries() {
        let registry = TaskRegistry::new("session-child-page".to_string());
        let task = registry.create_subagent("inspect large output".to_string(), None);
        // Multi-byte characters must not be split by a cursor boundary.
        registry
            .complete(&task.id, "0123中文结果".to_string())
            .unwrap();
        let invocation = normal_invocation_with_registry(&registry);
        let request = tool_types::ToolRequest {
            id: "read-page".to_string(),
            name: tool_types::ToolName::TaskReadOutput,
            action: ActionKind::Read,
            target: None,
            raw_arguments: Some(serde_json::json!({ "task_id": task.id, "cursor": 4 }).to_string()),
        };

        let result =
            crate::runtime_normal_tool::execute_runtime_normal_tool_for_test(&invocation, &request);

        let payload: serde_json::Value =
            serde_json::from_str(result.output.as_deref().unwrap()).unwrap();
        assert_eq!(payload["result_total_chars"], 8);
        assert_eq!(payload["result_offset"], 4);
        assert!(
            payload["result"].as_str().unwrap().starts_with('中'),
            "a cursor must land on a character boundary: {payload}"
        );
    }

    #[test]
    fn task_read_output_rejects_an_unknown_task() {
        let registry = TaskRegistry::new("session-unknown-task".to_string());
        let invocation = normal_invocation_with_registry(&registry);
        let request = tool_types::ToolRequest {
            id: "read-missing".to_string(),
            name: tool_types::ToolName::TaskReadOutput,
            action: ActionKind::Read,
            target: None,
            raw_arguments: Some(serde_json::json!({ "task_id": "task-missing" }).to_string()),
        };

        let result =
            crate::runtime_normal_tool::execute_runtime_normal_tool_for_test(&invocation, &request);

        assert_eq!(result.status, tool_types::ToolStatus::Failed);
        assert_eq!(
            result.terminal().kind,
            tool_types::ToolResultKind::InvalidInput
        );
        assert!(
            result
                .error
                .as_deref()
                .unwrap_or_default()
                .contains("unknown task"),
            "unexpected error: {:?}",
            result.error
        );
    }

    #[test]
    fn readonly_batch_respects_parallel_limit() {
        let mut config = config(SubagentConfig::default());
        config.tools.max_read_parallel = 2;
        let requests = vec![
            tool_request("a", tool_types::ToolName::ReadFile, ActionKind::Read),
            tool_request("b", tool_types::ToolName::Grep, ActionKind::Read),
            tool_request("c", tool_types::ToolName::ListFiles, ActionKind::Read),
        ];

        assert!(orca_tools::should_run_readonly_batch(
            config.tools.max_read_parallel,
            &requests[0]
        ));
        assert_eq!(
            orca_tools::collect_readonly_batch(config.tools.max_read_parallel, &requests, 0),
            2
        );
    }

    #[test]
    fn readonly_batch_stops_at_first_mutating_tool() {
        let config = config(SubagentConfig::default());
        let requests = vec![
            tool_request("a", tool_types::ToolName::ReadFile, ActionKind::Read),
            tool_request("b", tool_types::ToolName::Bash, ActionKind::Shell),
            tool_request("c", tool_types::ToolName::Grep, ActionKind::Read),
        ];

        assert_eq!(
            orca_tools::collect_readonly_batch(config.tools.max_read_parallel, &requests, 0),
            1
        );
        assert!(!orca_tools::should_run_readonly_batch(
            config.tools.max_read_parallel,
            &requests[1]
        ));
    }

    #[test]
    fn readonly_batch_uses_spec_not_request_action() {
        let config = config(SubagentConfig::default());
        let request = tool_request("a", tool_types::ToolName::ReadFile, ActionKind::Write);

        assert!(orca_tools::should_run_readonly_batch(
            config.tools.max_read_parallel,
            &request
        ));
    }

    #[test]
    fn readonly_batch_rejects_shell_by_capability() {
        let config = config(SubagentConfig::default());
        let request = tool_request("bash", tool_types::ToolName::Bash, ActionKind::Read);

        assert!(!orca_tools::should_run_readonly_batch(
            config.tools.max_read_parallel,
            &request
        ));
    }

    #[test]
    fn approval_action_rejects_caller_supplied_read_for_shell() {
        let request = tool_request("bash", tool_types::ToolName::Bash, ActionKind::Read);
        let registry = McpRegistry::default();

        assert_eq!(
            canonical_action_for_tool(&request, &registry, &[]),
            ActionKind::Shell
        );
    }

    #[test]
    fn readonly_batch_skips_network_actions() {
        let config = config(SubagentConfig::default());
        let request = tool_request("a", tool_types::ToolName::WebSearch, ActionKind::Network);

        assert!(!orca_tools::should_run_readonly_batch(
            config.tools.max_read_parallel,
            &request
        ));
    }

    #[test]
    fn readonly_batch_executes_results_in_request_order() {
        let dir = tempfile::TempDir::new().unwrap();
        std::fs::write(dir.path().join("a.txt"), "alpha").unwrap();
        std::fs::write(dir.path().join("b.txt"), "bravo").unwrap();
        let requests = vec![
            tool_types::ToolRequest {
                target: Some("a.txt".to_string()),
                raw_arguments: Some(r#"{"path":"a.txt"}"#.to_string()),
                ..tool_request("first", tool_types::ToolName::ReadFile, ActionKind::Read)
            },
            tool_types::ToolRequest {
                target: Some("b.txt".to_string()),
                raw_arguments: Some(r#"{"path":"b.txt"}"#.to_string()),
                ..tool_request("second", tool_types::ToolName::ReadFile, ActionKind::Read)
            },
        ];
        let mut events = EventFactory::new("test-run".to_string());
        let mut output = Vec::new();
        let mut sink = EventSink::new(&mut output, OutputFormat::Jsonl);
        let registry = McpRegistry::default();
        let hooks = HookRunner::default();

        let cancel = CancelToken::new();
        let results = crate::runtime_readonly_tool_turn::execute_readonly_batch(
            crate::runtime_readonly_tool_turn::RuntimeReadonlyBatchContext {
                spill_directory: None,
                cwd: dir.path(),
                workspace_read_root: None,
                events: &mut events,
                sink: &mut sink,
                tool_requests: &requests,
                emit_deltas: true,
                mcp_registry: &registry,
                hooks: &hooks,
                cancel: &cancel,
                output_truncation: tool_types::ToolOutputTruncation::default(),
                max_parallel: 2,
                network: None,
                provider_response_ingress: None,
            },
        )
        .unwrap()
        .results;

        assert_eq!(
            results
                .iter()
                .map(|result| result.id.as_str())
                .collect::<Vec<_>>(),
            vec!["first", "second"]
        );
        assert_eq!(results[0].output.as_deref(), Some("alpha"));
        assert_eq!(results[1].output.as_deref(), Some("bravo"));
    }

    #[test]
    fn pre_model_hook_context_is_added_as_pinned_system_message() {
        let mut conversation = Conversation::new();
        conversation.add_system("base system".to_string());
        conversation.add_user("do work".to_string());
        let outcome = HookOutcome {
            modified_target: None,
            injected_context: vec!["policy hint".to_string(), "repo hint".to_string()],
        };

        let model_conversation = conversation_with_hook_context(&conversation, &outcome);

        assert_eq!(conversation.messages.len(), 2);
        assert_eq!(model_conversation.messages.len(), 3);
        assert!(matches!(
            model_conversation.messages.last(),
            Some(orca_core::conversation::Message::System { content, pinned: true, .. })
                if content.contains("policy hint") && content.contains("repo hint")
        ));
    }

    #[test]
    fn agent_tool_policy_context_groups_child_tool_policy() {
        let allowed_tools = vec!["read".to_string(), "edit".to_string()];
        let context =
            AgentToolPolicyContext::new(Some(allowed_tools.as_slice()), Some("review-only"));

        assert_eq!(context.allowed_tools().unwrap(), allowed_tools.as_slice());
        assert_eq!(context.label(), Some("review-only"));
    }

    #[test]
    fn tool_execution_context_groups_tool_services() {
        let cwd = std::env::temp_dir().join("orca-tool-execution-services");
        let instructions = ProjectInstructions::default();
        let memory = MemoryBlock::default();
        let registry = McpRegistry::default();
        let hooks = HookRunner::default();
        let policy = ApprovalPolicy::new(ApprovalMode::FullAuto);

        let context = ToolExecutionContext::new(&cwd, 1, true, &policy).with_services(
            &instructions,
            &memory,
            &registry,
            &hooks,
        );

        assert_eq!(context.cwd(), cwd.as_path());
        assert_eq!(context.subagent_depth(), 1);
        assert!(context.emit_deltas());
        assert!(std::ptr::eq(context.policy(), &policy));
        assert!(std::ptr::eq(context.instructions(), &instructions));
        assert!(std::ptr::eq(context.memory(), &memory));
        assert!(std::ptr::eq(context.mcp_registry(), &registry));
        assert!(std::ptr::eq(context.hooks(), &hooks));
    }

    #[test]
    fn tool_execution_context_groups_runtime_state() {
        let cwd = std::env::temp_dir().join("orca-tool-execution-runtime");
        let policy = ApprovalPolicy::new(ApprovalMode::FullAuto);
        let mut cost_tracker = CostTracker::new(None);
        let cancel = CancelToken::new();
        let task_registry = TaskRegistry::new("tool-execution-runtime".to_string());
        let mut background_workflows = Vec::new();

        let context = ToolExecutionContext::new(&cwd, 0, false, &policy).with_runtime(
            &mut cost_tracker,
            &cancel,
            &task_registry,
            &mut background_workflows,
            None,
        );

        assert_eq!(context.cost_tracker().totals().total_tokens(), 0);
        assert!(std::ptr::eq(context.cancel(), &cancel));
        assert!(std::ptr::eq(context.task_registry(), &task_registry));
        assert_eq!(context.background_workflow_count(), 0);
        assert!(context.workflow_ipc().is_none());
    }

    #[test]
    fn tool_execution_actor_owns_runtime_tool_actor_state() {
        let actor = ToolExecutionActor::new("tool-actor-run");
        let task = actor.active_task().expect("active task");

        assert_eq!(task.kind(), RuntimeTaskKind::Agent);
        assert_eq!(task.status(), RuntimeTaskStatus::Running);
    }

    #[test]
    fn tool_execution_actor_executes_normal_tool_from_context() {
        let cwd = tempfile::tempdir().unwrap();
        std::fs::write(cwd.path().join("tracked.txt"), "hello\n").unwrap();
        let config = config(SubagentConfig::default());
        let mut events = EventFactory::new("tool-actor-execute".to_string());
        let mut sink = EventSink::new(Vec::new(), OutputFormat::Jsonl);
        let request = tool_types::ToolRequest {
            id: "read-file".to_string(),
            name: tool_types::ToolName::ReadFile,
            action: ActionKind::Read,
            target: Some("tracked.txt".to_string()),
            raw_arguments: Some(serde_json::json!({ "path": "tracked.txt" }).to_string()),
        };
        let policy = ApprovalPolicy::new(ApprovalMode::FullAuto);
        let instructions = ProjectInstructions::default();
        let memory = MemoryBlock::default();
        let registry = McpRegistry::default();
        let hooks = HookRunner::default();
        let mut cost_tracker = CostTracker::new(None);
        let cancel = CancelToken::new();
        let task_registry = TaskRegistry::new("tool-actor-execute".to_string());
        let mut background_workflows = Vec::new();
        let mut permission_overlay = crate::lifecycle::TurnPermissionOverlay::default();
        let context = ToolExecutionContext::new(cwd.path(), 0, true, &policy)
            .with_services(&instructions, &memory, &registry, &hooks)
            .with_runtime(
                &mut cost_tracker,
                &cancel,
                &task_registry,
                &mut background_workflows,
                None,
            )
            .with_permission_overlay(&mut permission_overlay);

        let mut actor = ToolExecutionActor::new(events.run_id().to_string());
        let (status, result) = actor
            .execute(
                &config,
                &mut events,
                &mut sink,
                &request,
                context,
                execute_child_agent_loop,
                execute_child_agent_loop,
            )
            .unwrap();

        assert_eq!(status, RunStatus::Success);
        assert_eq!(result.status, tool_types::ToolStatus::Completed);
        assert_eq!(result.id, "read-file");
    }

    #[test]
    fn tool_execution_actor_approval_allows_read_tool_to_continue() {
        let config = config(SubagentConfig::default());
        let mut events = EventFactory::new("tool-actor-approval".to_string());
        let mut sink = EventSink::new(Vec::new(), OutputFormat::Jsonl);
        let request = tool_types::ToolRequest {
            id: "read-file".to_string(),
            name: tool_types::ToolName::ReadFile,
            action: ActionKind::Read,
            target: Some("tracked.txt".to_string()),
            raw_arguments: Some(serde_json::json!({ "path": "tracked.txt" }).to_string()),
        };
        let registry = McpRegistry::default();
        let invocation = prepare_tool_invocation(&request, 0, &registry, &config);
        let policy = ApprovalPolicy::new(ApprovalMode::FullAuto);
        let mut permission_overlay = crate::lifecycle::TurnPermissionOverlay::default();
        let cancel = CancelToken::new();

        let mut actor = ToolExecutionActor::new(events.run_id().to_string());
        let execution = actor.handle_approval(ToolApprovalGateContext {
            config: &config,
            cwd: std::path::Path::new("."),
            events: &mut events,
            sink: &mut sink,
            tool_request: &request,
            invocation: &invocation,
            prepared_patch: None,
            turn_store: None,
            policy: &policy,
            permission_overlay: &mut permission_overlay,
            approval_handler: None,
            cancel: &cancel,
            emit_deltas: true,
            provider_response_ingress: None,
        });

        assert!(execution.outcome.is_none());
        assert!(execution.event_error.is_none());
    }

    #[test]
    fn runtime_tool_router_dispatches_normal_tool() {
        let cwd = tempfile::tempdir().unwrap();
        std::fs::write(cwd.path().join("tracked.txt"), "hello\n").unwrap();
        let config = config(SubagentConfig::default());
        let mut events = EventFactory::new("tool-actor-dispatch".to_string());
        let mut sink = EventSink::new(Vec::new(), OutputFormat::Jsonl);
        let request = tool_types::ToolRequest {
            id: "read-file".to_string(),
            name: tool_types::ToolName::ReadFile,
            action: ActionKind::Read,
            target: Some("tracked.txt".to_string()),
            raw_arguments: Some(serde_json::json!({ "path": "tracked.txt" }).to_string()),
        };
        let registry = McpRegistry::default();
        let instructions = ProjectInstructions::default();
        let memory = MemoryBlock::default();
        let hooks = HookRunner::default();
        let mut cost_tracker = CostTracker::new(None);
        let cancel = CancelToken::new();
        let task_registry = TaskRegistry::new("tool-actor-dispatch".to_string());
        let mut background_workflows = Vec::new();
        let mut permission_overlay = crate::lifecycle::TurnPermissionOverlay::default();
        let mut event_error = None;

        let mut runtime = RuntimeToolActorContext::new(events.run_id().to_string());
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
                emit_deltas: true,
                cost_tracker: &mut cost_tracker,
                cancel: &cancel,
                steer_handle: None,
                task_registry: &task_registry,
                background_workflows: &mut background_workflows,
                workflow_ipc: None,
                permission_overlay: &mut permission_overlay,
                permission_handler: None,
                permission_handler_owned: None,
                user_input_handler: None,
                mcp_elicitation_handler: None,
                extension_stores: None,
                goal_runtime: None,
                goal_turn: None,
                event_error: &mut event_error,
                subagent_child_executor: execute_child_agent_loop,
                workflow_child_executor: execute_child_agent_loop,
                workflow_lifecycle_ingress: None,
                tool_output_ingress: None,
                wait_for_background_workflows: true,
                root_task_id: None,
                task_id: None,
                child_budget: None,
            })
            .unwrap();

        assert_eq!(result.result.status, tool_types::ToolStatus::Completed);
        assert!(event_error.is_none());
    }

    #[test]
    fn runtime_tool_router_merges_normal_permission_delta_before_next_call() {
        let cwd = tempfile::tempdir().expect("cwd");
        let config = config(SubagentConfig::default());
        let mut events = EventFactory::new("normal-permission-carry".to_string());
        let mut sink = EventSink::new(Vec::new(), OutputFormat::Jsonl);
        let requests = ["grant", "observe"].map(|id| tool_types::ToolRequest {
            id: id.to_string(),
            name: tool_types::ToolName::Bash,
            action: ActionKind::Shell,
            target: Some("printf unused".to_string()),
            raw_arguments: None,
        });
        let registry = McpRegistry::default();
        let instructions = ProjectInstructions::default();
        let memory = MemoryBlock::default();
        let hooks = HookRunner::default();
        let mut cost_tracker = CostTracker::new(None);
        let cancel = CancelToken::new();
        let task_registry = TaskRegistry::new("normal-permission-carry".to_string());
        let mut background_workflows = Vec::new();
        let mut permission_overlay = crate::lifecycle::TurnPermissionOverlay::default();
        let permission_handler = AllowTurnPermission;
        let normal_handler = Arc::new(PermissionCarryNormalHandler {
            calls: AtomicUsize::new(0),
        });
        let mut runtime = RuntimeToolActorContext::new(events.run_id().to_string());

        for request in &requests {
            let tool_calls = RuntimeToolCallRuntime::with_normal_handler(normal_handler.clone())
                .expect("normal tool runtime");
            let mut event_error = None;
            let result = RuntimeToolRouter::with_tool_call_runtime(&mut runtime, tool_calls)
                .dispatch(RuntimeToolInvocationContext {
                    schedule_approval: None,
                    parent_conversation: None,
                    config: &config,
                    cwd: cwd.path(),
                    events: &mut events,
                    sink: &mut sink,
                    execution_request: request,
                    prepared_patch: None,
                    goal_mode: false,
                    headless: false,
                    subagent_depth: 0,
                    instructions: &instructions,
                    memory: &memory,
                    mcp_registry: &registry,
                    hooks: &hooks,
                    emit_deltas: false,
                    cost_tracker: &mut cost_tracker,
                    cancel: &cancel,
                    steer_handle: None,
                    task_registry: &task_registry,
                    background_workflows: &mut background_workflows,
                    workflow_ipc: None,
                    permission_overlay: &mut permission_overlay,
                    permission_handler: Some(&permission_handler),
                    permission_handler_owned: None,
                    user_input_handler: None,
                    mcp_elicitation_handler: None,
                    extension_stores: None,
                    goal_runtime: None,
                    goal_turn: None,
                    event_error: &mut event_error,
                    subagent_child_executor: execute_child_agent_loop,
                    workflow_child_executor: execute_child_agent_loop,
                    workflow_lifecycle_ingress: None,
                    tool_output_ingress: None,
                    wait_for_background_workflows: true,
                    root_task_id: None,
                    task_id: None,
                    child_budget: None,
                })
                .expect("dispatch normal call");

            assert_eq!(result.result.status, tool_types::ToolStatus::Completed);
            assert!(event_error.is_none());
        }

        assert_eq!(
            permission_overlay.additional_working_directories(),
            &[PathBuf::from("/sibling-grant")]
        );
        assert_eq!(normal_handler.calls.load(Ordering::Acquire), 2);
    }
}
