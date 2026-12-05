//! TUI protocol values crossing the renderer, runtime, and action boundaries.
//!
//! These values are deliberately kept separate from [`crate::types::AppState`].
//! Producers and consumers import the protocol owner directly.

use orca_core::approval_types::ApprovalMode;
use orca_core::cancel::OperationId;
use orca_core::mcp_types::McpServerConfig;
use orca_core::plan_types::PlanItem;
use orca_core::rewind::{RewindCheckpointView, RewindMode, RewindOutcome};
use orca_runtime::mentions::MentionBindings;
use orca_runtime::runtime_permission::RuntimePermissionRequestKind;
use orca_runtime::surface::{
    RuntimeSurfaceThreadHandle, SurfaceOperationId, SurfaceReadError, SurfaceReadErrorCode,
    SurfaceReadResult, SurfaceReadRevision, TaskTranscriptSnapshot,
};

use crate::clipboard_image::ImagePasteRequest;
use crate::composer_images::ComposerImageAttachment;
use crate::diagnostics::TuiDiagnostic;
use crate::transcript_state::ChatMessage;
use crate::types::SideParentStatus;

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct SessionAttachmentId(u64);

impl SessionAttachmentId {
    pub(crate) const fn new(value: u64) -> Self {
        assert!(value != 0, "session attachment ids start at one");
        Self(value)
    }

    pub(crate) fn next(self) -> Self {
        Self(self.0.wrapping_add(1).max(1))
    }

    pub(crate) const fn value(self) -> u64 {
        self.0
    }
}

#[derive(Debug, Clone)]
pub enum TuiMemoryScope {
    User,
    Project,
}

#[doc(hidden)]
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct GoalDraft {
    pub objective: String,
    pub pending_pastes: Vec<(String, String)>,
}

impl From<String> for GoalDraft {
    fn from(objective: String) -> Self {
        Self {
            objective,
            pending_pastes: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingWorkflowNotification {
    pub id: String,
    pub prompt: String,
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum TuiInteractionKind {
    Approval,
    Permission,
    UserInput,
    McpElicitation,
}

/// Input mode requested by an MCP elicitation event.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum TuiMcpElicitationMode {
    Form,
    Url,
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct TuiInteractionKey {
    pub operation_id: OperationId,
    pub request_id: String,
    pub kind: TuiInteractionKind,
}

impl TuiInteractionKey {
    pub fn new(
        operation_id: OperationId,
        request_id: impl Into<String>,
        kind: TuiInteractionKind,
    ) -> Self {
        Self {
            operation_id,
            request_id: request_id.into(),
            kind,
        }
    }
}

/// Typed outcome of a permission prompt. The bool wire form could only say
/// allow/deny for the current turn; this preserves the user's scope choice
/// (allow once vs. allow for the rest of the session) so the runtime receives
/// the real [`PermissionGrantScope`] instead of a hard-coded `Turn`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TuiPermissionDecision {
    /// Allow this request for the current turn only.
    AllowOnce,
    /// Allow this request and remember it for the rest of the session.
    AllowSession,
    /// Reject this request.
    Deny,
}

impl TuiPermissionDecision {
    pub fn is_allow(self) -> bool {
        matches!(self, Self::AllowOnce | Self::AllowSession)
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TuiUserInputOption {
    pub label: String,
    pub description: String,
    pub preview: Option<String>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TuiUserInputQuestion {
    pub id: String,
    pub header: String,
    pub question: String,
    pub options: Vec<TuiUserInputOption>,
    pub multi_select: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TuiUserInputQuestionnaire {
    pub questions: Vec<TuiUserInputQuestion>,
}

impl TuiUserInputQuestionnaire {
    #[cfg(test)]
    pub(crate) fn single(question: impl Into<String>, choices: Vec<String>) -> Self {
        Self {
            questions: vec![TuiUserInputQuestion {
                id: "question-1".to_string(),
                header: "Question".to_string(),
                question: question.into(),
                options: choices
                    .into_iter()
                    .map(|label| TuiUserInputOption {
                        label,
                        description: String::new(),
                        preview: None,
                    })
                    .collect(),
                multi_select: false,
            }],
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TuiUserInputAnswer {
    pub question_id: String,
    pub answers: Vec<String>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum TuiUserInputResponse {
    Submitted { answers: Vec<TuiUserInputAnswer> },
    Chat { message: String },
    Cancelled,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum TuiInteractionResponse {
    Approval(bool),
    Permission(TuiPermissionDecision),
    /// Legacy single-answer response retained for non-questionnaire clients.
    UserInput(String),
    UserQuestionnaire(TuiUserInputResponse),
    McpElicitation {
        accepted: bool,
        content_json: Option<String>,
    },
}

impl TuiInteractionResponse {
    pub fn kind(&self) -> TuiInteractionKind {
        match self {
            Self::Approval(_) => TuiInteractionKind::Approval,
            Self::Permission(_) => TuiInteractionKind::Permission,
            Self::UserInput(_) | Self::UserQuestionnaire(_) => TuiInteractionKind::UserInput,
            Self::McpElicitation { .. } => TuiInteractionKind::McpElicitation,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum PendingTuiInput {
    UserInput(TuiInteractionKey),
    McpElicitation(TuiInteractionKey),
}

impl PendingTuiInput {
    pub fn key(&self) -> &TuiInteractionKey {
        match self {
            Self::UserInput(key) | Self::McpElicitation(key) => key,
        }
    }
}

#[derive(Debug, Clone)]
pub struct AttachedTuiEvent {
    pub(crate) attachment: Option<SessionAttachmentId>,
    pub(crate) event: TuiEvent,
}

/// Ordered ACP usage/context snapshot, without inventing runtime revisions.
#[doc(hidden)]
#[derive(Debug, Clone, Default, PartialEq)]
pub struct AcpMetricsSnapshot {
    pub usage: orca_core::cost_types::UsageTotals,
    pub context_used_tokens: usize,
    pub context_limit_tokens: usize,
}

#[derive(Clone, Debug)]
pub struct LifecycleDelivery {
    pub(crate) owner: orca_runtime::surface::SurfaceOperationId,
    pub(crate) cursor: orca_runtime::surface::SurfaceCursor,
    pub(crate) delivered: Option<orca_runtime::surface::SequenceNumber>,
    pub(crate) live: bool,
}

impl TuiEvent {
    #[cfg(test)]
    pub(crate) fn into_test_payload(self) -> Self {
        match self {
            Self::Attached(attached) => attached.event.into_test_payload(),
            Self::SurfaceDelivery(delivery) => delivery.1,
            event => event,
        }
    }

    pub(crate) fn accepts_lifecycle(
        &self,
        previous: Option<&LifecycleDelivery>,
        owner: &orca_runtime::surface::SurfaceOperationId,
        cursor: &orca_runtime::surface::SurfaceCursor,
        waiting: bool,
    ) -> bool {
        let Some(previous) = previous.filter(|previous| {
            previous.cursor.thread_id == cursor.thread_id
                && previous.cursor.incarnation == cursor.incarnation
        }) else {
            return !matches!(self, Self::OperationReleased);
        };
        if matches!(self, Self::OperationReleased) {
            return previous.owner == *owner
                && previous
                    .delivered
                    .is_none_or(|last| last <= cursor.next_seq);
        }
        if previous.cursor.next_seq > cursor.next_seq {
            return false;
        }
        match self {
            Self::SessionCompleted { .. }
            | Self::TerminalRecoveryNeeded(_)
            | Self::Compacted { .. }
            | Self::Diagnostic(_) => !previous.live || previous.owner == *owner,
            Self::TurnStarted { .. } | Self::RuntimeTurnStarted { .. }
                if previous.owner == *owner =>
            {
                !waiting
            }
            _ => true,
        }
    }

    pub(crate) fn lifecycle_delivery(
        &self,
        owner: orca_runtime::surface::SurfaceOperationId,
        cursor: orca_runtime::surface::SurfaceCursor,
        previous: Option<&LifecycleDelivery>,
    ) -> LifecycleDelivery {
        if matches!(self, Self::OperationReleased)
            && let Some(previous) = previous
        {
            return LifecycleDelivery {
                cursor: if cursor.next_seq > previous.cursor.next_seq {
                    cursor
                } else {
                    previous.cursor.clone()
                },
                live: false,
                ..previous.clone()
            };
        }
        LifecycleDelivery {
            owner,
            delivered: Some(cursor.next_seq),
            cursor,
            live: !matches!(
                self,
                Self::SessionCompleted { .. }
                    | Self::TerminalRecoveryNeeded(_)
                    | Self::OperationReleased
            ),
        }
    }

    pub(crate) fn at_operation_cursor(
        self,
        routed: bool,
        cursor: &orca_runtime::surface::SurfaceCursor,
        operation: &orca_runtime::surface::SurfaceOperationId,
    ) -> Self {
        if routed
            && (self.owns_operation_status()
                || matches!(
                    self,
                    Self::Diagnostic(_) | Self::Compacted { .. } | Self::OperationUsageFinalized(_)
                ))
        {
            Self::SurfaceDelivery(Box::new((cursor.clone(), self, Some(operation.clone()))))
        } else {
            self.at_surface_cursor(routed, cursor)
        }
    }

    fn owns_operation_status(&self) -> bool {
        matches!(
            self,
            Self::TurnStarted { .. }
                | Self::RuntimeTurnStarted { .. }
                | Self::SessionCompleted { .. }
                | Self::ApprovalNeeded { .. }
                | Self::PermissionApprovalNeeded { .. }
                | Self::McpElicitationRequested { .. }
                | Self::UserInputRequested { .. }
                | Self::TerminalRecoveryNeeded(_)
                | Self::OperationReleased
        )
    }

    pub(crate) fn at_surface_cursor(
        self,
        routed: bool,
        cursor: &orca_runtime::surface::SurfaceCursor,
    ) -> Self {
        if routed {
            Self::SurfaceDelivery(Box::new((cursor.clone(), self, None)))
        } else {
            self
        }
    }
}

#[derive(Clone, Eq, PartialEq)]
pub(crate) struct McpAttachmentConfigs(pub(crate) Vec<orca_core::mcp_types::McpServerConfig>);

impl std::fmt::Debug for McpAttachmentConfigs {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("McpAttachmentConfigs")
            .field("server_count", &self.0.len())
            .finish()
    }
}

#[derive(Debug, Clone)]
#[allow(dead_code)]
pub enum TuiEvent {
    #[doc(hidden)]
    ThreadsCatalogLoaded(Box<crate::console::catalog_loading::CatalogCompletion>),
    #[doc(hidden)]
    SavedCatalogLoaded(Box<crate::surfaces::sessions::SavedCatalogCompletion>),
    #[doc(hidden)]
    ConversationPreviewLoaded {
        session_id: String,
        token: u64,
        result: Result<crate::console::preview::PreviewHistory, String>,
    },
    #[doc(hidden)]
    ReviewLoaded {
        token: u64,
        result: Result<Option<Box<crate::console::review::ReviewSnapshot>>, String>,
    },
    #[doc(hidden)]
    ReviewDiffLoaded {
        token: u64,
        path: String,
        result: Result<crate::console::review::ReviewDiff, String>,
    },
    #[doc(hidden)]
    ReviewPrepared {
        token: u64,
        result: Result<crate::console::review::PreparedReviewAction, String>,
    },
    #[doc(hidden)]
    ReviewWriteFinished {
        token: u64,
        result: Result<String, String>,
    },
    ToolImagesLoaded {
        call_id: String,
        result: Result<Vec<orca_core::conversation::ImageInput>, String>,
    },
    #[doc(hidden)]
    Attached(Box<AttachedTuiEvent>),
    #[doc(hidden)]
    SurfaceDelivery(
        Box<(
            orca_runtime::surface::SurfaceCursor,
            TuiEvent,
            Option<orca_runtime::surface::SurfaceOperationId>,
        )>,
    ),
    TerminalRecoveryNeeded(String),
    #[doc(hidden)]
    SessionAttachmentActivated,
    SideConversationChanged {
        active: bool,
        available: bool,
        parent_thread_id: String,
        parent_title: String,
        parent_status: SideParentStatus,
    },
    SideParentStatusChanged(SideParentStatus),
    /// The hosted controller changed the visible conversation between the
    /// parent thread and one of its live delegated children.  The task id is
    /// the only identity exposed to the TUI; the child thread id remains a
    /// runtime-owned surface binding.
    ChildFocusChanged {
        task_id: Option<String>,
    },
    #[doc(hidden)]
    SurfaceProjectionSynced(Box<crate::surface_projection::SurfaceProjectionState>),
    TurnStarted {
        turn: u32,
        task: Option<TuiTaskLifecycle>,
        started_at_ms: Option<u64>,
    },
    QueuedSubmissionStarted {
        id: u64,
    },
    /// The controller has an operation active: its surface is installed, so a
    /// follow-up queued from now on goes straight to the runtime's queue, behind
    /// it, and the queue shows it. Sent for each operation, ahead of the events
    /// of its turn. `token` is the one the submit that started it carried, if
    /// it was one that carried a token: the operations of nothing else have it.
    OperationActive {
        token: Option<SubmitToken>,
    },
    /// The controller finished handling a message submitted to it without an
    /// operation having become active for it: it was rejected, it failed, or
    /// the runtime queued it behind a turn that was already running. Sent
    /// after whatever it said of that (a rejection, an error), and for every
    /// message submitted that did not start a turn. `token` is the one the
    /// message carried, if any.
    TurnNotStarted {
        token: Option<SubmitToken>,
    },
    PromptQueueUpdated(orca_runtime::prompt_queue::PromptQueueSnapshot),
    AlarmsUpdated(Option<orca_runtime::AlarmsView>),
    SchedulesUpdated(Option<orca_runtime::schedules::SchedulesView>),
    Delivery(orca_runtime::schedules::delivery::PresentedDelivery),
    AlarmLimitReached,
    /// The running turn accepted a `SubmitNow` follow-up; the model sees it
    /// before its next request.
    PromptSteered {
        prompt: String,
    },
    PromptQueueControlUpdated {
        deleted_id: Option<orca_runtime::prompt_queue::QueuedSubmissionId>,
        snapshot: orca_runtime::prompt_queue::PromptQueueSnapshot,
    },
    ReasoningDelta(String),
    MessageDelta(String),
    OpenMessageRestored(String),
    RuntimeTurnRestored(orca_runtime::surface::SurfaceTurnId),
    /// Text of the plan the model proposes, which the runtime streams apart
    /// from its message; in Plan mode, a completed turn's plan opens the
    /// plan approval.
    ProposedPlanDelta(String),
    AssistantAttemptDiscarded,
    ProviderRetry(Option<orca_core::provider_types::ProviderRetry>),
    WorkflowProviderRetry {
        operation_id: SurfaceOperationId,
        retry: Option<orca_core::provider_types::ProviderRetry>,
    },
    AssistantResponseCompleted(Option<String>, Option<String>),
    AssistantStreamClosed,
    AssistantReplyKept(orca_core::conversation::CutShort),
    ToolRequested {
        id: String,
        name: String,
        target: Option<String>,
    },
    /// The script a `run_script` request was made with. Follows the
    /// request's `ToolRequested`.
    ToolScript {
        id: String,
        script: String,
    },
    ToolCallProgress {
        id: String,
        name: Option<String>,
        arguments_bytes: usize,
    },
    ToolOutputDelta {
        id: String,
        chunk: String,
    },
    /// Output as the tool's record holds it from `offset` on. It takes the
    /// place of whatever the row held from there, so a row that already
    /// received the same output as it was written shows it once.
    ToolOutputAt {
        id: String,
        offset: usize,
        chunk: String,
    },
    ToolCompleted {
        id: String,
        name: String,
        status: String,
        output: String,
        diff: Option<String>,
        kind: Option<String>,
    },
    PlanUpdated {
        explanation: Option<String>,
        plan: Vec<PlanItem>,
    },
    WorkflowTasksUpdated(Vec<orca_core::task_types::BackgroundTaskSummary>),
    /// Task state from an inactive attachment. It updates the agent dock but
    /// must not replace the visible child conversation transcript.
    BackgroundTasksUpdated(Vec<orca_core::task_types::BackgroundTaskSummary>),
    TaskStatusUpdated(orca_core::task_types::BackgroundTaskSummary),
    BackgroundTaskOutputAttached {
        task_id: String,
    },
    /// Result of a checkpoint-backed child transcript read. The payload is
    /// deliberately typed so the renderer never needs to inspect runtime
    /// stores or continuation paths.
    TaskTranscriptResult {
        request: TaskTranscriptRequest,
        result: TaskTranscriptResult,
    },
    WorkflowNotification {
        id: String,
        prompt: String,
        status: String,
        summary: String,
    },
    ApprovalNeeded {
        key: TuiInteractionKey,
        tool: String,
        target: Option<String>,
        preview: Option<String>,
    },
    SurfaceRequestSettled(String),
    OperationReleased,
    PermissionApprovalNeeded {
        key: TuiInteractionKey,
        tool: String,
        target: Option<String>,
        preview: Option<String>,
        permission_kind: RuntimePermissionRequestKind,
    },
    UserInputRequested {
        key: TuiInteractionKey,
        questionnaire: TuiUserInputQuestionnaire,
    },
    McpElicitationRequested {
        key: TuiInteractionKey,
        server_name: String,
        mode: TuiMcpElicitationMode,
        message: String,
        url: Option<String>,
        requested_schema_json: Option<String>,
    },
    HistoryLoaded {
        agent_lines: crate::subagent_lines::AnnouncedAgentLines,
        messages: Vec<ChatMessage>,
        plan: Option<(Option<String>, Vec<PlanItem>)>,
        label: String,
    },
    ConversationReprojected {
        agent_lines: crate::subagent_lines::AnnouncedAgentLines,
        messages: Vec<ChatMessage>,
        plan: Option<(Option<String>, Vec<PlanItem>)>,
    },
    /// Authoritative ACP replica replacement; preserves live interaction state.
    AcpTranscriptSynced {
        messages: Vec<ChatMessage>,
    },
    AcpMetricsUpdated(AcpMetricsSnapshot),
    NewSessionStarted,
    SessionProjectionReset(Box<crate::surface_projection::SurfaceProjectionState>),
    ReturnedMainProjection(
        Box<crate::surface_projection::SurfaceProjectionState>,
        Option<LifecycleDelivery>,
    ),
    /// Opens a finished task's read-only view without a live child subscription.
    FinishedChildProjection {
        task_id: String,
        main_status: crate::types::SideParentStatus,
        projection: Option<Box<crate::surface_projection::SurfaceProjectionState>>,
        closed_queue: Option<orca_runtime::prompt_queue::PromptQueueSnapshot>,
    },
    /// Installs a live child projection. Subscription recovery keeps the
    /// existing input context and sends no `input_context`.
    ChildProjectionReset {
        task_id: String,
        main_status: Option<SideParentStatus>,
        projection: Box<crate::surface_projection::SurfaceProjectionState>,
        input_context: Option<ChildInputContext>,
    },
    SavedSessionsUpdated {
        sessions: Vec<orca_runtime::history::SessionSummary>,
        next_offset: Option<usize>,
        backfill_complete: bool,
        notice: String,
    },
    SavedSessionActionFailed(String),
    StartupWarning(String),
    Notice(String),
    /// The runtime would not move the running turn to the background: the
    /// turn goes on in the foreground, and the text says why.
    TurnKeptInForeground(String),
    /// A round of a turn the runtime started by itself (the next queued
    /// message, or a wake for background agents that finished); `turn_id`
    /// names the turn, the same for each of its rounds.
    RuntimeTurnStarted {
        turn_id: String,
        wake: Option<orca_runtime::runtime_host::RuntimeWake>,
    },
    /// A turn moved to the background parked on a tool call that needs an
    /// answer before it can continue.
    BackgroundApprovalNeeded {
        call_id: Option<String>,
        tool: Option<String>,
    },
    MentionSearchDirty {
        generation: orca_file_search::SessionGeneration,
    },
    MentionCatalogDirty {
        generation: u64,
    },
    MentionRuntimeReady(RuntimeSurfaceThreadHandle),
    ChildQueueUpdated {
        thread_id: String,
        attachment: SessionAttachmentId,
        snapshot: orca_runtime::prompt_queue::PromptQueueSnapshot,
        edit: Option<ChildQueueEdit>,
    },
    CommittedChildUserMessage(ChatMessage),
    ClipboardImagePasteCompleted {
        request_id: u64,
        result: Result<Vec<crate::clipboard_image::ClipboardImagePayload>, String>,
    },
    QueuedMessagesReturned {
        task_id: String,
        label: String,
        entries: Vec<orca_runtime::prompt_queue::QueuedSubmission>,
    },
    SubmissionRejected {
        routing_refusal: bool,
        token: Option<SubmitToken>,
        /// Roll back the local turn presentation when the submit entered it.
        reset_turn: bool,
        queued_id: Option<u64>,
        prompt: String,
        bindings: MentionBindings,
        images: Vec<ComposerImageAttachment>,
        message: String,
    },
    /// A follow-up or a queue edit that was not delivered because the
    /// controller runs a turn on another conversation than the one on
    /// screen. Unlike `SubmissionRejected` and `OperationRejected` it leaves
    /// the conversation in view, which may be running, as it is: it gives
    /// the text back, when there is any, and says why.
    RefusedElsewhere {
        prompt: Option<String>,
        bindings: MentionBindings,
        images: Vec<ComposerImageAttachment>,
        message: String,
    },
    OperationRejected(String),
    SideConversationToggleRejected {
        message: String,
        ends_operation: bool,
    },
    AlarmControlRejected(String),
    ScheduleCommandDone(String),
    ScheduleCommandRejected(String),
    CommandAccepted(OptimisticCommand),
    CommandRefused {
        text: String,
        action: Option<OptimisticCommand>,
    },
    Diagnostic(TuiDiagnostic),
    Error(String),
    /// The ACP attachment behind the TUI ended for good: it could not attach,
    /// or gave up reconnecting. Nothing would answer input any more, so the
    /// TUI exits and prints why.
    BackendExited(String),
    /// SIGINT, SIGTERM or SIGHUP asked the TUI to stop (unix; see
    /// `termination_signals`), or its terminal hung up, which counts as the
    /// SIGHUP that usually comes with it. The TUI quits as an ordinary exit
    /// does, with the signal's exit code.
    TerminationSignal {
        signal: orca_runtime::termination_signals::TerminationSignal,
    },
    CompactionStarted,
    OperationUsageFinalized(orca_core::cost_types::UsageTotals),
    SessionCompleted {
        status: String,
    },
    RecapPending {
        request_id: orca_runtime::recap::RecapRequestId,
        attachment: SessionAttachmentId,
        source: orca_runtime::recap::RecapSourceFence,
        trigger: orca_runtime::recap::RecapTrigger,
    },
    RecapReady {
        request_id: orca_runtime::recap::RecapRequestId,
        attachment: SessionAttachmentId,
        source: orca_runtime::recap::RecapSourceFence,
        text: String,
        usage: orca_runtime::recap::RecapUsage,
    },
    RecapFailed {
        request_id: orca_runtime::recap::RecapRequestId,
        attachment: SessionAttachmentId,
        source: orca_runtime::recap::RecapSourceFence,
        message: String,
    },
    RecapSkipped {
        request_id: orca_runtime::recap::RecapRequestId,
        attachment: SessionAttachmentId,
        reason: orca_runtime::recap::RecapSkipReason,
    },
    Compacted {
        before_messages: usize,
        after_messages: usize,
        reason: String,
        strategy: String,
        collapsed_messages: usize,
        status_text: String,
    },
    SettingsReply {
        id: u64,
        result: Result<(), String>,
    },
    SettingsUpdated {
        model: String,
        reasoning_effort: orca_core::config::ReasoningEffort,
        approval_mode: ApprovalMode,
    },
    PlanImplementationStarted {
        prompt: String,
    },
    GoalStatus(Option<orca_core::goal_types::ThreadGoal>),
    Backtracked {
        prompt: String,
    },
    NothingToBacktrack,
    /// The rewindable checkpoints of the conversation in view, listed when
    /// `/rewind` opens: the rewind dialog shows them, or says there are none.
    RewindCheckpoints(Vec<RewindCheckpointView>),
    RewindDisabled,
    RewindPreviewFailed {
        target: String,
        mode: RewindMode,
        message: String,
    },
    /// The dry-run of a rewind: what applying its mode to its target would
    /// do, for the dialog's confirm page.
    RewindPreviewed(RewindOutcome),
    /// A rewind was applied: the conversation is truncated before the
    /// `user_ordinal`-th user message, the prompt of the target message is
    /// restored to the composer, and the files report describes what
    /// changed.
    RewindCompleted(RewindOutcome),
    /// A rewind, or its dry-run, failed: the dialog stays open, showing the
    /// error, so the user can pick again or cancel.
    RewindFailed(String),
    /// The reconnect, login or logout `/mcp` started for the MCP server the
    /// catalog names `server` is over, however it went.
    McpActionFinished {
        server: String,
    },
    /// The login `/mcp` runs for the MCP server the catalog names `server`
    /// asked the browser to open `url`, which the panel shows for a user who
    /// has no browser to open.
    McpLoginUrl {
        server: String,
        url: String,
    },
    /// What the MCP server the catalog names `server` made of its prompt
    /// `prompt`, which `/mcp__{server}__{prompt}` ran in the conversation
    /// `attachment` as the run `token`: the message to send as the user's
    /// there, as the composer holds one (its text, then a label for each
    /// attached image), or what the conversation says instead.
    McpPromptExpanded {
        server: String,
        prompt: String,
        attachment: Option<SessionAttachmentId>,
        token: u64,
        message: Result<(String, Vec<ComposerImageAttachment>), ChatMessage>,
    },
    /// How the MCP servers that started with the TUI stand now, before a
    /// thread has taken them: once a thread's catalog is in view, it is the
    /// one `/mcp` shows.
    McpCatalogPrestart(crate::surface_projection::McpCatalogView),
    MainMcpCatalogWhileVisiting(crate::surface_projection::McpCatalogView),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TuiTaskLifecycle {
    pub id: String,
    pub kind: String,
    pub status: String,
    pub turn: u32,
}

/// A read-only child transcript lookup. The runtime validates the task's
/// current surface publication revision before returning any transcript content.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskTranscriptRequest {
    pub task_id: String,
    pub expected_revision: u64,
}

/// A safe, UI-owned representation of a runtime transcript read error.
/// `current_revision` is present only for stale task fences; no opaque runtime
/// token or filesystem path crosses this boundary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskTranscriptError {
    pub code: SurfaceReadErrorCode,
    pub message: String,
    pub current_revision: Option<u64>,
}

/// Typed result consumed by the TUI transcript detail state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TaskTranscriptResult {
    Found(TaskTranscriptSnapshot),
    NotFound(TaskTranscriptError),
    Invalid(TaskTranscriptError),
    Stale(TaskTranscriptError),
    Unavailable(TaskTranscriptError),
}

impl TaskTranscriptResult {
    pub(crate) fn invalid(message: impl Into<String>) -> Self {
        Self::Invalid(TaskTranscriptError {
            code: SurfaceReadErrorCode::InvalidRequest,
            message: message.into(),
            current_revision: None,
        })
    }

    pub(crate) fn unavailable(message: impl Into<String>) -> Self {
        Self::Unavailable(TaskTranscriptError {
            code: SurfaceReadErrorCode::RuntimeUnavailable,
            message: message.into(),
            current_revision: None,
        })
    }

    pub(crate) fn from_surface(result: SurfaceReadResult<TaskTranscriptSnapshot>) -> Self {
        match result {
            SurfaceReadResult::Found { value, .. } => Self::Found(value),
            SurfaceReadResult::NotFound { error, .. } => Self::NotFound(error.into()),
            SurfaceReadResult::Invalid { error, .. } => Self::Invalid(error.into()),
            SurfaceReadResult::Stale { error, .. } => Self::Stale(error.into()),
            SurfaceReadResult::Unavailable { error, .. } => Self::Unavailable(error.into()),
        }
    }
}

impl From<SurfaceReadError> for TaskTranscriptError {
    fn from(error: SurfaceReadError) -> Self {
        let current_revision = match error.current_revision {
            Some(SurfaceReadRevision::Task { revision, .. }) => Some(revision.get()),
            _ => None,
        };
        // Runtime diagnostics can contain provider-controlled text. Keep the
        // TUI contract on stable, path-free messages rather than forwarding a
        // raw error string across the surface boundary.
        let message = match error.code {
            SurfaceReadErrorCode::InvalidRequest => "invalid task transcript request",
            SurfaceReadErrorCode::NotFound => "task transcript was not found",
            SurfaceReadErrorCode::StaleRevision => "task transcript revision is stale",
            SurfaceReadErrorCode::BindingMismatch => "task transcript binding is invalid",
            SurfaceReadErrorCode::CapabilityDenied => "task transcript access was denied",
            SurfaceReadErrorCode::ThreadOwnedElsewhere => {
                "task transcript belongs to another thread"
            }
            SurfaceReadErrorCode::ThreadClosed => "task transcript thread is closed",
            SurfaceReadErrorCode::InvalidCursor
            | SurfaceReadErrorCode::StoreUnavailable
            | SurfaceReadErrorCode::RuntimeUnavailable => "task transcript is unavailable",
        }
        .to_string();
        Self {
            code: error.code,
            message,
            current_revision,
        }
    }
}

/// A number the renderer gives a submit it must know the fate of, so that the
/// events about it can be told from those about the commands and turns that
/// came before it: a submit and the operation it starts are matched by this,
/// not by the order the events come in.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SubmitToken(u64);

impl SubmitToken {
    pub(crate) fn new(number: u64) -> Self {
        Self(number)
    }
}

#[derive(Clone, Debug)]
pub struct ChildInputContext {
    pub(crate) owner: String,
    pub(crate) thread_id: String,
    pub(crate) surface: RuntimeSurfaceThreadHandle,
    pub(crate) roots: Vec<std::path::PathBuf>,
    pub(crate) scheduled_label: Option<String>,
}

#[derive(Clone, Debug)]
pub enum ChildQueueEdit {
    Deleted(orca_runtime::prompt_queue::QueuedSubmissionId),
    RevisionConflict {
        id: orca_runtime::prompt_queue::QueuedSubmissionId,
        message: String,
    },
}

/// The destination the renderer accepted before it deferred or sent a message.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct SubmissionTarget {
    pub(crate) destination: MessageTarget,
    pub(crate) attachment: Option<SessionAttachmentId>,
    pub(crate) main_thread: Option<String>,
    pub(crate) operation: Option<SurfaceOperationId>,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) enum MessageTarget {
    #[default]
    Main,
    Side {
        thread: String,
    },
    Agent {
        owner: String,
        task_id: String,
        thread: String,
    },
    ReadOnly,
}

impl SubmissionTarget {
    pub(crate) fn is_agent_view(&self) -> bool {
        matches!(
            self.destination,
            MessageTarget::Agent { .. } | MessageTarget::ReadOnly
        )
    }
}

#[derive(Debug, Clone)]
pub enum ScheduleCommand {
    Pause { id: String },
    Resume { id: String },
    Delete { id: String },
    RunNow { id: String },
}

#[derive(Debug, Clone)]
pub enum UserAction {
    OpenToolImages {
        call_id: String,
    },
    StartSideConversation {
        prompt: Option<String>,
    },
    ToggleSideConversation,
    CloseSideConversation,
    /// Focus a live child whose surface binding was visible at
    /// `expected_revision`. The controller re-reads the parent surface and
    /// rejects stale or unbound requests before changing attachments.
    FocusChildThread {
        task_id: String,
        expected_revision: u64,
    },
    /// Return from a live child attachment to the exact parent attachment.
    ReturnToParentThread,
    NewSession,
    ForkCurrentSession {
        title: Option<String>,
    },
    RenameCurrentSession {
        title: String,
    },
    ResumeSavedSession {
        session_id: String,
    },
    ForkSavedSession {
        session_id: String,
    },
    RenameSavedSession {
        session_id: String,
        title: String,
    },
    ArchiveSavedSession {
        session_id: String,
    },
    UnarchiveSavedSession {
        session_id: String,
    },
    DeleteSavedSession {
        session_id: String,
    },
    Submit(String, SubmissionTarget),
    SubmitWithMentions {
        target: SubmissionTarget,
        prompt: String,
        bindings: MentionBindings,
        images: Vec<ComposerImageAttachment>,
        /// Names this submit to the renderer that sent it: the events that say
        /// whether a turn started for it (`TuiEvent::OperationActive`,
        /// `TuiEvent::TurnNotStarted`) carry it back, and those of any other
        /// submit or operation do not.
        token: Option<SubmitToken>,
    },
    QueuePrompt {
        target: SubmissionTarget,
        prompt: String,
        bindings: MentionBindings,
        images: Vec<ComposerImageAttachment>,
    },
    /// `Ctrl+Enter` while a turn runs: steer the follow-up into the running
    /// turn when it can take it, else queue it ahead of every other one.
    SubmitNow {
        target: SubmissionTarget,
        prompt: String,
        bindings: MentionBindings,
        images: Vec<ComposerImageAttachment>,
    },
    PromptQueueControl(
        orca_runtime::prompt_queue::PromptQueueAction,
        SubmissionTarget,
    ),
    AlarmControl(orca_runtime::runtime_host::AlarmControl),
    ScheduleCommand(ScheduleCommand),
    SubmitQueued {
        target: SubmissionTarget,
        id: u64,
        prompt: String,
        bindings: MentionBindings,
        images: Vec<ComposerImageAttachment>,
    },
    PasteImages {
        request_id: u64,
        request: ImagePasteRequest,
    },
    ImplementApprovedPlan {
        prompt: String,
        approval_mode: ApprovalMode,
    },
    SubmitWorkflowNotification(PendingWorkflowNotification),
    RunWorkflow {
        name: String,
        args: Option<String>,
    },
    SetModel(String),
    Remember {
        scope: TuiMemoryScope,
        note: String,
    },
    Compact,
    GoalShow,
    GoalSet(GoalDraft),
    GoalEdit(GoalDraft),
    GoalClear,
    GoalPause,
    GoalResume,
    ResolveBackgroundApproval {
        id: String,
        approved: bool,
    },
    StopTask {
        task_id: String,
        origin: orca_runtime::surface::StopOrigin,
        target: Option<SubmissionTarget>,
    },
    ResumeTask {
        task_id: String,
    },
    RetryTask {
        task_id: String,
    },
    FollowUpTask {
        task_id: String,
        prompt: String,
    },
    ForegroundTask {
        task_id: String,
    },
    ReadTaskTranscript(TaskTranscriptRequest),
    RespondToInteraction {
        key: TuiInteractionKey,
        response: TuiInteractionResponse,
    },
    Backtrack,
    /// `/rewind`: list the conversation's rewindable checkpoints, which come
    /// back as `TuiEvent::RewindCheckpoints`.
    ListRewindCheckpoints,
    /// `/rewind`: apply `mode` to the checkpoint `target`, or with
    /// `dry_run`, report what that would do as `TuiEvent::RewindPreviewed`.
    RewindToCheckpoint {
        target: String,
        mode: RewindMode,
        dry_run: bool,
    },
    BackgroundCurrentTurn,
    Interrupt,
    Cancel,
    ResumeOperation {
        operation_id: SurfaceOperationId,
    },
    CancelOperation {
        operation_id: SurfaceOperationId,
    },
    RequestRecap,
    RequestAutomaticRecap {
        focus_cycle: u64,
    },
    CancelRecap,
    /// `r` in `/mcp`: reconnect the MCP server named `server` (its config
    /// or catalog name).
    McpReconnect {
        server: String,
    },
    /// `l` in `/mcp`: log in to the MCP server with OAuth in the browser,
    /// then reconnect it. `cancel` stops the login until the browser is back
    /// with a code.
    McpLogin {
        server: McpServerConfig,
        cancel: orca_mcp::oauth::McpLoginCancel,
    },
    /// `o` in `/mcp`: delete the login saved for the MCP server with this
    /// config name, then reconnect it.
    McpLogout {
        server: String,
    },
    /// `/mcp__{server}__{prompt} args…` in the conversation `attachment`:
    /// have the MCP server the catalog names `server` expand its prompt
    /// `prompt` with `arguments` (name, value), which `McpPromptExpanded`
    /// brings back with the run's `token`.
    RunMcpPrompt {
        target: SubmissionTarget,
        server: String,
        prompt: String,
        arguments: Vec<(String, String)>,
        attachment: Option<SessionAttachmentId>,
        token: u64,
    },
    /// First-run setup is done: the workspace's security disclosure was
    /// accepted and an API key is set. The MCP servers held back until then
    /// start connecting.
    SetupFinished,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OptimisticCommand {
    NewSession,
    ResumeSavedSession,
    ForkCurrentSession,
    ForkSavedSession,
    RenameCurrentSession,
    Compact,
    RunWorkflow,
    GoalSet,
    GoalEdit,
    GoalClear,
    GoalPause,
    GoalResume,
}

impl UserAction {
    pub(crate) fn optimistic_command(&self) -> Option<OptimisticCommand> {
        Some(match self {
            Self::NewSession => OptimisticCommand::NewSession,
            Self::ResumeSavedSession { .. } => OptimisticCommand::ResumeSavedSession,
            Self::ForkCurrentSession { .. } => OptimisticCommand::ForkCurrentSession,
            Self::ForkSavedSession { .. } => OptimisticCommand::ForkSavedSession,
            Self::RenameCurrentSession { .. } => OptimisticCommand::RenameCurrentSession,
            Self::Compact => OptimisticCommand::Compact,
            Self::RunWorkflow { .. } => OptimisticCommand::RunWorkflow,
            Self::GoalSet(_) => OptimisticCommand::GoalSet,
            Self::GoalEdit(_) => OptimisticCommand::GoalEdit,
            Self::GoalClear => OptimisticCommand::GoalClear,
            Self::GoalPause => OptimisticCommand::GoalPause,
            Self::GoalResume => OptimisticCommand::GoalResume,
            _ => return None,
        })
    }

    pub(crate) fn command_refused(&self, text: String) -> TuiEvent {
        TuiEvent::CommandRefused {
            text,
            action: self.optimistic_command(),
        }
    }

    pub(crate) fn stop_task(task_id: String) -> Self {
        Self::StopTask {
            task_id,
            origin: orca_runtime::surface::StopOrigin::AgentsPanel,
            target: None,
        }
    }

    pub(crate) fn submission_target(&self) -> Option<&SubmissionTarget> {
        match self {
            Self::Submit(_, target)
            | Self::SubmitWithMentions { target, .. }
            | Self::QueuePrompt { target, .. }
            | Self::SubmitNow { target, .. }
            | Self::SubmitQueued { target, .. }
            | Self::PromptQueueControl(_, target) => Some(target),
            _ => None,
        }
    }
}
