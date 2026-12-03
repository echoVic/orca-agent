use crossbeam_channel as mpsc;
use std::collections::BTreeSet;
use std::error::Error;
use std::fmt;
use std::io;
use std::time::{Duration, Instant};

use orca_core::config::RunConfig;
use orca_core::conversation::{ImageInput, ImageSource};
use orca_core::task_types::{BackgroundTaskSummary, TaskStatus, TaskType};
use orca_runtime::runtime_host::HostedTurnRequest;
use orca_runtime::surface::{
    AttachResult, BackgroundTarget, DisplayText, ExpectedGoal, FreshAttachRequest,
    GoalMutationAction, GoalRunInput, GoalTokenBudgetUpdate, MutationCommitAck, MutationReply,
    MutationTarget, NonEmptyText, NonEmptyVec, OperationIngressCorrelation, OperationKind,
    OperationPatch, OperationRequestIntent, OperationSettingsPreparation, OperationTerminal,
    OptionalProcessLocalCancel, PinnedContextAction, PinnedContextSourceRevision,
    PinnedUserRevision, ReplayabilityRequest, RuntimeSettingsPatch, RuntimeSurfaceClientHandle,
    RuntimeSurfaceHandle, RuntimeSurfaceThreadHandle, SessionMetadataPatch,
    SessionMetadataPrecondition, SessionMetadataRevision, Sha256Digest, StaleMutationError,
    SurfaceAllowDeny, SurfaceAttachmentRole, SurfaceCapability, SurfaceCatalogEntryId,
    SurfaceClientCommandError, SurfaceClientInteractionAnswer, SurfaceCursor, SurfaceEvent,
    SurfaceFactFamily, SurfaceGoal, SurfaceGoalFence, SurfaceImageDetail, SurfaceImageSource,
    SurfaceInputRequest, SurfaceInputRequestBlock, SurfaceInteractionKind,
    SurfaceMcpPromptExpansion, SurfaceMcpServerAction, SurfaceMcpServerStatus,
    SurfaceMutationErrorCode, SurfaceOperationId, SurfacePinnedContextEntry,
    SurfacePinnedContextKind, SurfaceRequestId, SurfaceSettingsSnapshot, SurfaceSnapshot,
    SurfaceSubscriptionItem, SurfaceTaskFence, SurfaceTaskId, SurfaceUnavailableReason,
    SurfaceWorkflowRunId, TaskControlAction, TaskRevision, TransferBackgroundOutput,
    UncommittedMutation, WaitOperationTerminalResult, WorkflowCatalogRevision,
    WorkflowControlAction, WorkflowPatch,
};

use crate::hosted_runtime::TuiHostedOperationOutcome;
use crate::operation_controller::{SurfacePresentationCancellation, TuiSurfaceTaskControl};
use crate::protocol::{TaskTranscriptRequest, TaskTranscriptResult, TuiEvent};
use crate::surface_projection::{
    GoalProjectionPresentation, SurfaceProjectionState, TuiSurfaceProjection,
    operation_terminal_events,
};

#[derive(Debug)]
pub(crate) struct TerminalRecoveryRequired(&'static str);

#[cfg(test)]
pub(crate) fn terminal_recovery_error_for_test(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::Other, TerminalRecoveryRequired(message))
}

impl fmt::Display for TerminalRecoveryRequired {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.0)
    }
}

impl Error for TerminalRecoveryRequired {}

#[derive(Debug)]
pub(crate) enum SessionMetadataUpdateError {
    Stale { error: StaleMutationError },
    Other(io::Error),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct TuiSessionMetadataCommit {
    pub(crate) metadata_revision: SessionMetadataRevision,
    pub(crate) thread_cursor: SurfaceCursor,
}

impl SessionMetadataUpdateError {
    pub(crate) fn is_stale(&self) -> bool {
        matches!(self, Self::Stale { .. })
    }
}

impl fmt::Display for SessionMetadataUpdateError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Stale { error } => formatter.write_str(error.error().message.as_str()),
            Self::Other(error) => error.fmt(formatter),
        }
    }
}

impl Error for SessionMetadataUpdateError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Stale { .. } => None,
            Self::Other(error) => Some(error),
        }
    }
}

impl From<io::Error> for SessionMetadataUpdateError {
    fn from(error: io::Error) -> Self {
        Self::Other(error)
    }
}

pub(crate) fn is_terminal_recovery_error(error: &io::Error) -> bool {
    error
        .get_ref()
        .and_then(|source| source.downcast_ref::<TerminalRecoveryRequired>())
        .is_some()
}

struct SurfaceRunGuard<'a> {
    surface: &'a RuntimeSurfaceHandle,
    client: RuntimeSurfaceClientHandle,
    controller: &'a TuiSurfaceTaskControl,
    operation_id: Option<SurfaceOperationId>,
    controller_installed: bool,
    cancel_on_drop: bool,
}

struct SurfaceActivationGuard<'a> {
    controller: &'a TuiSurfaceTaskControl,
    pending: bool,
}

impl<'a> SurfaceActivationGuard<'a> {
    fn begin(controller: &'a TuiSurfaceTaskControl) -> io::Result<Self> {
        controller.begin_surface_activation()?;
        Ok(Self {
            controller,
            pending: true,
        })
    }

    fn disarm(&mut self) {
        self.pending = false;
    }
}

impl Drop for SurfaceActivationGuard<'_> {
    fn drop(&mut self) {
        if self.pending {
            self.controller.cancel_surface_activation();
        }
    }
}

impl<'a> SurfaceRunGuard<'a> {
    fn new(
        surface: &'a RuntimeSurfaceHandle,
        client: RuntimeSurfaceClientHandle,
        controller: &'a TuiSurfaceTaskControl,
    ) -> Self {
        Self {
            surface,
            client,
            controller,
            operation_id: None,
            controller_installed: false,
            cancel_on_drop: true,
        }
    }

    fn bind_operation(&mut self, operation_id: SurfaceOperationId) {
        self.operation_id = Some(operation_id);
    }

    fn controller_installed(&mut self) {
        self.controller_installed = true;
    }

    fn terminal_observed(&mut self) {
        self.cancel_on_drop = false;
    }

    fn preserve_operation(&mut self) {
        self.cancel_on_drop = false;
    }

    fn operation_started(&mut self) {
        self.cancel_on_drop = true;
    }
}

impl Drop for SurfaceRunGuard<'_> {
    fn drop(&mut self) {
        if self.cancel_on_drop {
            if let Some(operation_id) = self.operation_id.as_ref() {
                let _ = self
                    .client
                    .cancel_operation(SurfaceRequestId::new(), operation_id.clone());
            }
        }
        if self.controller_installed {
            if let Some(operation_id) = self.operation_id.as_ref() {
                self.controller.complete_surface(operation_id);
            }
        }
        detach(self.surface, &self.client);
    }
}

pub(crate) fn run(
    thread: &RuntimeSurfaceThreadHandle,
    request: HostedTurnRequest,
    config: RunConfig,
    controller: &TuiSurfaceTaskControl,
    event_tx: &mpsc::Sender<TuiEvent>,
) -> io::Result<TuiHostedOperationOutcome> {
    run_typed_thread(thread, request, config, controller, event_tx)
}

pub(crate) fn resume_recovered_operation(
    thread: &RuntimeSurfaceThreadHandle,
    operation_id: &SurfaceOperationId,
    controller: &TuiSurfaceTaskControl,
    event_tx: &mpsc::Sender<TuiEvent>,
) -> io::Result<TuiHostedOperationOutcome> {
    control_recovered_operation(
        thread,
        operation_id,
        controller,
        event_tx,
        RecoveryControl::Resume,
    )
}

pub(crate) fn cancel_recovered_operation(
    thread: &RuntimeSurfaceThreadHandle,
    operation_id: &SurfaceOperationId,
    controller: &TuiSurfaceTaskControl,
    event_tx: &mpsc::Sender<TuiEvent>,
) -> io::Result<TuiHostedOperationOutcome> {
    control_recovered_operation(
        thread,
        operation_id,
        controller,
        event_tx,
        RecoveryControl::Cancel,
    )
}

pub(crate) fn manual_compact(
    thread: &RuntimeSurfaceThreadHandle,
    controller: &TuiSurfaceTaskControl,
    event_tx: &mpsc::Sender<TuiEvent>,
) -> io::Result<TuiHostedOperationOutcome> {
    let mut activation = SurfaceActivationGuard::begin(controller)?;
    let surface = thread.surface();
    let attachment = match surface.attach_fresh(FreshAttachRequest {
        request_id: SurfaceRequestId::new(),
        role: SurfaceAttachmentRole::Tui,
        requested_capabilities: BTreeSet::from([
            SurfaceCapability::ReadSnapshot,
            SurfaceCapability::SubmitOperation,
            SurfaceCapability::ControlBoundOperation,
        ]),
        interaction_capabilities: BTreeSet::new(),
    }) {
        AttachResult::FreshAttached { attachment } => attachment,
        AttachResult::Denied { .. } => {
            return Err(io::Error::other(
                "typed TUI manual compaction attachment denied",
            ));
        }
        AttachResult::CursorAttached { .. }
        | AttachResult::SnapshotRequired { .. }
        | AttachResult::InvalidCursor { .. }
        | AttachResult::ThreadClosed { .. }
        | AttachResult::Unavailable { .. } => {
            return Err(io::Error::other(
                "typed TUI manual compaction surface unavailable",
            ));
        }
    };
    let mut guard = SurfaceRunGuard::new(&surface, attachment.client.clone(), controller);
    let mut subscription = surface
        .claim_subscription(&attachment.subscription)
        .ok_or_else(|| io::Error::other("typed TUI surface subscription unavailable"))?;
    let mut projection = TuiSurfaceProjection::from_surface_snapshot(&attachment.baseline.snapshot);
    for event in projection.hydrate_open_streams() {
        let _ = event_tx
            .send(event.at_surface_cursor(controller.view().is_some(), projection.cursor()));
    }
    let output = match attachment
        .client
        .manual_compact(
            SurfaceRequestId::new(),
            attachment.baseline.snapshot.context.revision,
        )
        .map_err(|error| {
            io::Error::other(format!("typed TUI manual compaction failed: {error:?}"))
        })? {
        MutationReply::Committed { value, .. } => value,
        MutationReply::Deferred { mutation, .. } => {
            return Err(io::Error::other(format!(
                "typed TUI manual compaction deferred: request={:?} commit={:?}",
                mutation.request_id, mutation.commit_id
            )));
        }
        MutationReply::Uncommitted { mutation } => {
            return Err(io::Error::other(format!(
                "typed TUI manual compaction did not commit: {mutation:?}"
            )));
        }
    };
    let operation_id = output.operation_id;
    guard.bind_operation(operation_id.clone());
    projection.focus_operation(operation_id.clone());
    controller.install_surface(attachment.client.clone(), operation_id.clone())?;
    activation.disarm();
    guard.controller_installed();
    let result = drain_operation_with_boundary(
        &surface,
        &attachment.client,
        &operation_id,
        &mut subscription,
        &mut projection,
        controller,
        event_tx,
        true,
    );
    if result.is_ok() {
        guard.terminal_observed();
    }
    manual_compaction_terminal_outcome(result?)
}

fn manual_compaction_terminal_outcome(
    outcome: TuiHostedOperationOutcome,
) -> io::Result<TuiHostedOperationOutcome> {
    match outcome {
        TuiHostedOperationOutcome::Turn { status }
            if status == "success" || status == "cancelled" =>
        {
            Ok(TuiHostedOperationOutcome::ManualCompaction)
        }
        TuiHostedOperationOutcome::Turn { status } => Err(io::Error::other(format!(
            "typed TUI manual compaction terminated with status {status}"
        ))),
        TuiHostedOperationOutcome::ManualCompaction => {
            Ok(TuiHostedOperationOutcome::ManualCompaction)
        }
    }
}

pub(crate) fn update_settings(
    thread: &RuntimeSurfaceThreadHandle,
    patches: NonEmptyVec<RuntimeSettingsPatch>,
) -> io::Result<SurfaceSettingsSnapshot> {
    let surface = thread.surface();
    let attachment = match surface.attach_fresh(FreshAttachRequest {
        request_id: SurfaceRequestId::new(),
        role: SurfaceAttachmentRole::Tui,
        requested_capabilities: BTreeSet::from([
            SurfaceCapability::ReadSnapshot,
            SurfaceCapability::ManageThreadSettings,
        ]),
        interaction_capabilities: BTreeSet::new(),
    }) {
        AttachResult::FreshAttached { attachment } => attachment,
        _ => {
            return Err(io::Error::other(
                "typed TUI settings attachment unavailable",
            ));
        }
    };
    let expected_revision = attachment.baseline.snapshot.settings.thread_revision;
    let result =
        attachment
            .client
            .update_settings(SurfaceRequestId::new(), expected_revision, patches);
    detach(&surface, &attachment.client);
    let result = result.map_err(|error| {
        io::Error::other(format!("typed TUI settings update failed: {error:?}"))
    })?;
    match result {
        MutationReply::Committed { value, .. } => Ok(value.settings),
        MutationReply::Uncommitted { mutation } => Err(io::Error::other(format!(
            "typed TUI settings update did not commit: {mutation:?}"
        ))),
        MutationReply::Deferred { .. } => {
            Err(io::Error::other("typed TUI settings update deferred"))
        }
    }
}

pub(crate) fn changed_projection(
    thread: &RuntimeSurfaceThreadHandle,
    last: Option<&orca_runtime::surface::SurfaceCursor>,
) -> io::Result<Option<SurfaceProjectionState>> {
    with_snapshot_attachment(thread, |attachment| {
        Ok((last != Some(&attachment.baseline.cursor))
            .then(|| SurfaceProjectionState::from_surface_snapshot(&attachment.baseline.snapshot)))
    })
}

pub(crate) fn read_snapshot(thread: &RuntimeSurfaceThreadHandle) -> io::Result<SurfaceSnapshot> {
    with_snapshot_attachment(thread, |attachment| {
        #[cfg(test)]
        SNAPSHOT_READS.with_borrow_mut(|reads| {
            if let Some(reads) = reads {
                reads.push(attachment.clone());
            }
        });
        Ok((*attachment.baseline.snapshot).clone())
    })
}

#[cfg(test)]
thread_local! {
    static SNAPSHOT_READS: std::cell::RefCell<Option<Vec<orca_runtime::surface::FreshSurfaceAttachment>>> = const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
pub(crate) fn trace_snapshot_reads(
    read: impl FnOnce(),
) -> Vec<orca_runtime::surface::FreshSurfaceAttachment> {
    SNAPSHOT_READS.replace(Some(Vec::new()));
    read();
    SNAPSHOT_READS.take().unwrap()
}

fn with_snapshot_attachment<T>(
    thread: &RuntimeSurfaceThreadHandle,
    read: impl FnOnce(&orca_runtime::surface::FreshSurfaceAttachment) -> io::Result<T>,
) -> io::Result<T> {
    let surface = thread.surface();
    let attachment = match surface.attach_fresh(FreshAttachRequest {
        request_id: SurfaceRequestId::new(),
        role: SurfaceAttachmentRole::Tui,
        requested_capabilities: BTreeSet::from([SurfaceCapability::ReadSnapshot]),
        interaction_capabilities: BTreeSet::new(),
    }) {
        AttachResult::FreshAttached { attachment } => attachment,
        AttachResult::Denied { reason } => {
            return Err(io::Error::other(format!(
                "typed TUI snapshot attachment denied: {reason:?}"
            )));
        }
        AttachResult::Unavailable { reason } => {
            return Err(io::Error::other(format!(
                "typed TUI snapshot attachment unavailable: {reason:?}"
            )));
        }
        AttachResult::ThreadClosed { .. } => {
            return Err(io::Error::other("typed TUI snapshot thread is closed"));
        }
        AttachResult::CursorAttached { .. }
        | AttachResult::SnapshotRequired { .. }
        | AttachResult::InvalidCursor { .. } => {
            return Err(io::Error::other(
                "typed TUI snapshot attachment returned an invalid fresh-attach result",
            ));
        }
    };
    let result = read(&attachment);
    detach(&surface, &attachment.client);
    result
}

/// Read a child transcript through the runtime-owned typed surface.
///
/// This helper intentionally returns a protocol result instead of an
/// `io::Result`: stale task fences and unavailable checkpoints are expected
/// query outcomes, not adapter failures. The only data crossing the helper is
/// the bounded [`TaskTranscriptSnapshot`] projection.
pub(crate) fn read_task_transcript(
    thread: &RuntimeSurfaceThreadHandle,
    request: &TaskTranscriptRequest,
) -> TaskTranscriptResult {
    let task_id = match SurfaceTaskId::try_new(request.task_id.clone()) {
        Ok(task_id) => task_id,
        Err(_) => return TaskTranscriptResult::invalid("invalid task transcript task id"),
    };
    let expected_revision = match TaskRevision::try_new(request.expected_revision) {
        Ok(revision) => revision,
        Err(_) => {
            return TaskTranscriptResult::invalid("invalid task transcript publication revision");
        }
    };

    let surface = thread.surface();
    let attachment = match surface.attach_fresh(FreshAttachRequest {
        request_id: SurfaceRequestId::new(),
        role: SurfaceAttachmentRole::Tui,
        requested_capabilities: BTreeSet::from([SurfaceCapability::ReadSnapshot]),
        interaction_capabilities: BTreeSet::new(),
    }) {
        AttachResult::FreshAttached { attachment } => attachment,
        AttachResult::Denied { .. }
        | AttachResult::Unavailable { .. }
        | AttachResult::ThreadClosed { .. }
        | AttachResult::CursorAttached { .. }
        | AttachResult::SnapshotRequired { .. }
        | AttachResult::InvalidCursor { .. } => {
            return TaskTranscriptResult::unavailable(
                "typed task transcript surface is unavailable",
            );
        }
    };

    let result =
        attachment
            .client
            .read_task_transcript(SurfaceRequestId::new(), task_id, expected_revision);
    detach(&surface, &attachment.client);

    match result {
        Ok(result) => TaskTranscriptResult::from_surface(result),
        Err(_) => TaskTranscriptResult::unavailable("typed task transcript query failed"),
    }
}

/// Reconnects the thread's MCP server `server` (its config or catalog name)
/// through the typed surface, and answers with the status the server has
/// after that. It blocks for the whole reconnect, up to the server's
/// startup timeout. The new catalog reaches the TUI with the thread's next
/// projection, not through this answer.
pub(crate) fn reconnect_mcp_server(
    thread: &RuntimeSurfaceThreadHandle,
    server: &str,
) -> Result<SurfaceMcpServerStatus, String> {
    const UNAVAILABLE: &str = "the conversation is unavailable";
    let server = NonEmptyText::try_new(server.to_string())
        .map_err(|_| "the MCP server has no name".to_string())?;
    let surface = thread.surface();
    let AttachResult::FreshAttached { attachment } = surface.attach_fresh(FreshAttachRequest {
        request_id: SurfaceRequestId::new(),
        role: SurfaceAttachmentRole::Tui,
        requested_capabilities: BTreeSet::from([
            SurfaceCapability::ReadSnapshot,
            SurfaceCapability::ManageThreadSettings,
        ]),
        interaction_capabilities: BTreeSet::new(),
    }) else {
        return Err(UNAVAILABLE.to_string());
    };
    let result = attachment.client.mcp_server_control(
        SurfaceRequestId::new(),
        server,
        SurfaceMcpServerAction::Reconnect,
    );
    detach(&surface, &attachment.client);
    result.map_err(|error| match error {
        SurfaceClientCommandError::RuntimeUnavailable => UNAVAILABLE.to_string(),
        SurfaceClientCommandError::Unauthorized => {
            "the TUI may not manage this conversation's MCP servers".to_string()
        }
    })
}

/// Has the thread's MCP server `server` (its catalog name) expand its
/// prompt `prompt` with `arguments` (name, value), through the typed
/// surface, and answers with the expansion, or with why there is none: the
/// server's own reason when it could not expand the prompt. It blocks until
/// the server answers, up to its tool timeout. Nothing is sent or recorded.
pub(crate) fn expand_mcp_prompt(
    thread: &RuntimeSurfaceThreadHandle,
    server: &str,
    prompt: &str,
    arguments: Vec<(String, String)>,
) -> Result<SurfaceMcpPromptExpansion, String> {
    const UNAVAILABLE: &str = "the conversation is unavailable";
    let server = NonEmptyText::try_new(server.to_string())
        .map_err(|_| "the MCP server has no name".to_string())?;
    let prompt = NonEmptyText::try_new(prompt.to_string())
        .map_err(|_| "the MCP prompt has no name".to_string())?;
    let surface = thread.surface();
    let AttachResult::FreshAttached { attachment } = surface.attach_fresh(FreshAttachRequest {
        request_id: SurfaceRequestId::new(),
        role: SurfaceAttachmentRole::Tui,
        requested_capabilities: BTreeSet::from([SurfaceCapability::ReadSnapshot]),
        interaction_capabilities: BTreeSet::new(),
    }) else {
        return Err(UNAVAILABLE.to_string());
    };
    let result =
        attachment
            .client
            .expand_mcp_prompt(SurfaceRequestId::new(), server, prompt, arguments);
    detach(&surface, &attachment.client);
    match result {
        Ok(Ok(expansion)) => Ok(expansion),
        Ok(Err(reason)) => Err(reason.as_str().to_string()),
        Err(SurfaceClientCommandError::RuntimeUnavailable) => Err(UNAVAILABLE.to_string()),
        Err(SurfaceClientCommandError::Unauthorized) => {
            Err("the TUI may not use this conversation's MCP prompts".to_string())
        }
    }
}

pub(crate) fn rebind_background_presentations(
    thread: &RuntimeSurfaceThreadHandle,
    controller: &TuiSurfaceTaskControl,
    event_tx: mpsc::Sender<TuiEvent>,
) -> io::Result<()> {
    let snapshot = read_snapshot(thread)?;
    let surface = thread.surface();
    for background in snapshot.background_operations {
        spawn_background_presentation(
            &surface,
            background.operation_id,
            controller,
            event_tx.clone(),
        )?;
    }
    Ok(())
}

pub(crate) fn update_session_metadata(
    thread: &RuntimeSurfaceThreadHandle,
    expected_revision: SessionMetadataRevision,
    patch: SessionMetadataPatch,
) -> Result<TuiSessionMetadataCommit, SessionMetadataUpdateError> {
    let committed_revision = SessionMetadataRevision::try_new(
        expected_revision
            .get()
            .checked_add(1)
            .ok_or_else(|| io::Error::other("session metadata revision overflow"))?,
    )
    .map_err(|error| io::Error::other(format!("invalid session metadata revision: {error}")))?;
    let surface = thread.surface();
    let attachment = match surface.attach_fresh(FreshAttachRequest {
        request_id: SurfaceRequestId::new(),
        role: SurfaceAttachmentRole::Tui,
        requested_capabilities: BTreeSet::from([
            SurfaceCapability::ReadSnapshot,
            SurfaceCapability::ManageThreadSettings,
        ]),
        interaction_capabilities: BTreeSet::new(),
    }) {
        AttachResult::FreshAttached { attachment } => attachment,
        AttachResult::Denied { reason } => {
            return Err(io::Error::other(format!(
                "typed TUI metadata attachment denied: {reason:?}"
            ))
            .into());
        }
        AttachResult::Unavailable { reason } => {
            return Err(io::Error::other(format!(
                "typed TUI metadata attachment unavailable: {reason:?}"
            ))
            .into());
        }
        AttachResult::ThreadClosed { .. } => {
            return Err(io::Error::other("typed TUI metadata thread is closed").into());
        }
        AttachResult::CursorAttached { .. }
        | AttachResult::SnapshotRequired { .. }
        | AttachResult::InvalidCursor { .. } => {
            return Err(io::Error::other(
                "typed TUI metadata attachment returned an invalid fresh-attach result",
            )
            .into());
        }
    };
    let result = attachment.client.update_session_metadata(
        SurfaceRequestId::new(),
        SessionMetadataPrecondition::Exact {
            revision: expected_revision,
        },
        patch,
    );
    detach(&surface, &attachment.client);
    let result = result.map_err(|error| {
        io::Error::other(format!("typed TUI metadata update failed: {error:?}"))
    })?;
    match result {
        MutationReply::Committed { mutation, .. } => {
            let thread_cursor = mutation
                .acknowledgements
                .as_slice()
                .iter()
                .find_map(|acknowledgement| match acknowledgement {
                    MutationCommitAck::ThreadLocalCursor { cursor, family, .. }
                        if *family == SurfaceFactFamily::Session =>
                    {
                        Some(cursor.clone())
                    }
                    _ => None,
                })
                .ok_or_else(|| {
                    io::Error::other(
                        "typed TUI metadata commit returned no session cursor acknowledgement",
                    )
                })?;
            Ok(TuiSessionMetadataCommit {
                metadata_revision: committed_revision,
                thread_cursor,
            })
        }
        MutationReply::Uncommitted {
            mutation: UncommittedMutation::Stale { error, .. },
        } => Err(SessionMetadataUpdateError::Stale { error }),
        MutationReply::Uncommitted { mutation } => Err(io::Error::other(format!(
            "typed TUI metadata update did not commit: {mutation:?}"
        ))
        .into()),
        MutationReply::Deferred { .. } => {
            Err(io::Error::other("typed TUI metadata update deferred").into())
        }
    }
}

/// Why a stop the TUI sent was not taken.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum TaskStopError {
    /// Every try was refused because the agent's row had moved on since it
    /// was read. Holds the line a person is shown instead of an error.
    RowKeptChanging(String),
    ConversationRefused(String),
    /// Any other refusal or failure, worded as the runtime or the attach
    /// gave it.
    Failed(String),
}

impl From<String> for TaskStopError {
    fn from(error: String) -> Self {
        Self::Failed(error)
    }
}

impl TaskStopError {
    /// What the TUI shows for it: a plain notice for a row that kept
    /// changing, the error as it is otherwise.
    pub(crate) fn into_event(self) -> TuiEvent {
        match self {
            Self::RowKeptChanging(line) => TuiEvent::Notice(line),
            Self::ConversationRefused(text) => TuiEvent::CommandRefused { text, action: None },
            Self::Failed(error) => TuiEvent::Error(error),
        }
    }
}

/// How many stops one press of `s` on an agent's row sends at most. The
/// row moves on with every step the agent takes, and a stop sent with the
/// row as it was read a moment before is refused as stale.
const SUBAGENT_STOP_TRIES: usize = 4;

/// What one try at stopping a subagent came to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SubagentStopTry {
    /// The runtime took the stop.
    Taken,
    /// Refused: the task had changed since it was read.
    Stale,
    /// Read again, the task has already ended: there is nothing to stop.
    AlreadyEnded,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum TaskStopDisposition {
    Stopping,
    AlreadyEnded,
}

impl TaskStopDisposition {
    pub(crate) fn notice(&self, label: &str) -> String {
        match self {
            Self::Stopping => format!("Stopping {label}."),
            Self::AlreadyEnded => format!("{label} had already finished."),
        }
    }
}

pub(crate) type TaskStopResult = (SurfaceProjectionState, TaskStopDisposition);

/// Makes tries at stopping a subagent, each by `try_stop`, until one is
/// not refused as stale, at most `SUBAGENT_STOP_TRIES`. Any other refusal
/// is `try_stop`'s `Err` and ends the tries as it is. `label` names the
/// agent in the line shown when every try was refused as stale.
fn stop_subagent_until_not_stale(
    origin: orca_runtime::surface::StopOrigin,
    label: impl FnOnce() -> String,
    mut try_stop: impl FnMut() -> Result<SubagentStopTry, String>,
) -> Result<TaskStopDisposition, TaskStopError> {
    for _ in 0..SUBAGENT_STOP_TRIES {
        match try_stop()? {
            SubagentStopTry::Taken => return Ok(TaskStopDisposition::Stopping),
            SubagentStopTry::AlreadyEnded => return Ok(TaskStopDisposition::AlreadyEnded),
            SubagentStopTry::Stale => {}
        }
    }
    let retry = match origin {
        orca_runtime::surface::StopOrigin::AgentsPanel => "Press s again.",
        orca_runtime::surface::StopOrigin::AgentConversation => "Run /stop again.",
    };
    Err(TaskStopError::RowKeptChanging(format!(
        "Could not stop {}. {retry}",
        label()
    )))
}

/// The fence a stop of `task` is sent with: the task as it was read.
fn task_stop_fence(task: &orca_runtime::surface::SurfaceTask) -> SurfaceTaskFence {
    SurfaceTaskFence {
        task_id: task.task_id.clone(),
        task_revision: task.revision,
        background_owner: task.background_fence.clone(),
    }
}

fn attach_for_task_stop(
    surface: &RuntimeSurfaceHandle,
) -> Result<orca_runtime::surface::FreshSurfaceAttachment, String> {
    match surface.attach_fresh(FreshAttachRequest {
        request_id: SurfaceRequestId::new(),
        role: SurfaceAttachmentRole::Tui,
        requested_capabilities: BTreeSet::from([
            SurfaceCapability::ReadSnapshot,
            SurfaceCapability::ManageTask,
            SurfaceCapability::ManageWorkflow,
        ]),
        interaction_capabilities: BTreeSet::new(),
    }) {
        AttachResult::FreshAttached { attachment } => Ok(attachment),
        AttachResult::Denied { reason } => {
            Err(format!("typed TUI task-stop attachment denied: {reason:?}"))
        }
        AttachResult::Unavailable { reason } => Err(format!(
            "typed TUI task-stop attachment unavailable: {reason:?}"
        )),
        AttachResult::ThreadClosed { .. } => {
            Err("typed TUI task-stop thread is closed".to_string())
        }
        AttachResult::CursorAttached { .. }
        | AttachResult::SnapshotRequired { .. }
        | AttachResult::InvalidCursor { .. } => Err(
            "typed TUI task-stop attachment returned an invalid fresh-attach result".to_string(),
        ),
    }
}

pub(crate) fn stop_task(
    thread: &RuntimeSurfaceThreadHandle,
    task_id: &str,
    origin: orca_runtime::surface::StopOrigin,
    controller: &TuiSurfaceTaskControl,
    event_tx: &mpsc::Sender<TuiEvent>,
) -> Result<TaskStopResult, TaskStopError> {
    let surface = thread.surface();
    let attachment = attach_for_task_stop(&surface)?;
    let Some(task) = attachment
        .baseline
        .snapshot
        .tasks
        .iter()
        .find(|task| task.task_id.as_str() == task_id)
    else {
        detach(&surface, &attachment.client);
        return Err(format!("surface task '{task_id}' not found").into());
    };
    if origin == orca_runtime::surface::StopOrigin::AgentConversation
        && task.task_type != orca_runtime::surface::SurfaceTaskType::Subagent
    {
        detach(&surface, &attachment.client);
        return Err(TaskStopError::ConversationRefused(
            "the conversation is unavailable".to_owned(),
        ));
    }
    if task.task_type == orca_runtime::surface::SurfaceTaskType::MainSession {
        let mut activation =
            SurfaceActivationGuard::begin(controller).map_err(|error| error.to_string())?;
        let operation_id = task
            .parent_operation
            .clone()
            .ok_or_else(|| format!("surface task '{task_id}' has no owning operation"))?;
        let mut guard = SurfaceRunGuard::new(&surface, attachment.client.clone(), controller);
        guard.bind_operation(operation_id.clone());
        guard.preserve_operation();
        let mut subscription = surface
            .claim_subscription(&attachment.subscription)
            .ok_or_else(|| "typed TUI task-stop subscription unavailable".to_string())?;
        let mut projection =
            TuiSurfaceProjection::from_surface_snapshot(&attachment.baseline.snapshot);
        projection.focus_operation(operation_id.clone());
        let result = attachment.client.task_control(
            SurfaceRequestId::new(),
            TaskControlAction::Stop {
                fence: SurfaceTaskFence {
                    task_id: task.task_id.clone(),
                    task_revision: task.revision,
                    background_owner: task.background_fence.clone(),
                },
            },
        );
        match result.map_err(|error| format!("typed TUI task stop failed: {error:?}"))? {
            MutationReply::Committed { .. } => {}
            MutationReply::Deferred { mutation, .. } => {
                return Err(format!(
                    "typed TUI task stop deferred: request={:?} commit={:?}",
                    mutation.request_id, mutation.commit_id
                )
                .into());
            }
            MutationReply::Uncommitted { mutation } => {
                return Err(format!("typed TUI task stop did not commit: {mutation:?}").into());
            }
        }
        controller
            .install_surface(attachment.client.clone(), operation_id.clone())
            .map_err(|error| error.to_string())?;
        activation.disarm();
        guard.controller_installed();
        let outcome = drain_operation(
            &surface,
            &attachment.client,
            &operation_id,
            &mut subscription,
            &mut projection,
            controller,
            event_tx,
        )
        .map_err(|error| error.to_string())?;
        if !matches!(
            outcome,
            TuiHostedOperationOutcome::Turn { ref status } if status == "backgrounded"
        ) {
            guard.terminal_observed();
        }
        let snapshot = read_snapshot(thread).map_err(|error| error.to_string())?;
        return Ok((
            SurfaceProjectionState::from_surface_snapshot(&snapshot),
            TaskStopDisposition::Stopping,
        ));
    }
    if task.task_type == orca_runtime::surface::SurfaceTaskType::Subagent {
        if task_has_ended(task.status) {
            detach(&surface, &attachment.client);
            return Ok((
                SurfaceProjectionState::from_surface_snapshot(&attachment.baseline.snapshot),
                TaskStopDisposition::AlreadyEnded,
            ));
        }
        // An agent's row moves on with every step the agent takes, so a stop
        // sent with the row as it was read can be refused as stale: each try
        // after the first reads the task again, from a fresh attachment.
        let mut first = Some((attachment.client.clone(), task_stop_fence(task)));
        let label = || {
            let projection =
                SurfaceProjectionState::from_surface_snapshot(&attachment.baseline.snapshot);
            crate::background_tasks::task_notice_label(&projection.workflow_tasks, task_id)
        };
        let disposition = stop_subagent_until_not_stale(origin, label, || {
            let again;
            let (client, fence) = match first.take() {
                Some(first) => first,
                None => {
                    again = attach_for_task_stop(&surface)?;
                    let Some(task) = again
                        .baseline
                        .snapshot
                        .tasks
                        .iter()
                        .find(|task| task.task_id.as_str() == task_id)
                    else {
                        detach(&surface, &again.client);
                        return Err(format!("surface task '{task_id}' not found"));
                    };
                    if task_has_ended(task.status) {
                        detach(&surface, &again.client);
                        return Ok(SubagentStopTry::AlreadyEnded);
                    }
                    (again.client.clone(), task_stop_fence(task))
                }
            };
            let result = client.task_control(
                SurfaceRequestId::new(),
                TaskControlAction::StopWithOrigin { fence, origin },
            );
            detach(&surface, &client);
            match result.map_err(|error| format!("typed TUI subagent stop failed: {error:?}"))? {
                MutationReply::Committed { .. } => Ok(SubagentStopTry::Taken),
                MutationReply::Deferred { mutation, .. } => Err(format!(
                    "typed TUI subagent stop deferred: request={:?} commit={:?}",
                    mutation.request_id, mutation.commit_id
                )),
                MutationReply::Uncommitted {
                    mutation: UncommittedMutation::Stale { .. },
                } => Ok(SubagentStopTry::Stale),
                MutationReply::Uncommitted {
                    mutation: UncommittedMutation::Invalid { error, .. },
                } if origin == orca_runtime::surface::StopOrigin::AgentConversation
                    && error.error().code
                        == orca_runtime::surface::SurfaceMutationErrorCode::IllegalState =>
                {
                    Ok(SubagentStopTry::Stale)
                }
                MutationReply::Uncommitted { mutation } => Err(format!(
                    "typed TUI subagent stop did not commit: {mutation:?}"
                )),
            }
        })?;
        let snapshot = read_snapshot(thread).map_err(|error| error.to_string())?;
        return Ok((
            SurfaceProjectionState::from_surface_snapshot(&snapshot),
            disposition,
        ));
    }
    if task.task_type != orca_runtime::surface::SurfaceTaskType::Workflow
        && task.workflow_run_id.is_none()
    {
        detach(&surface, &attachment.client);
        return Err(format!("surface task '{task_id}' has no runtime-owned control").into());
    }
    let workflow = task
        .workflow_run_id
        .as_ref()
        .and_then(|run_id| {
            attachment
                .baseline
                .snapshot
                .workflows
                .iter()
                .find(|workflow| &workflow.workflow_run_id == run_id)
        })
        .cloned();
    let result = match workflow {
        Some(workflow) => attachment.client.workflow_control(
            SurfaceRequestId::new(),
            WorkflowControlAction::stop(&workflow),
        ),
        None => {
            detach(&surface, &attachment.client);
            return Err(format!("surface task '{task_id}' has no runtime-owned workflow").into());
        }
    };
    detach(&surface, &attachment.client);
    let result = result.map_err(|error| format!("typed TUI task stop failed: {error:?}"))?;
    match result {
        MutationReply::Committed { .. } => {}
        MutationReply::Deferred { mutation, .. } => {
            return Err(format!(
                "typed TUI task stop deferred: request={:?} commit={:?}",
                mutation.request_id, mutation.commit_id
            )
            .into());
        }
        MutationReply::Uncommitted { mutation } => {
            return Err(format!("typed TUI task stop did not commit: {mutation:?}").into());
        }
    }

    let snapshot = read_snapshot(thread).map_err(|error| error.to_string())?;
    Ok((
        SurfaceProjectionState::from_surface_snapshot(&snapshot),
        TaskStopDisposition::Stopping,
    ))
}

/// Whether a task in this status is over: a stop of it has nothing left to
/// stop. The statuses the runtime answers "already terminal" for.
fn task_has_ended(status: orca_runtime::surface::SurfaceTaskStatus) -> bool {
    use orca_runtime::surface::SurfaceTaskStatus;
    matches!(
        status,
        SurfaceTaskStatus::Stopped
            | SurfaceTaskStatus::Completed
            | SurfaceTaskStatus::Failed
            | SurfaceTaskStatus::Blocked
            | SurfaceTaskStatus::Cancelled
    )
}

pub(crate) fn continue_subagent(
    thread: &RuntimeSurfaceThreadHandle,
    task_id: &str,
    mode: &str,
    prompt: Option<&str>,
) -> Result<SurfaceProjectionState, String> {
    let surface = thread.surface();
    let attachment = match surface.attach_fresh(FreshAttachRequest {
        request_id: SurfaceRequestId::new(),
        role: SurfaceAttachmentRole::Tui,
        requested_capabilities: BTreeSet::from([
            SurfaceCapability::ReadSnapshot,
            SurfaceCapability::ManageTask,
        ]),
        interaction_capabilities: BTreeSet::new(),
    }) {
        AttachResult::FreshAttached { attachment } => attachment,
        AttachResult::Denied { .. } => {
            return Err("typed child continuation attachment denied".to_string());
        }
        AttachResult::Unavailable { .. } => {
            return Err("typed child continuation runtime unavailable".to_string());
        }
        AttachResult::ThreadClosed { .. } => {
            return Err("typed child continuation thread is closed".to_string());
        }
        AttachResult::CursorAttached { .. }
        | AttachResult::SnapshotRequired { .. }
        | AttachResult::InvalidCursor { .. } => {
            return Err("typed child continuation attachment was not fresh".to_string());
        }
    };
    let task = match attachment
        .baseline
        .snapshot
        .tasks
        .iter()
        .find(|task| task.task_id.as_str() == task_id)
    {
        Some(task) => task,
        None => {
            detach(&surface, &attachment.client);
            return Err(format!("surface task '{task_id}' not found"));
        }
    };
    let fence = SurfaceTaskFence {
        task_id: task.task_id.clone(),
        task_revision: task.revision,
        background_owner: task.background_fence.clone(),
    };
    let action = match (mode, prompt) {
        ("resume", _) => TaskControlAction::Resume { fence },
        ("retry", _) => TaskControlAction::Retry { fence },
        ("follow-up", Some(prompt)) => TaskControlAction::FollowUp {
            fence,
            prompt: NonEmptyText::try_new(prompt.trim().to_string())
                .map_err(|_| "child follow-up cannot be empty".to_string())?,
        },
        _ => {
            detach(&surface, &attachment.client);
            return Err("invalid child continuation control".to_string());
        }
    };
    let result = attachment
        .client
        .task_control(SurfaceRequestId::new(), action);
    detach(&surface, &attachment.client);
    match result.map_err(|error| format!("typed child continuation failed: {error:?}"))? {
        MutationReply::Committed { .. } => {}
        MutationReply::Deferred { mutation, .. } => {
            return Err(format!(
                "typed child continuation deferred: {:?}",
                mutation.request_id
            ));
        }
        MutationReply::Uncommitted { mutation } => {
            return Err(format!(
                "typed child continuation did not commit: {mutation:?}"
            ));
        }
    }
    let snapshot = read_snapshot(thread).map_err(|error| error.to_string())?;
    Ok(SurfaceProjectionState::from_surface_snapshot(&snapshot))
}

pub(crate) fn foreground_task(
    thread: &RuntimeSurfaceThreadHandle,
    task_id: &str,
    controller: &TuiSurfaceTaskControl,
    event_tx: &mpsc::Sender<TuiEvent>,
) -> Result<SurfaceProjectionState, String> {
    let mut activation =
        SurfaceActivationGuard::begin(controller).map_err(|error| error.to_string())?;
    let surface = thread.surface();
    let deadline = Instant::now() + Duration::from_millis(500);
    let (attachment, task) = loop {
        let attachment = match surface.attach_fresh(FreshAttachRequest {
            request_id: SurfaceRequestId::new(),
            role: SurfaceAttachmentRole::Tui,
            requested_capabilities: BTreeSet::from([
                SurfaceCapability::ReadSnapshot,
                SurfaceCapability::ManageTask,
                SurfaceCapability::ControlBoundOperation,
                SurfaceCapability::RespondGrantedInteraction,
            ]),
            interaction_capabilities: BTreeSet::from([
                SurfaceInteractionKind::ToolApproval,
                SurfaceInteractionKind::PermissionRequest,
                SurfaceInteractionKind::UserInput,
                SurfaceInteractionKind::McpElicitation,
            ]),
        }) {
            AttachResult::FreshAttached { attachment } => attachment,
            AttachResult::Denied { reason } => {
                return Err(format!(
                    "typed TUI task-foreground attachment denied: {reason:?}"
                ));
            }
            AttachResult::Unavailable { reason } => {
                return Err(format!(
                    "typed TUI task-foreground attachment unavailable: {reason:?}"
                ));
            }
            AttachResult::ThreadClosed { .. } => {
                return Err("typed TUI task-foreground thread is closed".to_string());
            }
            AttachResult::CursorAttached { .. }
            | AttachResult::SnapshotRequired { .. }
            | AttachResult::InvalidCursor { .. } => {
                return Err(
                    "typed TUI task-foreground attachment returned an invalid fresh-attach result"
                        .to_string(),
                );
            }
        };
        if let Some(task) = attachment
            .baseline
            .snapshot
            .tasks
            .iter()
            .find(|task| task.task_id.as_str() == task_id)
            .cloned()
        {
            break (attachment, task);
        }
        detach(&surface, &attachment.client);
        if Instant::now() >= deadline {
            return Err(format!("surface task '{task_id}' not found"));
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    let operation_id = task
        .parent_operation
        .clone()
        .ok_or_else(|| format!("surface task '{task_id}' has no owning operation"))?;
    controller.retire_surface_presentation(&operation_id);
    let mut guard = SurfaceRunGuard::new(&surface, attachment.client.clone(), controller);
    guard.bind_operation(operation_id.clone());
    guard.preserve_operation();
    let mut subscription = surface
        .claim_subscription(&attachment.subscription)
        .ok_or_else(|| "typed TUI task-foreground subscription unavailable".to_string())?;
    let mut projection = TuiSurfaceProjection::from_surface_snapshot(&attachment.baseline.snapshot);
    projection.focus_operation(operation_id.clone());
    let delivery_watermark = controller.surface_delivery_watermark(&operation_id);
    let terminal_status = projection.terminal_status_for_operation(&operation_id);
    let terminal_diagnostic = projection.terminal_diagnostic_for_operation(&operation_id);
    if terminal_status.is_some() && controller.surface_terminal_was_delivered(&operation_id) {
        return Err(format!(
            "surface task '{task_id}' terminal output was already delivered"
        ));
    }
    if terminal_status.is_none() && task.backgrounded {
        let result = attachment.client.task_control(
            SurfaceRequestId::new(),
            TaskControlAction::Foreground {
                fence: SurfaceTaskFence {
                    task_id: task.task_id,
                    task_revision: task.revision,
                    background_owner: task.background_fence,
                },
            },
        );
        let result =
            result.map_err(|error| format!("typed TUI task foreground failed: {error:?}"))?;
        match result {
            MutationReply::Committed { .. } => {}
            MutationReply::Deferred { mutation, .. } => {
                return Err(format!(
                    "typed TUI task foreground deferred: request={:?} commit={:?}",
                    mutation.request_id, mutation.commit_id
                ));
            }
            MutationReply::Uncommitted { mutation } => {
                return Err(format!(
                    "typed TUI task foreground did not commit: {mutation:?}"
                ));
            }
        }
    } else if terminal_status.is_none()
        && !task.backgrounded
        && !projection.operation_is_runtime_backgrounded(&operation_id)
        && attachment
            .baseline
            .snapshot
            .foreground_operation
            .as_ref()
            .is_none_or(|operation| operation.operation_id != operation_id)
    {
        return Err(format!(
            "surface task '{task_id}' is neither backgrounded nor attached to a runtime background owner"
        ));
    }
    let _ = event_tx.send(TuiEvent::BackgroundTaskOutputAttached {
        task_id: task_id.to_string(),
    });
    for event in projection
        .hydrate_after_delivery_watermark(&operation_id, &delivery_watermark)
        .map_err(|error| format!("typed TUI foreground hydration failed: {error:?}"))?
    {
        let _ = event_tx.send(event);
    }
    if let Some(status) = terminal_status {
        controller.remember_surface_delivery_watermark(
            operation_id.clone(),
            projection.delivery_watermark(&operation_id),
        );
        controller.remember_surface_terminal_delivery(operation_id);
        if let Some(diagnostic) = terminal_diagnostic {
            let _ = event_tx.send(TuiEvent::Diagnostic(diagnostic));
        }
        let _ = event_tx.send(TuiEvent::SessionCompleted {
            status: status.to_string(),
        });
        return Ok(SurfaceProjectionState::from_surface_snapshot(
            &attachment.baseline.snapshot,
        ));
    }
    controller
        .install_surface(attachment.client.clone(), operation_id.clone())
        .map_err(|error| error.to_string())?;
    activation.disarm();
    guard.controller_installed();
    let outcome = drain_operation(
        &surface,
        &attachment.client,
        &operation_id,
        &mut subscription,
        &mut projection,
        controller,
        event_tx,
    )
    .map_err(|error| error.to_string())?;
    if !matches!(
        outcome,
        TuiHostedOperationOutcome::Turn { ref status } if status == "backgrounded"
    ) {
        guard.terminal_observed();
    }
    let snapshot = read_snapshot(thread).map_err(|error| error.to_string())?;
    Ok(SurfaceProjectionState::from_surface_snapshot(&snapshot))
}

pub(crate) fn resolve_background_approval(
    thread: &RuntimeSurfaceThreadHandle,
    approval_id: &str,
    approved: bool,
    controller: &TuiSurfaceTaskControl,
    event_tx: &mpsc::Sender<TuiEvent>,
) -> Result<(String, SurfaceProjectionState), String> {
    let surface = thread.surface();
    let deadline = Instant::now() + Duration::from_secs(5);
    let (attachment, interaction) = loop {
        let attachment = match surface.attach_fresh(FreshAttachRequest {
            request_id: SurfaceRequestId::new(),
            role: SurfaceAttachmentRole::Tui,
            requested_capabilities: BTreeSet::from([
                SurfaceCapability::ReadSnapshot,
                SurfaceCapability::ManageTask,
                SurfaceCapability::ControlBoundOperation,
                SurfaceCapability::RespondGrantedInteraction,
            ]),
            interaction_capabilities: BTreeSet::from([
                SurfaceInteractionKind::ToolApproval,
                SurfaceInteractionKind::PermissionRequest,
                SurfaceInteractionKind::UserInput,
                SurfaceInteractionKind::McpElicitation,
                SurfaceInteractionKind::BackgroundApproval,
            ]),
        }) {
            AttachResult::FreshAttached { attachment } => attachment,
            _ if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(10));
                continue;
            }
            _ => return Err("background approval responder attachment unavailable".to_string()),
        };
        let interaction = attachment
            .baseline
            .snapshot
            .interactions
            .iter()
            .find(|interaction| {
                matches!(
                    &interaction.request,
                    orca_runtime::surface::SurfaceInteractionRequest::BackgroundApproval {
                        tool,
                        ..
                    } if tool.tool_call_id.as_str() == approval_id
                )
            })
            .cloned();
        if let Some(interaction) = interaction {
            break (attachment, interaction);
        }
        let last_observed = format!(
            "tasks={} interactions={} background={} history={}",
            attachment.baseline.snapshot.tasks.len(),
            attachment.baseline.snapshot.interactions.len(),
            attachment.baseline.snapshot.background_operations.len(),
            attachment.baseline.snapshot.operation_history.len(),
        );
        detach(&surface, &attachment.client);
        if Instant::now() >= deadline {
            return Err(format!(
                "pending background approval '{approval_id}' did not become durable; {}",
                last_observed
            ));
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    let mut subscription = surface
        .claim_subscription(&attachment.subscription)
        .ok_or_else(|| "background approval subscription unavailable".to_string())?;
    let task_fence = match &interaction.request {
        orca_runtime::surface::SurfaceInteractionRequest::BackgroundApproval { task, .. } => {
            task.clone()
        }
        _ => return Err("background approval request kind is invalid".to_string()),
    };
    let task_id = task_fence.task_id.as_str().to_string();
    let task = attachment
        .baseline
        .snapshot
        .tasks
        .iter()
        .find(|task| task.task_id == task_fence.task_id)
        .cloned()
        .ok_or_else(|| "background approval task disappeared".to_string())?;
    let operation_id = task
        .parent_operation
        .clone()
        .ok_or_else(|| "background approval task has no owning operation".to_string())?;
    let mut foreground_run = if approved {
        let mut activation =
            SurfaceActivationGuard::begin(controller).map_err(|error| error.to_string())?;
        controller.retire_surface_presentation(&operation_id);
        let mut guard = SurfaceRunGuard::new(&surface, attachment.client.clone(), controller);
        guard.bind_operation(operation_id.clone());
        guard.preserve_operation();
        if task.backgrounded {
            match attachment.client.task_control(
                SurfaceRequestId::new(),
                TaskControlAction::Foreground {
                    fence: SurfaceTaskFence {
                        task_id: task.task_id.clone(),
                        task_revision: task.revision,
                        background_owner: task.background_fence.clone(),
                    },
                },
            ) {
                Ok(MutationReply::Committed { .. }) => {}
                Ok(MutationReply::Deferred { mutation, .. }) => {
                    return Err(format!(
                        "background approval task foreground deferred: request={:?} commit={:?}",
                        mutation.request_id, mutation.commit_id
                    ));
                }
                Ok(MutationReply::Uncommitted { mutation }) => {
                    return Err(format!(
                        "background approval task foreground did not commit: {mutation:?}"
                    ));
                }
                Err(error) => {
                    return Err(format!(
                        "background approval task foreground failed: {error:?}"
                    ));
                }
            }
        }
        let mut projection =
            TuiSurfaceProjection::from_surface_snapshot(&attachment.baseline.snapshot);
        projection.focus_operation(operation_id.clone());
        let delivery_watermark = controller.surface_delivery_watermark(&operation_id);
        let _ = event_tx.send(TuiEvent::BackgroundTaskOutputAttached {
            task_id: task_id.clone(),
        });
        for event in projection
            .hydrate_after_delivery_watermark(&operation_id, &delivery_watermark)
            .map_err(|error| format!("typed TUI approval hydration failed: {error:?}"))?
        {
            let _ = event_tx.send(event);
        }
        controller
            .install_surface(attachment.client.clone(), operation_id.clone())
            .map_err(|error| error.to_string())?;
        activation.disarm();
        guard.controller_installed();
        Some((guard, projection))
    } else {
        None
    };
    let decision = if approved {
        SurfaceAllowDeny::Allow
    } else {
        SurfaceAllowDeny::Deny
    };
    let result = loop {
        match attachment.client.respond_interaction_by_id(
            SurfaceRequestId::new(),
            interaction.interaction_id.clone(),
            SurfaceClientInteractionAnswer::BackgroundApproval { decision },
        ) {
            Err(orca_runtime::surface::SurfaceClientCommandError::RuntimeUnavailable)
                if Instant::now() < deadline =>
            {
                std::thread::sleep(Duration::from_millis(10));
            }
            result => break result,
        }
    }
    .map_err(|error| format!("background approval response failed: {error:?}"));
    match result? {
        MutationReply::Committed { .. } => {}
        MutationReply::Deferred { .. } => {
            return Err("background approval response was deferred".to_string());
        }
        MutationReply::Uncommitted { mutation } => {
            return Err(format!(
                "background approval response was not committed: {mutation:?}"
            ));
        }
    }
    if let Some((mut guard, mut projection)) = foreground_run.take() {
        projection.focus_operation(operation_id.clone());
        let outcome = drain_operation(
            &surface,
            &attachment.client,
            &operation_id,
            &mut subscription,
            &mut projection,
            controller,
            event_tx,
        )
        .map_err(|error| error.to_string())?;
        if !matches!(
            outcome,
            TuiHostedOperationOutcome::Turn { ref status } if status == "backgrounded"
        ) {
            guard.terminal_observed();
        }
    } else {
        detach(&surface, &attachment.client);
    }
    let snapshot = read_snapshot(thread).map_err(|error| error.to_string())?;
    Ok((
        task_id,
        SurfaceProjectionState::from_surface_snapshot(&snapshot),
    ))
}

pub(crate) fn read_goal(
    thread: &RuntimeSurfaceThreadHandle,
) -> io::Result<Option<orca_core::goal_types::ThreadGoal>> {
    let snapshot = read_snapshot(thread)?;
    Ok(snapshot.goal.as_ref().map(|goal| {
        crate::surface_projection::thread_goal_from_surface(
            goal,
            snapshot.thread.created_at,
            snapshot.thread.updated_at,
        )
    }))
}

pub(crate) fn edit_goal_with_committed(
    thread: &RuntimeSurfaceThreadHandle,
    objective: String,
    committed: impl FnOnce(),
) -> io::Result<SurfaceProjectionState> {
    mutate_idle_goal_with_committed(thread, committed, |goal| {
        Ok(GoalMutationAction::Edit {
            fence: goal_fence(goal),
            objective: NonEmptyText::try_new(objective)
                .map_err(|error| io::Error::other(error.to_string()))?,
            token_budget: GoalTokenBudgetUpdate::Keep,
        })
    })
}

pub(crate) fn clear_goal(
    thread: &RuntimeSurfaceThreadHandle,
) -> io::Result<SurfaceProjectionState> {
    mutate_idle_goal(thread, |goal| {
        Ok(GoalMutationAction::Clear {
            fence: goal_fence(goal),
        })
    })
}

pub(crate) fn pause_goal(
    thread: &RuntimeSurfaceThreadHandle,
) -> io::Result<SurfaceProjectionState> {
    let surface = thread.surface();
    let attachment = attach_goal(&surface, false)?;
    let snapshot = &attachment.baseline.snapshot;
    let current = snapshot
        .goal
        .as_ref()
        .ok_or_else(|| io::Error::other("no goal is currently set"))?;
    let result = attachment
        .client
        .pause_goal_operation(SurfaceRequestId::new(), goal_fence(current));
    detach(&surface, &attachment.client);
    let output = match result
        .map_err(|error| io::Error::other(format!("typed TUI Goal pause failed: {error:?}")))?
    {
        MutationReply::Committed { value, .. } => value,
        MutationReply::Deferred { mutation, .. } => {
            return Err(io::Error::other(format!(
                "typed TUI Goal pause deferred: request={:?} commit={:?}",
                mutation.request_id, mutation.commit_id
            )));
        }
        MutationReply::Uncommitted { mutation } => {
            return Err(io::Error::other(format!(
                "typed TUI Goal pause did not commit: {mutation:?}"
            )));
        }
    };
    committed_goal_projection(thread, &output.goal_cursor)
}

fn mutate_idle_goal(
    thread: &RuntimeSurfaceThreadHandle,
    action: impl FnOnce(&SurfaceGoal) -> io::Result<GoalMutationAction>,
) -> io::Result<SurfaceProjectionState> {
    mutate_idle_goal_with_committed(thread, || {}, action)
}

fn mutate_idle_goal_with_committed(
    thread: &RuntimeSurfaceThreadHandle,
    committed: impl FnOnce(),
    action: impl FnOnce(&SurfaceGoal) -> io::Result<GoalMutationAction>,
) -> io::Result<SurfaceProjectionState> {
    let surface = thread.surface();
    let attachment = attach_goal(&surface, false)?;
    let snapshot = &attachment.baseline.snapshot;
    let current = snapshot
        .goal
        .as_ref()
        .ok_or_else(|| io::Error::other("no goal is currently set"))?;
    let result = attachment
        .client
        .goal_mutation(SurfaceRequestId::new(), action(current)?);
    detach(&surface, &attachment.client);
    let output = committed_goal_output(
        result.map_err(|error| io::Error::other(format!("typed TUI Goal failed: {error:?}")))?,
    )?;
    committed();
    committed_goal_projection(thread, &output.change_cursor)
}

fn committed_goal_projection(
    thread: &RuntimeSurfaceThreadHandle,
    change_cursor: &orca_runtime::surface::SurfaceCursor,
) -> io::Result<SurfaceProjectionState> {
    let snapshot = read_snapshot(thread).map_err(|error| {
        io::Error::other(format!(
            "Goal mutation committed but TUI projection failed: {error}"
        ))
    })?;
    if !goal_projection_cursor_covers_commit(&snapshot.cursor, change_cursor) {
        return Err(io::Error::other(
            "Goal mutation committed but TUI projection failed: fresh snapshot did not include the committed cursor",
        ));
    }
    let projection = SurfaceProjectionState::from_surface_snapshot(&snapshot);
    let presentation = if projection.current_goal.is_some() {
        GoalProjectionPresentation::Updated
    } else {
        GoalProjectionPresentation::Cleared
    };
    Ok(projection.with_goal_presentation(presentation))
}

fn goal_projection_cursor_covers_commit(
    snapshot_cursor: &orca_runtime::surface::SurfaceCursor,
    committed_cursor: &orca_runtime::surface::SurfaceCursor,
) -> bool {
    snapshot_cursor.thread_id == committed_cursor.thread_id
        && snapshot_cursor.incarnation == committed_cursor.incarnation
        && snapshot_cursor.next_seq >= committed_cursor.next_seq
}

pub(crate) fn set_goal_and_run_with_committed(
    thread: &RuntimeSurfaceThreadHandle,
    objective: String,
    controller: &TuiSurfaceTaskControl,
    event_tx: &mpsc::Sender<TuiEvent>,
    committed: impl FnOnce(),
) -> io::Result<TuiHostedOperationOutcome> {
    run_goal_mutation(
        thread,
        controller,
        event_tx,
        committed,
        || {},
        move |snapshot| {
            let objective = NonEmptyText::try_new(objective)
                .map_err(|error| io::Error::other(error.to_string()))?;
            Ok(GoalMutationAction::SetAndRun {
                expected_goal: snapshot
                    .goal
                    .as_ref()
                    .map(|goal| ExpectedGoal::Exact(goal_fence(goal)))
                    .unwrap_or(ExpectedGoal::None),
                token_budget: snapshot.goal.as_ref().and_then(|goal| goal.token_budget),
                input: supplied_goal_input(objective.as_str(), &[])?,
                objective,
            })
        },
    )
}

pub(crate) fn resume_goal_and_run(
    thread: &RuntimeSurfaceThreadHandle,
    prompt: String,
    controller: &TuiSurfaceTaskControl,
    event_tx: &mpsc::Sender<TuiEvent>,
) -> io::Result<TuiHostedOperationOutcome> {
    run_goal_mutation(
        thread,
        controller,
        event_tx,
        || {},
        || {},
        move |snapshot| {
            let goal = snapshot
                .goal
                .as_ref()
                .ok_or_else(|| io::Error::other("no goal is currently set"))?;
            Ok(GoalMutationAction::ResumeAndRun {
                fence: goal_fence(goal),
                input: supplied_goal_input(&prompt, &[])?,
            })
        },
    )
}

pub(crate) fn resume_goal_and_run_multimodal(
    thread: &RuntimeSurfaceThreadHandle,
    prompt: String,
    images: Vec<ImageInput>,
    controller: &TuiSurfaceTaskControl,
    event_tx: &mpsc::Sender<TuiEvent>,
) -> io::Result<TuiHostedOperationOutcome> {
    run_goal_mutation(
        thread,
        controller,
        event_tx,
        || {},
        || {},
        move |snapshot| {
            let goal = snapshot
                .goal
                .as_ref()
                .ok_or_else(|| io::Error::other("no goal is currently set"))?;
            Ok(GoalMutationAction::ResumeAndRun {
                fence: goal_fence(goal),
                input: supplied_goal_input(&prompt, &images)?,
            })
        },
    )
}

pub(crate) fn resume_goal_and_run_with_started(
    thread: &RuntimeSurfaceThreadHandle,
    prompt: String,
    controller: &TuiSurfaceTaskControl,
    event_tx: &mpsc::Sender<TuiEvent>,
    started: impl FnOnce(),
) -> io::Result<TuiHostedOperationOutcome> {
    run_goal_mutation(
        thread,
        controller,
        event_tx,
        || {},
        started,
        move |snapshot| {
            let goal = snapshot
                .goal
                .as_ref()
                .ok_or_else(|| io::Error::other("no goal is currently set"))?;
            Ok(GoalMutationAction::ResumeAndRun {
                fence: goal_fence(goal),
                input: supplied_goal_input(&prompt, &[])?,
            })
        },
    )
}

fn run_goal_mutation(
    thread: &RuntimeSurfaceThreadHandle,
    controller: &TuiSurfaceTaskControl,
    event_tx: &mpsc::Sender<TuiEvent>,
    committed: impl FnOnce(),
    started: impl FnOnce(),
    action: impl FnOnce(&SurfaceSnapshot) -> io::Result<GoalMutationAction>,
) -> io::Result<TuiHostedOperationOutcome> {
    let mut activation = SurfaceActivationGuard::begin(controller)?;
    let surface = thread.surface();
    let attachment = attach_goal(&surface, true)?;
    let mut guard = SurfaceRunGuard::new(&surface, attachment.client.clone(), controller);
    let mut subscription = surface
        .claim_subscription(&attachment.subscription)
        .ok_or_else(|| io::Error::other("typed TUI Goal subscription unavailable"))?;
    let mut projection = TuiSurfaceProjection::from_surface_snapshot(&attachment.baseline.snapshot);
    let output = committed_goal_output(
        attachment
            .client
            .goal_mutation(
                SurfaceRequestId::new(),
                action(&attachment.baseline.snapshot)?,
            )
            .map_err(|error| io::Error::other(format!("typed TUI Goal failed: {error:?}")))?,
    )?;
    committed();
    let goal = output
        .goal
        .as_ref()
        .ok_or_else(|| io::Error::other("typed TUI Goal mutation removed the goal"))?;
    let operation_id = output
        .operation_id
        .ok_or_else(|| io::Error::other("typed TUI Goal mutation did not start an operation"))?;
    guard.bind_operation(operation_id.clone());
    projection.focus_operation(operation_id.clone());
    controller.install_surface_goal(
        attachment.client.clone(),
        operation_id.clone(),
        goal_fence(goal),
    )?;
    started();
    activation.disarm();
    guard.controller_installed();
    let result = drain_operation(
        &surface,
        &attachment.client,
        &operation_id,
        &mut subscription,
        &mut projection,
        controller,
        event_tx,
    );
    if result.is_ok() {
        guard.terminal_observed();
    }
    result
}

fn attach_goal(
    surface: &RuntimeSurfaceHandle,
    running: bool,
) -> io::Result<orca_runtime::surface::FreshSurfaceAttachment> {
    let mut capabilities = BTreeSet::from([
        SurfaceCapability::ReadSnapshot,
        SurfaceCapability::ManageGoal,
    ]);
    let mut interaction_capabilities = BTreeSet::new();
    if running {
        capabilities.extend([
            SurfaceCapability::SubmitOperation,
            SurfaceCapability::ControlBoundOperation,
            SurfaceCapability::RespondGrantedInteraction,
        ]);
        interaction_capabilities.extend([
            SurfaceInteractionKind::ToolApproval,
            SurfaceInteractionKind::PermissionRequest,
            SurfaceInteractionKind::UserInput,
            SurfaceInteractionKind::McpElicitation,
        ]);
    }
    match surface.attach_fresh(FreshAttachRequest {
        request_id: SurfaceRequestId::new(),
        role: SurfaceAttachmentRole::Tui,
        requested_capabilities: capabilities,
        interaction_capabilities,
    }) {
        AttachResult::FreshAttached { attachment } => Ok(attachment),
        _ => Err(io::Error::other("typed TUI Goal attachment unavailable")),
    }
}

fn committed_goal_output(
    reply: MutationReply<orca_runtime::surface::GoalMutationOutput>,
) -> io::Result<orca_runtime::surface::GoalMutationOutput> {
    match reply {
        MutationReply::Committed { value, .. } => Ok(value),
        MutationReply::Deferred { mutation, .. } => Err(io::Error::other(format!(
            "typed TUI Goal mutation deferred: request={:?} commit={:?}",
            mutation.request_id, mutation.commit_id
        ))),
        MutationReply::Uncommitted { mutation } => Err(io::Error::other(format!(
            "typed TUI Goal mutation did not commit: {mutation:?}"
        ))),
    }
}

fn supplied_goal_input(prompt: &str, images: &[ImageInput]) -> io::Result<GoalRunInput> {
    let mut blocks = vec![SurfaceInputRequestBlock::Text {
        text: DisplayText::new(prompt),
    }];
    blocks.extend(images.iter().map(surface_image_block));
    Ok(GoalRunInput::Supplied {
        request: SurfaceInputRequest {
            blocks: NonEmptyVec::try_new(blocks)
                .map_err(|error| io::Error::other(error.to_string()))?,
        },
    })
}

fn surface_image_block(image: &ImageInput) -> SurfaceInputRequestBlock {
    let detail = match image.detail {
        orca_core::conversation::ImageDetail::Low => SurfaceImageDetail::Low,
        orca_core::conversation::ImageDetail::High => SurfaceImageDetail::High,
        orca_core::conversation::ImageDetail::Original => SurfaceImageDetail::Original,
        orca_core::conversation::ImageDetail::Auto => SurfaceImageDetail::Auto,
    };
    let source = match &image.source {
        ImageSource::Base64 { media_type, data } => SurfaceImageSource::Base64 {
            media_type: orca_runtime::surface::CanonicalMime::try_new(media_type.clone())
                .expect("validated image MIME"),
            data: data.clone(),
            digest: Sha256Digest::digest(
                &base64::Engine::decode(
                    &base64::engine::general_purpose::STANDARD,
                    data.as_bytes(),
                )
                .expect("validated image base64"),
            ),
        },
        ImageSource::Url { url } => SurfaceImageSource::Url {
            url: orca_runtime::surface::CanonicalUri::try_new(url.clone())
                .expect("validated image URL"),
        },
        ImageSource::File { file_id } => SurfaceImageSource::File {
            file_id: NonEmptyText::try_new(file_id.clone()).expect("validated image file id"),
        },
    };
    SurfaceInputRequestBlock::Image { source, detail }
}

fn goal_fence(goal: &SurfaceGoal) -> SurfaceGoalFence {
    SurfaceGoalFence {
        goal_id: goal.goal_id.clone(),
        goal_revision: goal.goal_revision,
        goal_owner_epoch: goal.goal_owner_epoch,
    }
}

pub(crate) fn launch_workflow(
    thread: &RuntimeSurfaceThreadHandle,
    name: &str,
    raw_args: Option<&str>,
    event_tx: &mpsc::Sender<TuiEvent>,
) -> io::Result<()> {
    if thread.session_id().is_none() {
        return Err(io::Error::other(
            "typed workflow launch requires recorded conversation history",
        ));
    }
    let surface = thread.surface();
    let attach_deadline = Instant::now() + Duration::from_secs(5);
    let attachment = loop {
        match surface.attach_fresh(FreshAttachRequest {
            request_id: SurfaceRequestId::new(),
            role: SurfaceAttachmentRole::Tui,
            requested_capabilities: BTreeSet::from([
                SurfaceCapability::ReadSnapshot,
                SurfaceCapability::ControlBoundOperation,
                SurfaceCapability::ManageWorkflow,
            ]),
            interaction_capabilities: BTreeSet::new(),
        }) {
            AttachResult::FreshAttached { attachment } => break attachment,
            AttachResult::Unavailable {
                reason: SurfaceUnavailableReason::RuntimeUnavailable,
            } if Instant::now() < attach_deadline => {
                std::thread::sleep(Duration::from_millis(10));
            }
            AttachResult::Denied { reason } => {
                return Err(io::Error::other(format!(
                    "typed TUI workflow attachment denied: {reason:?}"
                )));
            }
            AttachResult::Unavailable { reason } => {
                return Err(io::Error::other(format!(
                    "typed TUI workflow attachment unavailable: {reason:?}"
                )));
            }
            AttachResult::ThreadClosed { .. } => {
                return Err(io::Error::other(
                    "typed TUI workflow attachment found a closed thread",
                ));
            }
            AttachResult::CursorAttached { .. }
            | AttachResult::SnapshotRequired { .. }
            | AttachResult::InvalidCursor { .. } => {
                return Err(io::Error::other(
                    "typed TUI workflow fresh attachment returned an invalid result",
                ));
            }
        }
    };
    let mut subscription = surface
        .claim_subscription(&attachment.subscription)
        .ok_or_else(|| io::Error::other("typed TUI workflow subscription unavailable"))?;
    let mut projection = TuiSurfaceProjection::from_surface_snapshot(&attachment.baseline.snapshot);
    let result = attachment.client.workflow_control(
        SurfaceRequestId::new(),
        WorkflowControlAction::Launch {
            catalog_entry_id: SurfaceCatalogEntryId::try_new(name)
                .map_err(|error| io::Error::other(error.to_string()))?,
            observed_catalog_revision: WorkflowCatalogRevision::try_new(1)
                .expect("initial workflow catalog revision is positive"),
            args: parse_workflow_args(raw_args)?,
            parent: None,
        },
    );
    use crate::diagnostics::WORKFLOW_NOT_STARTED_PREFIX;
    let output = match result.map_err(|error| {
        let cause = match error {
            SurfaceClientCommandError::RuntimeUnavailable => "the runtime is unavailable",
            SurfaceClientCommandError::Unauthorized => {
                "the TUI may not manage workflows in this conversation"
            }
        };
        io::Error::other(format!("{WORKFLOW_NOT_STARTED_PREFIX}{cause}"))
    })? {
        MutationReply::Committed { value, .. } => value,
        MutationReply::Deferred { mutation, .. } => {
            detach(&surface, &attachment.client);
            return Err(io::Error::other(format!(
                "typed TUI workflow launch deferred: request={:?} commit={:?}",
                mutation.request_id, mutation.commit_id
            )));
        }
        MutationReply::Uncommitted { mutation } => {
            detach(&surface, &attachment.client);
            let cause = match &mutation {
                UncommittedMutation::Invalid { error, .. } => error.error().message.as_str(),
                UncommittedMutation::Stale { error, .. } => error.error().message.as_str(),
                UncommittedMutation::Unavailable { error, .. } => error.error().message.as_str(),
                UncommittedMutation::CommitFailed { error, .. } => error.error().message.as_str(),
            };
            return Err(io::Error::other(format!(
                "{WORKFLOW_NOT_STARTED_PREFIX}{cause}"
            )));
        }
    };
    let operation_id = output
        .operation_id
        .ok_or_else(|| io::Error::other("typed TUI workflow launch has no operation"))?;
    let monitor_client = attachment.client.clone();
    let monitor_surface = surface.clone();
    let monitor_events = event_tx.clone();
    let monitor_operation_id = operation_id.clone();
    let monitor_workflow_run_id = output.workflow.workflow_run_id.clone();
    std::thread::Builder::new()
        .name(format!("tui-workflow-{}", output.workflow.task_id.as_str()))
        .spawn(move || {
            let mut notification_sent = false;
            let mut retry_visible = false;
            loop {
                let Some(item) = subscription.recv_timeout(Duration::from_millis(100)) else {
                    continue;
                };
                match item {
                    SurfaceSubscriptionItem::Batch { batch } => {
                        let terminal = batch.events.as_slice().iter().any(|envelope| {
                            matches!(
                                &envelope.event,
                                SurfaceEvent::Operation(OperationPatch::Terminal { record })
                                    if record.operation_id == monitor_operation_id
                            )
                        });
                        let workflow_terminal =
                            batch_contains_workflow_terminal(&batch, &monitor_workflow_run_id);
                        match projection.project_typed_batch(&batch) {
                            Ok(events) => {
                                for event in events {
                                    let _ = monitor_events.send(event);
                                }
                                if workflow_terminal && !notification_sent {
                                    if let Some(event) = projection
                                        .terminal_workflow_notification(&monitor_workflow_run_id)
                                    {
                                        let _ = monitor_events.send(event);
                                        notification_sent = true;
                                    }
                                }
                            }
                            Err(error) => {
                                let _ = monitor_events.send(TuiEvent::Error(format!(
                                    "typed TUI workflow projection failed: {error:?}"
                                )));
                                let _ = monitor_client.cancel_operation(
                                    SurfaceRequestId::new(),
                                    monitor_operation_id.clone(),
                                );
                                break;
                            }
                        }
                        if terminal {
                            break;
                        }
                    }
                    SurfaceSubscriptionItem::ProviderRetry {
                        operation_id,
                        retry,
                    } => {
                        if operation_id == monitor_operation_id {
                            retry_visible = retry.is_some();
                            let _ = monitor_events.send(TuiEvent::WorkflowProviderRetry {
                                operation_id,
                                retry,
                            });
                        }
                    }
                    SurfaceSubscriptionItem::Gap { required } => {
                        let _ = monitor_events.send(TuiEvent::Error(format!(
                            "typed TUI workflow subscription gap requires {:?}",
                            required.reason
                        )));
                        let _ = monitor_client.cancel_operation(
                            SurfaceRequestId::new(),
                            monitor_operation_id.clone(),
                        );
                        break;
                    }
                    SurfaceSubscriptionItem::Sealed { .. } => break,
                }
            }
            if retry_visible {
                let _ = monitor_events.send(TuiEvent::WorkflowProviderRetry {
                    operation_id: monitor_operation_id,
                    retry: None,
                });
            }
            detach(&monitor_surface, &monitor_client);
        })
        .map_err(|error| {
            let _ = attachment
                .client
                .cancel_operation(SurfaceRequestId::new(), operation_id);
            detach(&surface, &attachment.client);
            io::Error::other(format!(
                "failed to start typed TUI workflow monitor: {error}"
            ))
        })?;
    Ok(())
}

fn batch_contains_workflow_terminal(
    batch: &orca_runtime::surface::SurfaceCommitBatch,
    workflow_run_id: &SurfaceWorkflowRunId,
) -> bool {
    batch.events.as_slice().iter().any(|event| {
        matches!(
            &event.event,
            SurfaceEvent::Workflow(
                WorkflowPatch::Completed { fence, .. }
                    | WorkflowPatch::Failed { fence, .. }
                    | WorkflowPatch::Stopped { fence, .. }
                    | WorkflowPatch::Cancelled { fence, .. }
            ) if &fence.workflow_run_id == workflow_run_id
        )
    })
}

fn parse_workflow_args(raw_args: Option<&str>) -> io::Result<Vec<(NonEmptyText, DisplayText)>> {
    let Some(raw) = raw_args.map(str::trim).filter(|raw| !raw.is_empty()) else {
        return Ok(Vec::new());
    };
    let mut args = std::collections::BTreeMap::<String, serde_json::Value>::new();
    if raw.starts_with('{') {
        let value: serde_json::Value =
            serde_json::from_str(raw).map_err(|error| io::Error::other(error.to_string()))?;
        let object = value
            .as_object()
            .ok_or_else(|| io::Error::other("workflow args JSON must be an object"))?;
        for (name, value) in object {
            args.insert(name.clone(), value.clone());
        }
    } else {
        for part in raw.split_whitespace() {
            let (name, value) = part.split_once('=').ok_or_else(|| {
                io::Error::other(format!("workflow arg `{part}` must use key=value"))
            })?;
            if name.trim().is_empty() {
                return Err(io::Error::other("workflow arg key cannot be empty"));
            }
            let value = serde_json::from_str(value)
                .unwrap_or_else(|_| serde_json::Value::String(value.to_string()));
            if args.insert(name.to_string(), value).is_some() {
                return Err(io::Error::other(format!(
                    "workflow arg `{name}` was provided more than once"
                )));
            }
        }
    }
    args.into_iter()
        .map(|(name, value)| {
            Ok((
                NonEmptyText::try_new(name).map_err(|error| io::Error::other(error.to_string()))?,
                DisplayText::new(value.to_string()),
            ))
        })
        .collect()
}

pub(crate) fn add_pinned_context(
    thread: &RuntimeSurfaceThreadHandle,
    note: &str,
) -> io::Result<()> {
    let surface = thread.surface();
    let attachment = match surface.attach_fresh(FreshAttachRequest {
        request_id: SurfaceRequestId::new(),
        role: SurfaceAttachmentRole::Tui,
        requested_capabilities: BTreeSet::from([
            SurfaceCapability::ReadSnapshot,
            SurfaceCapability::ManagePinnedContext,
        ]),
        interaction_capabilities: BTreeSet::new(),
    }) {
        AttachResult::FreshAttached { attachment } => attachment,
        _ => {
            return Err(io::Error::other(
                "typed TUI pinned context attachment unavailable",
            ));
        }
    };
    let revision = attachment.baseline.snapshot.pinned_context.revision;
    let entry = SurfacePinnedContextEntry {
        id: SurfaceCatalogEntryId::try_new(format!(
            "tui-note-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ))
        .map_err(|error| io::Error::other(error.to_string()))?,
        kind: SurfacePinnedContextKind::User,
        label: orca_runtime::surface::NonEmptyText::try_new("remembered note")
            .map_err(|error| io::Error::other(error.to_string()))?,
        content: DisplayText::new(note),
        content_digest: Sha256Digest::digest(note.as_bytes()),
        source_revision: PinnedContextSourceRevision::User(
            PinnedUserRevision::try_new(1).expect("user pinned revision is positive"),
        ),
    };
    let result = attachment.client.pinned_context_mutation(
        SurfaceRequestId::new(),
        PinnedContextAction::Add {
            expected_revision: revision,
            entry,
            memory_receipt: None,
        },
    );
    detach(&surface, &attachment.client);
    match result
        .map_err(|error| io::Error::other(format!("typed TUI pinned context failed: {error:?}")))?
    {
        MutationReply::Committed { .. } => Ok(()),
        MutationReply::Uncommitted { mutation } => Err(io::Error::other(format!(
            "typed TUI pinned context did not commit: {mutation:?}"
        ))),
        MutationReply::Deferred { .. } => {
            Err(io::Error::other("typed TUI pinned context deferred"))
        }
    }
}

fn run_typed_thread(
    thread: &RuntimeSurfaceThreadHandle,
    request: HostedTurnRequest,
    config: RunConfig,
    controller: &TuiSurfaceTaskControl,
    event_tx: &mpsc::Sender<TuiEvent>,
) -> io::Result<TuiHostedOperationOutcome> {
    let surface = thread.surface();
    run_typed_surface(&surface, request, config, controller, event_tx)
}

fn run_typed_surface(
    surface: &RuntimeSurfaceHandle,
    request: HostedTurnRequest,
    config: RunConfig,
    controller: &TuiSurfaceTaskControl,
    event_tx: &mpsc::Sender<TuiEvent>,
) -> io::Result<TuiHostedOperationOutcome> {
    let mut activation = SurfaceActivationGuard::begin(controller)?;
    let attachment = match surface.attach_fresh(FreshAttachRequest {
        request_id: SurfaceRequestId::new(),
        role: SurfaceAttachmentRole::Tui,
        requested_capabilities: BTreeSet::from([
            SurfaceCapability::ReadSnapshot,
            SurfaceCapability::SubmitOperation,
            SurfaceCapability::ControlBoundOperation,
            SurfaceCapability::RespondGrantedInteraction,
        ]),
        interaction_capabilities: BTreeSet::from([
            SurfaceInteractionKind::ToolApproval,
            SurfaceInteractionKind::PermissionRequest,
            SurfaceInteractionKind::UserInput,
            SurfaceInteractionKind::McpElicitation,
        ]),
    }) {
        AttachResult::FreshAttached { attachment } => attachment,
        AttachResult::Denied { .. } => {
            return Err(io::Error::other("typed TUI surface attachment denied"));
        }
        AttachResult::CursorAttached { .. }
        | AttachResult::SnapshotRequired { .. }
        | AttachResult::InvalidCursor { .. }
        | AttachResult::ThreadClosed { .. }
        | AttachResult::Unavailable { .. } => {
            return Err(io::Error::other("typed TUI surface unavailable"));
        }
    };
    let mut guard = SurfaceRunGuard::new(&surface, attachment.client.clone(), controller);
    let mut subscription = surface
        .claim_subscription(&attachment.subscription)
        .ok_or_else(|| io::Error::other("typed TUI surface subscription unavailable"))?;
    let mut projection = TuiSurfaceProjection::from_surface_snapshot(&attachment.baseline.snapshot);
    if !typed_config_matches_surface(&config, &attachment.baseline.snapshot) {
        return Err(io::Error::other(
            "typed TUI config differs from runtime surface settings; update settings before submitting",
        ));
    }
    for event in projection.hydrate_open_streams() {
        let _ = event_tx
            .send(event.at_surface_cursor(controller.view().is_some(), projection.cursor()));
    }
    let mut input_blocks = vec![SurfaceInputRequestBlock::Text {
        text: orca_runtime::surface::DisplayText::new(request.prompt()),
    }];
    input_blocks.extend(request.images().iter().map(surface_image_block));
    let intent = OperationRequestIntent {
        correlation: OperationIngressCorrelation::TuiUser,
        kind: OperationKind::UserTurn,
        input: Some(SurfaceInputRequest {
            blocks: orca_runtime::surface::NonEmptyVec::try_new(input_blocks)
                .map_err(|error| io::Error::other(error.to_string()))?,
        }),
        replayability: ReplayabilityRequest::CaptureReplayableCapsule,
        settings_preparation: OperationSettingsPreparation::UseCurrent {
            expected_settings_revision: attachment.baseline.snapshot.settings.thread_revision,
            expected_policy_epoch: attachment.baseline.snapshot.settings.effective.policy_epoch,
        },
    };
    let reserved = match attachment
        .client
        .reserve_operation(SurfaceRequestId::new(), intent)
        .map_err(|error| io::Error::other(format!("typed TUI reserve failed: {error:?}")))?
    {
        MutationReply::Committed { value, .. } => value,
        MutationReply::Deferred {
            mutation,
            partial: orca_runtime::surface::DeferredCommandValue::Provisional { value },
        } => {
            guard.bind_operation(value.operation_id.clone());
            return Err(io::Error::other(format!(
                "typed TUI reserve deferred and requires runtime reconciliation: request={:?} commit={:?}",
                mutation.request_id, mutation.commit_id
            )));
        }
        MutationReply::Deferred {
            mutation,
            partial: orca_runtime::surface::DeferredCommandValue::NoValue,
        } => {
            return Err(io::Error::other(format!(
                "typed TUI reserve deferred without provisional operation: request={:?} commit={:?}",
                mutation.request_id, mutation.commit_id
            )));
        }
        MutationReply::Uncommitted { mutation } => {
            return Err(io::Error::other(format!(
                "typed TUI reserve did not commit: {mutation:?}"
            )));
        }
    };
    let operation_id = reserved.operation_id.clone();
    guard.bind_operation(operation_id.clone());
    projection.focus_operation(operation_id.clone());
    match attachment
        .client
        .admit_reserved(
            SurfaceRequestId::new(),
            operation_id.clone(),
            reserved.lease.lease_id,
        )
        .map_err(|error| io::Error::other(format!("typed TUI admission failed: {error:?}")))?
    {
        MutationReply::Committed { .. } => {}
        MutationReply::Deferred { mutation, .. } => {
            return Err(io::Error::other(format!(
                "typed TUI admission deferred and requires runtime reconciliation: request={:?} commit={:?}",
                mutation.request_id, mutation.commit_id
            )));
        }
        MutationReply::Uncommitted { mutation } => {
            return Err(io::Error::other(format!(
                "typed TUI admission did not commit: {mutation:?}"
            )));
        }
    }
    controller.install_surface(attachment.client.clone(), operation_id.clone())?;
    activation.disarm();
    guard.controller_installed();

    let result = drain_operation(
        &surface,
        &attachment.client,
        &operation_id,
        &mut subscription,
        &mut projection,
        controller,
        event_tx,
    );
    if result.is_ok() {
        guard.terminal_observed();
    }
    result
}

#[derive(Clone, Copy)]
enum RecoveryControl {
    Resume,
    Cancel,
}

fn control_recovered_operation(
    thread: &RuntimeSurfaceThreadHandle,
    expected_operation_id: &SurfaceOperationId,
    controller: &TuiSurfaceTaskControl,
    event_tx: &mpsc::Sender<TuiEvent>,
    control: RecoveryControl,
) -> io::Result<TuiHostedOperationOutcome> {
    let mut activation = SurfaceActivationGuard::begin(controller)?;
    let surface = thread.surface();
    let attachment = match surface.attach_fresh(FreshAttachRequest {
        request_id: SurfaceRequestId::new(),
        role: SurfaceAttachmentRole::Tui,
        requested_capabilities: BTreeSet::from([
            SurfaceCapability::ReadSnapshot,
            SurfaceCapability::ControlBoundOperation,
            SurfaceCapability::RespondGrantedInteraction,
        ]),
        interaction_capabilities: BTreeSet::from([
            SurfaceInteractionKind::ToolApproval,
            SurfaceInteractionKind::PermissionRequest,
            SurfaceInteractionKind::UserInput,
            SurfaceInteractionKind::McpElicitation,
        ]),
    }) {
        AttachResult::FreshAttached { attachment } => attachment,
        AttachResult::Denied { .. } => {
            return Err(io::Error::other("typed TUI recovery attachment denied"));
        }
        AttachResult::CursorAttached { .. }
        | AttachResult::SnapshotRequired { .. }
        | AttachResult::InvalidCursor { .. }
        | AttachResult::ThreadClosed { .. }
        | AttachResult::Unavailable { .. } => {
            return Err(io::Error::other(
                "typed TUI recovery attachment unavailable",
            ));
        }
    };
    let mut guard = SurfaceRunGuard::new(&surface, attachment.client.clone(), controller);
    guard.preserve_operation();
    let recovery = attachment
        .baseline
        .snapshot
        .recoverable_user_operation()
        .ok_or_else(|| io::Error::other("no recoverable operation is available"))?;
    let operation_id = recovery.operation_id().clone();
    if &operation_id != expected_operation_id {
        return Err(io::Error::other(
            "recoverable operation changed before the command was admitted",
        ));
    }
    guard.bind_operation(operation_id.clone());
    let mut subscription = surface
        .claim_subscription(&attachment.subscription)
        .ok_or_else(|| io::Error::other("typed TUI recovery subscription unavailable"))?;
    let mut projection = TuiSurfaceProjection::from_surface_snapshot(&attachment.baseline.snapshot);
    projection.focus_operation(operation_id.clone());
    for event in projection.hydrate_open_streams() {
        let _ = event_tx
            .send(event.at_surface_cursor(controller.view().is_some(), projection.cursor()));
    }

    match control {
        RecoveryControl::Resume => {
            match attachment
                .client
                .resume_recoverable(SurfaceRequestId::new(), recovery)
                .map_err(|error| io::Error::other(format!("typed TUI resume failed: {error:?}")))?
            {
                MutationReply::Committed { .. } => guard.operation_started(),
                MutationReply::Deferred { mutation, .. } => {
                    return Err(io::Error::other(format!(
                        "typed TUI resume deferred and requires runtime reconciliation: request={:?} commit={:?}",
                        mutation.request_id, mutation.commit_id
                    )));
                }
                MutationReply::Uncommitted { mutation } => {
                    return Err(io::Error::other(format!(
                        "typed TUI resume did not commit: {mutation:?}"
                    )));
                }
            }
        }
        RecoveryControl::Cancel => {
            match attachment
                .client
                .cancel_operation(SurfaceRequestId::new(), operation_id.clone())
                .map_err(|error| {
                    io::Error::other(format!("typed TUI recovery cancel failed: {error:?}"))
                })? {
                MutationReply::Committed { .. } => {}
                MutationReply::Deferred { mutation, .. } => {
                    return Err(io::Error::other(format!(
                        "typed TUI recovery cancel deferred and requires runtime reconciliation: request={:?} commit={:?}",
                        mutation.request_id, mutation.commit_id
                    )));
                }
                MutationReply::Uncommitted { mutation } => {
                    return Err(io::Error::other(format!(
                        "typed TUI recovery cancel did not commit: {mutation:?}"
                    )));
                }
            }
        }
    }

    controller.install_surface(attachment.client.clone(), operation_id.clone())?;
    activation.disarm();
    guard.controller_installed();
    let result = drain_operation(
        &surface,
        &attachment.client,
        &operation_id,
        &mut subscription,
        &mut projection,
        controller,
        event_tx,
    );
    if result.is_ok() {
        guard.terminal_observed();
    }
    result
}

fn typed_config_matches_surface(
    config: &RunConfig,
    snapshot: &orca_runtime::surface::SurfaceSnapshot,
) -> bool {
    let expected_cwd = config.cwd.clone().unwrap_or_else(|| {
        std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("/"))
    });
    let Ok(expected_cwd) = orca_runtime::surface::CanonicalPath::try_new(expected_cwd) else {
        return false;
    };
    let expected_roots = config
        .runtime_workspace_roots
        .clone()
        .unwrap_or_else(|| vec![expected_cwd.as_path().to_path_buf()]);
    let expected_roots = expected_roots
        .into_iter()
        .map(orca_runtime::surface::CanonicalPath::try_new)
        .collect::<Result<Vec<_>, _>>();
    let Ok(expected_roots) = expected_roots else {
        return false;
    };
    let expected_approval_mode = match config.approval_mode {
        orca_core::approval_types::ApprovalMode::Suggest => {
            orca_runtime::surface::SurfaceApprovalMode::Suggest
        }
        orca_core::approval_types::ApprovalMode::AutoEdit => {
            orca_runtime::surface::SurfaceApprovalMode::AutoEdit
        }
        orca_core::approval_types::ApprovalMode::FullAuto => {
            orca_runtime::surface::SurfaceApprovalMode::FullAuto
        }
        orca_core::approval_types::ApprovalMode::Plan => {
            orca_runtime::surface::SurfaceApprovalMode::Plan
        }
    };
    let expected_reasoning = match config.reasoning_effort {
        orca_core::config::ReasoningEffort::Low => {
            orca_runtime::surface::SurfaceReasoningEffort::Low
        }
        orca_core::config::ReasoningEffort::High => {
            orca_runtime::surface::SurfaceReasoningEffort::High
        }
        orca_core::config::ReasoningEffort::Max => {
            orca_runtime::surface::SurfaceReasoningEffort::Max
        }
    };
    snapshot.settings.effective.model.as_str() == config.model.display_name()
        && snapshot.settings.effective.cwd == expected_cwd
        && snapshot.settings.effective.workspace_roots == expected_roots
        && snapshot.settings.effective.approval_mode == expected_approval_mode
        && snapshot.settings.effective.reasoning_effort == expected_reasoning
}

fn drain_operation(
    surface: &RuntimeSurfaceHandle,
    client: &RuntimeSurfaceClientHandle,
    operation_id: &SurfaceOperationId,
    subscription: &mut orca_runtime::surface::SurfaceSubscriptionReceiver,
    projection: &mut TuiSurfaceProjection,
    controller: &TuiSurfaceTaskControl,
    event_tx: &mpsc::Sender<TuiEvent>,
) -> io::Result<TuiHostedOperationOutcome> {
    drain_operation_with_boundary(
        surface,
        client,
        operation_id,
        subscription,
        projection,
        controller,
        event_tx,
        false,
    )
}

struct TerminalWaiterGuard {
    cancellation: OptionalProcessLocalCancel,
    waiter: Option<std::thread::JoinHandle<()>>,
}

type TerminalWaitReceiver =
    mpsc::Receiver<Result<WaitOperationTerminalResult, SurfaceClientCommandError>>;

impl TerminalWaiterGuard {
    fn start(
        client: &RuntimeSurfaceClientHandle,
        operation: &SurfaceOperationId,
    ) -> (Self, TerminalWaitReceiver) {
        let (sender, receiver) = mpsc::bounded(1);
        let cancellation = OptionalProcessLocalCancel::new();
        let caller = cancellation.clone();
        let client = client.clone();
        let operation = operation.clone();
        let waiter = std::thread::spawn(move || {
            let result = client.wait_operation_terminal_with_cancel(
                SurfaceRequestId::new(),
                operation,
                caller,
            );
            let _ = sender.send(result);
        });
        (
            Self {
                cancellation,
                waiter: Some(waiter),
            },
            receiver,
        )
    }

    fn cancel_and_join(&mut self) {
        self.cancellation.cancel();
        self.join();
    }

    fn join(&mut self) {
        if let Some(waiter) = self.waiter.take() {
            let _ = waiter.join();
        }
    }
}

impl Drop for TerminalWaiterGuard {
    fn drop(&mut self) {
        self.cancel_and_join();
    }
}

struct OperationDeliveryGuard<'sender> {
    sender: &'sender mpsc::Sender<TuiEvent>,
    operation: SurfaceOperationId,
    routed: bool,
    release_at: Option<orca_runtime::surface::SurfaceCursor>,
    reader: Option<crate::operation_controller::MainReader>,
}

impl<'sender> OperationDeliveryGuard<'sender> {
    fn new(
        sender: &'sender mpsc::Sender<TuiEvent>,
        operation: &SurfaceOperationId,
        routed: bool,
    ) -> Self {
        Self {
            sender,
            operation: operation.clone(),
            routed,
            release_at: None,
            reader: None,
        }
    }

    fn for_reader(
        sender: &'sender mpsc::Sender<TuiEvent>,
        operation: &SurfaceOperationId,
        controller: &TuiSurfaceTaskControl,
    ) -> Self {
        let mut guard = Self::new(sender, operation, controller.view().is_some());
        guard.reader = controller.main_reader(operation);
        if let Some(reader) = &guard.reader {
            reader.begin();
        }
        guard
    }

    fn send(&mut self, event: TuiEvent, cursor: &orca_runtime::surface::SurfaceCursor) -> bool {
        let terminal = matches!(
            event,
            TuiEvent::SessionCompleted { .. } | TuiEvent::TerminalRecoveryNeeded(_)
        );
        let event = event.at_operation_cursor(self.routed, cursor, &self.operation);
        let owned = matches!(&event, TuiEvent::SurfaceDelivery(delivery) if delivery.2.is_some());
        if terminal && let Some(reader) = self.reader.take() {
            reader.close();
        }
        if self.sender.send(event).is_err() {
            return false;
        }
        if terminal {
            self.release_at = None;
        } else if owned || self.release_at.is_some() {
            self.release_at = Some(cursor.clone());
        }
        true
    }

    fn failed(&mut self, cursor: &orca_runtime::surface::SurfaceCursor) {
        self.send(
            TuiEvent::SessionCompleted {
                status: "failed".into(),
            },
            cursor,
        );
    }

    fn error(&mut self, message: String, cursor: &orca_runtime::surface::SurfaceCursor) {
        let event = if self.routed {
            TuiEvent::Diagnostic(crate::diagnostics::TuiDiagnostic::from_message(
                crate::diagnostics::DiagnosticContext::Runtime,
                message,
            ))
        } else {
            TuiEvent::Error(message)
        };
        self.send(event, cursor);
    }
}

impl Drop for OperationDeliveryGuard<'_> {
    fn drop(&mut self) {
        let seeded = self.reader.take().and_then(|reader| reader.close());
        if let Some(cursor) = self.release_at.take().or(seeded) {
            let _ = self
                .sender
                .send(TuiEvent::OperationReleased.at_operation_cursor(
                    true,
                    &cursor,
                    &self.operation,
                ));
        }
    }
}

fn drain_operation_with_boundary(
    surface: &RuntimeSurfaceHandle,
    client: &RuntimeSurfaceClientHandle,
    operation_id: &SurfaceOperationId,
    subscription: &mut orca_runtime::surface::SurfaceSubscriptionReceiver,
    projection: &mut TuiSurfaceProjection,
    controller: &TuiSurfaceTaskControl,
    event_tx: &mpsc::Sender<TuiEvent>,
    defer_compacted_until_terminal: bool,
) -> io::Result<TuiHostedOperationOutcome> {
    // Every operation is drained right after its surface is installed, so
    // this is the first thing the renderer hears of it: a message queued from
    // here on goes straight to the runtime's queue. It carries the token of
    // the submit this thread is handling, if there is one: the renderer finds
    // the turn of a message of its own by that, and by nothing else.
    let _ = event_tx.send(TuiEvent::OperationActive {
        token: controller.submit_token(),
    });
    let (mut waiter_guard, wait_rx) = TerminalWaiterGuard::start(client, operation_id);
    let mut terminal_seen = false;
    let mut sealed = false;
    let mut terminal_receipt = None;
    let mut failure: Option<io::Error> = None;
    let mut projected_terminal_event = None;
    let mut projected_terminal_usage = None;
    let mut projected_compacted_event = None;
    let mut delivery = OperationDeliveryGuard::for_reader(event_tx, operation_id, controller);
    while (!terminal_seen || terminal_receipt.is_none()) && !sealed {
        if projection.active_generation_fence(operation_id).is_some()
            && controller.begin_surface_background_handoff(operation_id)
        {
            let fence = projection
                .active_generation_fence(operation_id)
                .expect("background request checked an active generation");
            let transfer = client.transfer_background(
                SurfaceRequestId::new(),
                BackgroundTarget::ActiveGeneration { fence },
            );
            let transfer = match transfer {
                Ok(transfer) => transfer,
                Err(error) => {
                    controller.rollback_surface_background_handoff(operation_id);
                    return Err(io::Error::other(format!(
                        "typed TUI background transfer failed: {error:?}"
                    )));
                }
            };
            match transfer {
                MutationReply::Committed {
                    value: TransferBackgroundOutput::HandedOff { .. },
                    ..
                } => {
                    if !controller.commit_surface_background_handoff(operation_id) {
                        let _ = event_tx.send(TuiEvent::Error(
                            "typed TUI lost its pending background handoff registration after the runtime committed ownership"
                                .to_string(),
                        ));
                    }
                    controller.remember_surface_delivery_watermark(
                        operation_id.clone(),
                        projection.delivery_watermark(operation_id),
                    );
                    if let Err(error) = spawn_background_presentation(
                        surface,
                        operation_id.clone(),
                        controller,
                        event_tx.clone(),
                    ) {
                        let _ = event_tx.send(TuiEvent::Error(format!(
                            "typed TUI could not supervise background presentation: {error}"
                        )));
                    }
                    return Ok(TuiHostedOperationOutcome::Turn {
                        status: "backgrounded".to_string(),
                    });
                }
                MutationReply::Committed {
                    value: TransferBackgroundOutput::QueuedOnStart { .. },
                    ..
                } => {
                    controller.rollback_surface_background_handoff(operation_id);
                    failure = Some(io::Error::other(
                        "typed TUI active turn returned a queued background intent",
                    ));
                    sealed = true;
                }
                MutationReply::Deferred { mutation, .. } => {
                    controller.rollback_surface_background_handoff(operation_id);
                    failure = Some(io::Error::other(format!(
                        "typed TUI background transfer deferred: request={:?} commit={:?}",
                        mutation.request_id, mutation.commit_id
                    )));
                    sealed = true;
                }
                // The runtime keeps the turn in the foreground while it
                // runs subagents: the person reads why, and the turn goes on.
                MutationReply::Uncommitted {
                    mutation:
                        UncommittedMutation::Invalid {
                            target: Some(MutationTarget::Generation { .. }),
                            error,
                            ..
                        },
                } if error.error().code == SurfaceMutationErrorCode::IllegalState => {
                    controller.rollback_surface_background_handoff(operation_id);
                    let _ = event_tx.send(TuiEvent::TurnKeptInForeground(
                        error.error().message.as_str().to_string(),
                    ));
                }
                MutationReply::Uncommitted { mutation } => {
                    controller.rollback_surface_background_handoff(operation_id);
                    failure = Some(io::Error::other(format!(
                        "typed TUI background transfer did not commit: {mutation:?}"
                    )));
                    sealed = true;
                }
            }
        }
        let mut next_item = if terminal_seen || sealed {
            None
        } else {
            subscription.recv_timeout(Duration::from_millis(25))
        };
        while let Some(item) = next_item {
            match item {
                SurfaceSubscriptionItem::Batch { batch } => {
                    terminal_seen |= batch.events.as_slice().iter().any(|envelope| {
                        matches!(
                            &envelope.event,
                            SurfaceEvent::Operation(OperationPatch::Terminal { record })
                                if &record.operation_id == operation_id
                        )
                    });
                    send_operation_requests(&batch, operation_id, controller, &mut delivery);
                    match projection.project_typed_batch(&batch) {
                        Ok(events) => {
                            for event in events {
                                if matches!(event, TuiEvent::SessionCompleted { .. }) {
                                    projected_terminal_event = Some(event);
                                } else if matches!(event, TuiEvent::OperationUsageFinalized(_)) {
                                    projected_terminal_usage = Some(event);
                                } else if defer_compacted_until_terminal
                                    && matches!(&event, TuiEvent::Compacted { .. })
                                {
                                    projected_compacted_event = Some(event);
                                } else {
                                    delivery.send(event, &batch.cursor_after);
                                }
                            }
                        }
                        Err(error) => {
                            failure = Some(io::Error::other(format!(
                                "typed TUI projection failed: {error:?}"
                            )));
                            sealed = true;
                            break;
                        }
                    }
                }
                SurfaceSubscriptionItem::ProviderRetry {
                    operation_id,
                    retry,
                } => {
                    if let Some(event) = projection.project_provider_retry(&operation_id, retry) {
                        let _ = event_tx.send(event);
                    }
                }
                SurfaceSubscriptionItem::Gap { required } => {
                    failure = Some(io::Error::other(format!(
                        "typed TUI subscription gap requires {:?}",
                        required.reason
                    )));
                    sealed = true;
                    break;
                }
                SurfaceSubscriptionItem::Sealed { .. } => sealed = true,
            }
            if sealed || terminal_seen {
                break;
            }
            next_item = subscription.try_recv();
        }
        let receipt = if terminal_seen {
            wait_rx.recv_timeout(Duration::from_millis(25)).ok()
        } else {
            wait_rx.try_recv().ok()
        };
        if let Some(result) = receipt {
            match result {
                Ok(WaitOperationTerminalResult::Terminal { value }) => {
                    if &value.operation_id == operation_id {
                        terminal_receipt = Some(value);
                    } else {
                        failure = Some(io::Error::other(
                            "typed TUI terminal waiter returned another operation",
                        ));
                        sealed = true;
                    }
                }
                Ok(other) => {
                    let message = terminal_wait_failure_message(&other);
                    failure = Some(
                        if matches!(
                            other,
                            WaitOperationTerminalResult::TerminalCommitFailure { .. }
                                | WaitOperationTerminalResult::TerminalProjectionFailure { .. }
                        ) {
                            io::Error::new(io::ErrorKind::Other, TerminalRecoveryRequired(message))
                        } else {
                            io::Error::other(message)
                        },
                    );
                    sealed = true;
                }
                Err(error) => {
                    failure = Some(io::Error::other(format!(
                        "typed TUI terminal wait failed: {error:?}"
                    )));
                    sealed = true;
                }
            }
        }
        if (!terminal_seen || terminal_receipt.is_none()) && !sealed {
            if controller.is_shutdown() {
                let _ = client.cancel_operation(SurfaceRequestId::new(), operation_id.clone());
            }
        }
    }
    if let Some(terminal) = terminal_receipt {
        let status = terminal_status(terminal.terminal.clone()).to_string();
        controller.complete_surface(operation_id);
        controller.remember_surface_delivery_watermark(
            operation_id.clone(),
            projection.delivery_watermark(operation_id),
        );
        controller.remember_surface_terminal_delivery(operation_id.clone());
        if let Some(compacted) = projected_compacted_event.take() {
            delivery.send(compacted, &terminal.cursor);
        }
        if let Some(event) = projected_terminal_usage.or_else(|| match &terminal.terminal {
            OperationTerminal::Succeeded { usage } | OperationTerminal::Blocked { usage, .. } => {
                Some(crate::surface_projection::operation_usage_event(usage))
            }
            _ => None,
        }) {
            delivery.send(event, &terminal.cursor);
        }
        if let Some(terminal_event) = projected_terminal_event {
            delivery.send(terminal_event, &terminal.cursor);
        } else {
            for event in operation_terminal_events(&terminal.terminal) {
                delivery.send(event, &terminal.cursor);
            }
        }
        waiter_guard.join();
        return Ok(TuiHostedOperationOutcome::Turn { status });
    }
    if failure.is_none() && (sealed || !terminal_seen) {
        failure = Some(io::Error::other(
            "typed TUI surface closed before terminal reconciliation",
        ));
    }
    if let Some(error) = failure {
        let _ = client.cancel_operation(SurfaceRequestId::new(), operation_id.clone());
        waiter_guard.cancel_and_join();
        return Err(error);
    }
    waiter_guard.join();
    let terminal = terminal_receipt.expect("terminal receipt checked above");
    let status = terminal_status(terminal.terminal);
    Ok(TuiHostedOperationOutcome::Turn {
        status: status.to_string(),
    })
}

fn send_operation_requests(
    batch: &orca_runtime::surface::SurfaceCommitBatch,
    operation: &SurfaceOperationId,
    controller: &TuiSurfaceTaskControl,
    delivery: &mut OperationDeliveryGuard<'_>,
) {
    use orca_runtime::surface::InteractionPatch;
    for envelope in batch.events.as_slice() {
        if let SurfaceEvent::Interaction(InteractionPatch::Requested { interaction }) =
            &envelope.event
            && &interaction.fence.operation_id == operation
            && let Some(event) = controller.register_surface_interaction(interaction)
        {
            delivery.send(event, &batch.cursor_after);
        } else if delivery.routed
            && let SurfaceEvent::Interaction(patch) = &envelope.event
            && let Some(settlement) = settlement_event(patch)
        {
            delivery.send(settlement, &batch.cursor_after);
        }
    }
}

#[cfg(test)]
pub(crate) fn forwarded_transfer_for_test(
    background: &orca_runtime::surface::SurfaceBackgroundOperation,
    patch: orca_runtime::surface::InteractionPatch,
    control: &TuiSurfaceTaskControl,
) -> TuiEvent {
    use orca_runtime::surface::*;
    let before = background.transferred_at.clone();
    let CursorSourceRevision::Recorded { durable_revision } = before.source_revision else {
        panic!("expected recorded transfer")
    };
    let revision = DurableRevision::try_new(durable_revision.get() + 1).unwrap();
    let class = CommitClass::Recorded {
        thread_owner_epoch: background.fence.operation_fence.thread_owner_epoch,
        durable_revision: revision,
        commit_id: SurfaceCommitId::try_from_bytes(*uuid::Uuid::now_v7().as_bytes()).unwrap(),
    };
    let envelope = SurfaceEventEnvelope {
        ordinal: 0,
        event_id: SurfaceEventId::try_from_bytes(*uuid::Uuid::now_v7().as_bytes()).unwrap(),
        commit_class: class.clone(),
        scope: SurfaceScope::Background {
            fence: background.fence.clone(),
        },
        event: SurfaceEvent::Interaction(patch),
    };
    let mut batch = SurfaceCommitBatch {
        cursor_after: SurfaceCursor {
            next_seq: SequenceNumber::new(before.next_seq.get() + 1),
            source_revision: CursorSourceRevision::Recorded {
                durable_revision: revision,
            },
            ..before.clone()
        },
        cursor_before: before,
        commit_class: class,
        event_count: 1,
        batch_digest: Sha256Digest::new([0; 32]),
        events: NonEmptyVec::try_new(vec![envelope]).unwrap(),
    };
    batch.batch_digest = canonical_batch_digest(&batch);
    let (sender, events) = mpsc::unbounded();
    let mut delivery = OperationDeliveryGuard::new(&sender, &background.operation_id, true);
    send_operation_requests(&batch, &background.operation_id, control, &mut delivery);
    assert_eq!(events.len(), 1);
    events.try_recv().unwrap().into_test_payload()
}

fn settlement_event(patch: &orca_runtime::surface::InteractionPatch) -> Option<TuiEvent> {
    use orca_runtime::surface::InteractionPatch;
    match patch {
        InteractionPatch::Resolved { interaction_id, .. }
        | InteractionPatch::Cancelled { interaction_id, .. }
        | InteractionPatch::Expired { interaction_id, .. }
        | InteractionPatch::Transferred { interaction_id, .. } => Some(
            TuiEvent::SurfaceRequestSettled(format!("{interaction_id:?}")),
        ),
        _ => None,
    }
}

pub(crate) fn follow_queue_operation(
    follow: orca_runtime::runtime_host::QueueSurfaceFollow,
    owner: &orca_runtime::runtime_host::RuntimeThreadHandle,
    controller: &TuiSurfaceTaskControl,
    sender: &mpsc::Sender<TuiEvent>,
) -> io::Result<()> {
    follow_queue_operation_with_read(follow, owner, controller, sender, read_snapshot)
}

pub(crate) fn follow_queue_operation_with_read(
    mut follow: orca_runtime::runtime_host::QueueSurfaceFollow,
    owner: &orca_runtime::runtime_host::RuntimeThreadHandle,
    controller: &TuiSurfaceTaskControl,
    sender: &mpsc::Sender<TuiEvent>,
    final_snapshot: impl FnOnce(&RuntimeSurfaceThreadHandle) -> io::Result<SurfaceSnapshot>,
) -> io::Result<()> {
    struct Binding<'control>(&'control TuiSurfaceTaskControl, SurfaceOperationId);
    impl Drop for Binding<'_> {
        fn drop(&mut self) {
            self.0.unbind_followed_surface(&self.1);
        }
    }
    controller.bind_followed_surface(follow.client.clone(), follow.operation.clone());
    let _binding = Binding(controller, follow.operation.clone());
    let mut projection = TuiSurfaceProjection::from_surface_snapshot(&follow.baseline.snapshot);
    projection.focus_operation(follow.operation.clone());
    let mut delivery = OperationDeliveryGuard::for_reader(sender, &follow.operation, controller);
    while !controller.is_shutdown() {
        let Some(item) = follow.subscription.recv_timeout(Duration::from_millis(25)) else {
            if let Ok(failure) = follow.terminal_failure.try_recv() {
                let message = terminal_wait_failure_message(&failure);
                controller.note_follow_recovery(follow.operation.clone(), message);
                delivery.send(
                    TuiEvent::TerminalRecoveryNeeded(message.into()),
                    projection.cursor(),
                );
                break;
            }
            continue;
        };
        let batch = match item {
            SurfaceSubscriptionItem::Batch { batch } => batch,
            SurfaceSubscriptionItem::ProviderRetry {
                operation_id,
                retry,
            } => {
                if let Some(event) = projection.project_provider_retry(&operation_id, retry) {
                    let _ = sender.send(event);
                }
                continue;
            }
            SurfaceSubscriptionItem::Gap { required } => {
                let message = format!("typed TUI subscription gap requires {:?}", required.reason);
                delivery.error(message, &required.head);
                if owner
                    .interrupt_followed_operation(follow.operation.clone())
                    .is_err()
                {
                    delivery.failed(&required.head);
                    break;
                }
                let thread = owner.typed_surface();
                let receipt = with_snapshot_attachment(&thread, |attachment| {
                    let (_waiter, receipt) =
                        TerminalWaiterGuard::start(&attachment.client, &follow.operation);
                    while !controller.is_shutdown() {
                        match receipt.recv_timeout(Duration::from_millis(25)) {
                            Ok(result) => {
                                return result.map(Some).map_err(|error| {
                                    io::Error::other(format!("queued terminal read: {error:?}"))
                                });
                            }
                            Err(mpsc::RecvTimeoutError::Timeout) => continue,
                            Err(mpsc::RecvTimeoutError::Disconnected) => {
                                return Err(io::Error::other(
                                    "queued terminal reader disconnected",
                                ));
                            }
                        }
                    }
                    Ok(None)
                });
                let receipt = match receipt {
                    Ok(Some(receipt)) => receipt,
                    Ok(None) => break,
                    Err(_) => {
                        delivery.failed(&required.head);
                        break;
                    }
                };
                let terminal = match receipt {
                    WaitOperationTerminalResult::Terminal { value } => value,
                    failure @ (WaitOperationTerminalResult::TerminalCommitFailure { .. }
                    | WaitOperationTerminalResult::TerminalProjectionFailure {
                        ..
                    }) => {
                        let message = terminal_wait_failure_message(&failure);
                        controller.note_follow_recovery(follow.operation.clone(), message);
                        delivery.send(
                            TuiEvent::TerminalRecoveryNeeded(message.into()),
                            &required.head,
                        );
                        break;
                    }
                    _ => {
                        delivery.failed(&required.head);
                        break;
                    }
                };
                let mut terminal_usage = None;
                match final_snapshot(&thread).and_then(|snapshot| {
                    terminal_usage = snapshot
                        .operation_history
                        .iter()
                        .find_map(|operation| {
                            operation
                                .terminal
                                .as_ref()
                                .filter(|record| record.operation_id == follow.operation)
                        })
                        .map(|record| {
                            crate::surface_projection::operation_usage_event(&record.usage)
                        });
                    projection = TuiSurfaceProjection::from_surface_snapshot(&snapshot);
                    projection.focus_operation(follow.operation.clone());
                    projection
                        .hydrate_after_delivery_watermark(
                            &follow.operation,
                            &controller.surface_delivery_watermark(&follow.operation),
                        )
                        .map_err(|error| io::Error::other(format!("{error:?}")))
                }) {
                    Ok(events) => {
                        for event in events {
                            delivery.send(event, &terminal.cursor);
                        }
                        controller.remember_surface_delivery_watermark(
                            follow.operation.clone(),
                            projection.delivery_watermark(&follow.operation),
                        );
                    }
                    Err(error) => delivery.error(
                        format!("queued terminal snapshot reconciliation failed: {error}"),
                        &terminal.cursor,
                    ),
                }
                if let Some(event) = terminal_usage {
                    delivery.send(event, &terminal.cursor);
                }
                for event in operation_terminal_events(&terminal.terminal) {
                    delivery.send(event, &terminal.cursor);
                }
                controller.remember_surface_terminal_delivery(follow.operation);
                break;
            }
            SurfaceSubscriptionItem::Sealed { .. } => break,
        };
        let events = projection.project_typed_batch(&batch).map_err(|error| {
            io::Error::other(format!("queued operation projection failed: {error:?}"))
        })?;
        send_operation_requests(&batch, &follow.operation, controller, &mut delivery);
        let start = batch
            .events
            .as_slice()
            .iter()
            .find_map(|envelope| match &envelope.event {
                SurfaceEvent::Operation(OperationPatch::AgentLoopTurnStarted { turn })
                    if turn.fence.operation_id == follow.operation =>
                {
                    Some(&turn.turn_id)
                }
                _ => None,
            });
        let terminal = batch.events.as_slice().iter().any(|envelope| matches!(&envelope.event, SurfaceEvent::Operation(OperationPatch::Terminal { record }) if record.operation_id == follow.operation));
        let mut completed = None;
        for event in events {
            let event = match (&event, start) {
                (TuiEvent::TurnStarted { .. }, Some(id)) => TuiEvent::RuntimeTurnStarted {
                    turn_id: id.as_str().to_owned(),
                    wake: follow.wake,
                },
                _ => event,
            };
            if matches!(event, TuiEvent::SessionCompleted { .. }) {
                completed = Some(event);
            } else if !delivery.send(event, &batch.cursor_after) {
                return Ok(());
            }
        }
        if let Some(event) = completed
            && !delivery.send(event, &batch.cursor_after)
        {
            return Ok(());
        }
        controller.remember_surface_delivery_watermark(
            follow.operation.clone(),
            projection.delivery_watermark(&follow.operation),
        );
        if terminal {
            controller.remember_surface_terminal_delivery(follow.operation);
            break;
        }
        if projection.operation_is_runtime_backgrounded(&follow.operation) {
            spawn_background_presentation(
                &owner.surface(),
                follow.operation,
                controller,
                sender.clone(),
            )?;
            break;
        }
    }
    Ok(())
}

fn spawn_background_presentation(
    surface: &RuntimeSurfaceHandle,
    operation_id: SurfaceOperationId,
    controller: &TuiSurfaceTaskControl,
    event_tx: mpsc::Sender<TuiEvent>,
) -> io::Result<()> {
    let surface = surface.clone();
    let presentation_controller = controller.clone();
    controller.spawn_surface_presentation(
        operation_id.clone(),
        "orca-tui-background-presentation",
        move |cancellation| {
            if let Err(error) = monitor_background_presentation(
                &surface,
                &operation_id,
                &presentation_controller,
                &event_tx,
                &cancellation,
            ) {
                if !presentation_controller.is_shutdown() {
                    let _ = send_background_presentation_event(
                        &event_tx,
                        &presentation_controller,
                        &cancellation,
                        TuiEvent::Error(format!(
                            "typed TUI background presentation failed: {error}"
                        )),
                    );
                }
            }
        },
    )
}

fn monitor_background_presentation(
    surface: &RuntimeSurfaceHandle,
    operation_id: &SurfaceOperationId,
    controller: &TuiSurfaceTaskControl,
    event_tx: &mpsc::Sender<TuiEvent>,
    cancellation: &SurfacePresentationCancellation,
) -> io::Result<()> {
    let mut approval_notice_sent = false;
    let mut last_task = None;
    loop {
        if background_presentation_stopped(controller, cancellation) {
            return Ok(());
        }
        let attach_deadline = Instant::now() + Duration::from_secs(5);
        let attachment = loop {
            if background_presentation_stopped(controller, cancellation) {
                return Ok(());
            }
            match surface.attach_fresh(FreshAttachRequest {
                request_id: SurfaceRequestId::new(),
                role: SurfaceAttachmentRole::Tui,
                requested_capabilities: BTreeSet::from([SurfaceCapability::ReadSnapshot]),
                interaction_capabilities: BTreeSet::new(),
            }) {
                AttachResult::FreshAttached { attachment } => break attachment,
                AttachResult::Unavailable {
                    reason:
                        SurfaceUnavailableReason::CapacityExceeded
                        | SurfaceUnavailableReason::RuntimeUnavailable,
                } if Instant::now() < attach_deadline => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                AttachResult::ThreadClosed { .. } => return Ok(()),
                AttachResult::Denied { reason } => {
                    return Err(io::Error::other(format!(
                        "background presentation attachment denied: {reason:?}"
                    )));
                }
                AttachResult::Unavailable { reason } => {
                    return Err(io::Error::other(format!(
                        "background presentation attachment unavailable: {reason:?}"
                    )));
                }
                AttachResult::CursorAttached { .. }
                | AttachResult::SnapshotRequired { .. }
                | AttachResult::InvalidCursor { .. } => {
                    return Err(io::Error::other(
                        "background presentation fresh attachment returned an invalid result",
                    ));
                }
            }
        };
        let mut subscription = match surface.claim_subscription(&attachment.subscription) {
            Some(subscription) => subscription,
            None => {
                detach(surface, &attachment.client);
                return Err(io::Error::other(
                    "background presentation subscription unavailable",
                ));
            }
        };
        let mut projection =
            TuiSurfaceProjection::from_surface_snapshot(&attachment.baseline.snapshot);
        let baseline_projection =
            SurfaceProjectionState::from_surface_snapshot(&attachment.baseline.snapshot);
        if !send_background_presentation_event(
            event_tx,
            controller,
            cancellation,
            TuiEvent::SurfaceProjectionSynced(Box::new(baseline_projection)),
        ) {
            detach(surface, &attachment.client);
            return Ok(());
        }
        let snapshot_task = projection.background_task_summary_for_operation(operation_id);
        if last_task.as_ref() != Some(&snapshot_task) {
            if !publish_background_approval_notice(
                snapshot_task.clone(),
                controller,
                cancellation,
                event_tx,
                &mut approval_notice_sent,
            ) {
                detach(surface, &attachment.client);
                return Ok(());
            }
            last_task = Some(snapshot_task);
        }
        if snapshot_operation_is_terminal(&attachment.baseline.snapshot, operation_id) {
            detach(surface, &attachment.client);
            return Ok(());
        }

        let reattach = loop {
            if background_presentation_stopped(controller, cancellation) {
                break false;
            }
            let Some(item) = subscription.recv_timeout(Duration::from_millis(25)) else {
                continue;
            };
            match item {
                SurfaceSubscriptionItem::Batch { batch } => {
                    let terminal = batch.events.as_slice().iter().any(|envelope| {
                        matches!(
                            &envelope.event,
                            SurfaceEvent::Operation(OperationPatch::Terminal { record })
                                if &record.operation_id == operation_id
                        )
                    });
                    let projection_events =
                        projection.project_typed_batch(&batch).map_err(|error| {
                            io::Error::other(format!(
                                "background presentation projection failed: {error:?}"
                            ))
                        })?;
                    let projection_sync = projection_events
                        .into_iter()
                        .find(|event| matches!(event, TuiEvent::SurfaceProjectionSynced(_)));
                    let current_task =
                        projection.background_task_summary_for_operation(operation_id);
                    if let Some(event) = projection_sync
                        && !send_background_presentation_event(
                            event_tx,
                            controller,
                            cancellation,
                            event,
                        )
                    {
                        break false;
                    }
                    if last_task.as_ref() != Some(&current_task) {
                        if !publish_background_approval_notice(
                            current_task.clone(),
                            controller,
                            cancellation,
                            event_tx,
                            &mut approval_notice_sent,
                        ) {
                            break false;
                        }
                        last_task = Some(current_task);
                    }
                    if terminal {
                        break false;
                    }
                }
                SurfaceSubscriptionItem::ProviderRetry { .. } => {}
                SurfaceSubscriptionItem::Gap { .. } => break true,
                SurfaceSubscriptionItem::Sealed { .. } => break false,
            }
        };
        detach(surface, &attachment.client);
        if !reattach {
            return Ok(());
        }
    }
}

fn publish_background_approval_notice(
    task: Option<BackgroundTaskSummary>,
    controller: &TuiSurfaceTaskControl,
    cancellation: &SurfacePresentationCancellation,
    event_tx: &mpsc::Sender<TuiEvent>,
    approval_notice_sent: &mut bool,
) -> bool {
    if *approval_notice_sent {
        return true;
    }
    let Some(task) = task.filter(|task| {
        task.task_type == TaskType::MainSession
            && task.is_backgrounded
            && task.status == TaskStatus::ApprovalRequired
    }) else {
        return true;
    };
    *approval_notice_sent = true;
    send_background_presentation_event(
        event_tx,
        controller,
        cancellation,
        TuiEvent::BackgroundApprovalNeeded {
            call_id: task.pending_tool_call.map(|call| call.id),
            tool: task.tool,
        },
    )
}

fn send_background_presentation_event(
    event_tx: &mpsc::Sender<TuiEvent>,
    controller: &TuiSurfaceTaskControl,
    cancellation: &SurfacePresentationCancellation,
    mut event: TuiEvent,
) -> bool {
    loop {
        if background_presentation_stopped(controller, cancellation) {
            return false;
        }
        match event_tx.send_timeout(event, Duration::from_millis(25)) {
            Ok(()) => return true,
            Err(mpsc::SendTimeoutError::Timeout(returned)) => event = returned,
            Err(mpsc::SendTimeoutError::Disconnected(_)) => return false,
        }
    }
}

fn background_presentation_stopped(
    controller: &TuiSurfaceTaskControl,
    cancellation: &SurfacePresentationCancellation,
) -> bool {
    cancellation.is_cancelled() || controller.is_shutdown()
}

pub(crate) fn snapshot_operation_is_terminal(
    snapshot: &SurfaceSnapshot,
    operation_id: &SurfaceOperationId,
) -> bool {
    snapshot
        .foreground_operation
        .iter()
        .chain(snapshot.queued_operations.iter())
        .chain(snapshot.operation_history.iter())
        .any(|operation| {
            &operation.operation_id == operation_id
                && (operation.terminal.is_some()
                    || matches!(
                        operation.phase,
                        orca_runtime::surface::OperationPhase::Terminal
                    ))
        })
}

fn terminal_wait_failure_message(result: &WaitOperationTerminalResult) -> &'static str {
    match result {
        WaitOperationTerminalResult::Terminal { .. } => {
            "typed TUI terminal waiter returned terminal"
        }
        WaitOperationTerminalResult::TerminalCommitFailure { .. } => {
            "typed TUI terminal commit requires recovery"
        }
        WaitOperationTerminalResult::TerminalProjectionFailure { .. } => {
            "typed TUI terminal projection requires recovery"
        }
        WaitOperationTerminalResult::UnknownOperation { .. } => {
            "typed TUI terminal waiter lost operation"
        }
        WaitOperationTerminalResult::WrongThread { .. } => {
            "typed TUI terminal waiter used wrong thread"
        }
        WaitOperationTerminalResult::WaitCancelled { .. } => {
            "typed TUI terminal waiter was cancelled"
        }
    }
}

fn terminal_status(terminal: OperationTerminal) -> &'static str {
    match terminal {
        OperationTerminal::Succeeded { .. } => "success",
        OperationTerminal::Cancelled { .. } | OperationTerminal::Shutdown { .. } => "cancelled",
        OperationTerminal::BudgetExhausted { .. } => "budget_exhausted",
        OperationTerminal::NotAdmitted { .. } => "not_admitted",
        OperationTerminal::Failed { .. }
        | OperationTerminal::Panicked { .. }
        | OperationTerminal::JoinFailed { .. }
        | OperationTerminal::AbortedByRuntimeRestart { .. } => "failed",
        OperationTerminal::Blocked { .. } => "blocked",
    }
}

fn detach(surface: &RuntimeSurfaceHandle, client: &RuntimeSurfaceClientHandle) {
    let _ = surface.detach(
        client,
        orca_runtime::surface::DetachRequest {
            request_id: SurfaceRequestId::new(),
        },
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    const TEST_SURFACE_ACTIVATION_TIMEOUT: Duration = Duration::from_secs(10);
    const TEST_SURFACE_TERMINAL_TIMEOUT: Duration = Duration::from_secs(10);

    #[test]
    fn fix5_reader_releases_only_an_unclosed_owned_delivery_at_its_last_cursor() {
        let operation =
            SurfaceOperationId::try_from_bytes(*uuid::Uuid::now_v7().as_bytes()).unwrap();
        let start = crate::surface_projection::test_surface_cursor(2);
        let last = crate::surface_projection::test_surface_cursor(3);
        for (owned, closed, releases) in [(true, false, 1), (true, true, 0), (false, false, 0)] {
            let (sender, events) = mpsc::unbounded();
            let mut delivery = OperationDeliveryGuard::new(&sender, &operation, true);
            if owned {
                assert!(delivery.send(
                    TuiEvent::RuntimeTurnStarted {
                        turn_id: "p".into(),
                        wake: None,
                    },
                    &start
                ));
            }
            assert!(delivery.send(TuiEvent::MessageDelta("text".into()), &last));
            if closed {
                assert!(delivery.send(
                    TuiEvent::SessionCompleted {
                        status: "success".into()
                    },
                    &last
                ));
            }
            drop(delivery);
            let mut seen = 0;
            for event in events.try_iter() {
                if let TuiEvent::SurfaceDelivery(item) = event
                    && matches!(item.1, TuiEvent::OperationReleased)
                {
                    assert_eq!(item.0, last);
                    assert_eq!(item.2.as_ref(), Some(&operation));
                    seen += 1;
                }
            }
            assert_eq!(seen, releases);
        }
    }

    fn assert_surface_active(controller: &TuiSurfaceTaskControl, context: &str) {
        assert!(
            controller.wait_for_surface_active(TEST_SURFACE_ACTIVATION_TIMEOUT),
            "{context}"
        );
    }

    fn assert_surface_inactive(controller: &TuiSurfaceTaskControl, context: &str) {
        assert!(
            controller.wait_for_surface_inactive(TEST_SURFACE_TERMINAL_TIMEOUT),
            "{context}"
        );
    }

    #[test]
    fn task_transcript_surface_errors_remain_typed_and_path_free() {
        let result =
            TaskTranscriptResult::from_surface(orca_runtime::surface::SurfaceReadResult::Stale {
                request_id: SurfaceRequestId::new(),
                error: orca_runtime::surface::SurfaceReadError {
                    class: orca_runtime::surface::SurfaceReadErrorClass::Stale,
                    code: orca_runtime::surface::SurfaceReadErrorCode::StaleRevision,
                    message: DisplayText::new("task transcript revision is stale"),
                    current_revision: None,
                },
            });
        assert!(matches!(
            result,
            TaskTranscriptResult::Stale(error)
                if error.code == orca_runtime::surface::SurfaceReadErrorCode::StaleRevision
                    && error.message == "task transcript revision is stale"
                    && error.current_revision.is_none()
        ));
    }

    #[test]
    fn invalid_task_transcript_input_does_not_fall_back_to_filesystem() {
        let result = TaskTranscriptResult::invalid("invalid task transcript task id");
        assert!(matches!(
            result,
            TaskTranscriptResult::Invalid(error)
                if error.code == orca_runtime::surface::SurfaceReadErrorCode::InvalidRequest
        ));
    }

    #[test]
    fn goal_projection_cursor_requires_committed_identity_and_sequence() {
        let committed = crate::surface_projection::test_surface_cursor(2);
        let equal = committed.clone();
        let newer = crate::surface_projection::test_surface_cursor(3);
        let older = crate::surface_projection::test_surface_cursor(1);
        assert!(goal_projection_cursor_covers_commit(&equal, &committed));
        assert!(goal_projection_cursor_covers_commit(&newer, &committed));
        assert!(!goal_projection_cursor_covers_commit(&older, &committed));

        let mut different_thread = newer.clone();
        let mut thread_bytes = [3; 16];
        thread_bytes[6] = 0x73;
        thread_bytes[8] = 0x83;
        different_thread.thread_id =
            orca_runtime::surface::SurfaceThreadId::try_from_bytes(thread_bytes)
                .expect("different test thread id");
        assert!(!goal_projection_cursor_covers_commit(
            &different_thread,
            &committed
        ));

        let mut different_incarnation = newer;
        let mut incarnation_bytes = [4; 16];
        incarnation_bytes[6] = 0x74;
        incarnation_bytes[8] = 0x84;
        different_incarnation.incarnation =
            orca_runtime::surface::SurfaceIncarnation::try_from_bytes(incarnation_bytes)
                .expect("different test surface incarnation");
        assert!(!goal_projection_cursor_covers_commit(
            &different_incarnation,
            &committed
        ));
    }

    #[test]
    fn background_presentation_shutdown_does_not_deadlock_on_a_full_tui_mailbox() {
        let controller = TuiSurfaceTaskControl::new();
        let monitor_controller = controller.clone();
        let (event_tx, _event_rx) = mpsc::bounded(1);
        event_tx
            .send(TuiEvent::Notice("fill TUI mailbox".to_string()))
            .expect("fill TUI mailbox");
        let mut operation_bytes = [31; 16];
        operation_bytes[6] = 0x7f;
        operation_bytes[8] = 0x9f;
        let operation_id =
            SurfaceOperationId::try_from_bytes(operation_bytes).expect("operation id");
        let (started_tx, started_rx) = std::sync::mpsc::sync_channel(1);
        let exited = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let monitor_exited = std::sync::Arc::clone(&exited);
        controller
            .spawn_surface_presentation(
                operation_id,
                "full-mailbox-presentation",
                move |cancellation| {
                    started_tx.send(()).expect("monitor started");
                    assert!(!send_background_presentation_event(
                        &event_tx,
                        &monitor_controller,
                        &cancellation,
                        TuiEvent::Notice("blocked presentation".to_string()),
                    ));
                    monitor_exited.store(true, std::sync::atomic::Ordering::Release);
                },
            )
            .expect("spawn monitor");
        started_rx
            .recv_timeout(Duration::from_secs(1))
            .expect("monitor entered send loop");

        controller.shutdown();

        assert!(exited.load(std::sync::atomic::Ordering::Acquire));
    }

    #[test]
    fn workflow_args_preserve_json_scalar_types() {
        let args = parse_workflow_args(Some(
            r#"{"label":"alpha","count":2,"enabled":true,"empty":null}"#,
        ))
        .expect("typed workflow args");
        let decoded = args
            .into_iter()
            .map(|(name, value)| {
                (
                    name.as_str().to_string(),
                    serde_json::from_str::<serde_json::Value>(value.as_str())
                        .expect("canonical JSON value"),
                )
            })
            .collect::<std::collections::BTreeMap<_, _>>();

        assert_eq!(decoded["label"], serde_json::json!("alpha"));
        assert_eq!(decoded["count"], serde_json::json!(2));
        assert_eq!(decoded["enabled"], serde_json::json!(true));
        assert_eq!(decoded["empty"], serde_json::Value::Null);
    }

    #[test]
    fn workflow_key_value_args_keep_strings_and_parse_json_literals() {
        let args = parse_workflow_args(Some("label=alpha count=2 enabled=true empty=null"))
            .expect("key value workflow args");
        let encoded = args
            .into_iter()
            .map(|(name, value)| (name.as_str().to_string(), value.as_str().to_string()))
            .collect::<std::collections::BTreeMap<_, _>>();

        assert_eq!(encoded["label"], r#""alpha""#);
        assert_eq!(encoded["count"], "2");
        assert_eq!(encoded["enabled"], "true");
        assert_eq!(encoded["empty"], "null");
    }

    #[test]
    fn manual_compaction_failed_terminal_is_not_reported_as_success() {
        let error = match manual_compaction_terminal_outcome(TuiHostedOperationOutcome::Turn {
            status: "failed".to_string(),
        }) {
            Ok(_) => panic!("failed manual compaction must surface to the TUI action"),
            Err(error) => error,
        };
        assert!(error.to_string().contains("status failed"));
        assert!(matches!(
            manual_compaction_terminal_outcome(TuiHostedOperationOutcome::Turn {
                status: "cancelled".to_string(),
            })
            .expect("cancelled manual compaction remains a settled user outcome"),
            TuiHostedOperationOutcome::ManualCompaction
        ));
    }
    use orca_core::cancel::CancelToken;
    use orca_core::config::HistoryMode;
    use orca_core::event_schema::{EventFactory, RunStatus};
    use orca_mcp::{McpElicitationMode, McpElicitationRequest, McpElicitationResponse};
    use orca_runtime::runtime_host::{
        GenerationContext, RuntimeHost, RuntimeThreadHandle, ThreadOperationExecutor,
        ThreadOperationOutcome,
    };
    use orca_runtime::thread::RuntimeThread;
    use std::sync::Arc;
    use std::time::Instant;

    use crate::protocol::TuiTaskLifecycle;

    fn run_through_dispatch(
        thread: &RuntimeThreadHandle,
        request: HostedTurnRequest,
        config: RunConfig,
        controller: &TuiSurfaceTaskControl,
        event_tx: &mpsc::Sender<TuiEvent>,
    ) -> io::Result<TuiHostedOperationOutcome> {
        let typed_thread = thread.typed_surface();
        run(&typed_thread, request, config, controller, event_tx)
    }

    struct TuiMcpInteractionExecutor {
        response_tx: std::sync::mpsc::SyncSender<McpElicitationResponse>,
    }

    impl ThreadOperationExecutor for TuiMcpInteractionExecutor {
        fn run_turn(
            &self,
            thread: &mut RuntimeThread,
            _request: &HostedTurnRequest,
            generation: &GenerationContext,
            _events: &mut EventFactory,
            _writer: &mut (dyn io::Write + Send),
            _cancel: &CancelToken,
        ) -> io::Result<ThreadOperationOutcome> {
            let response = generation
                .mcp_elicitation_handler()
                .expect("runtime installs a typed MCP elicitation broker")
                .handle_elicitation(McpElicitationRequest {
                    server_name: "docs".to_string(),
                    id: "tui-matrix-mcp".to_string(),
                    mode: McpElicitationMode::Url,
                    message: "Authorize TUI matrix?".to_string(),
                    url: Some("https://example.test/tui-matrix".to_string()),
                    requested_schema: None,
                })
                .map_err(io::Error::other)?;
            self.response_tx
                .send(response)
                .expect("report typed TUI MCP response");
            thread.lifecycle_mut().finish_task(RunStatus::Success);
            Ok(RunStatus::Success.into())
        }
    }

    #[test]
    fn typed_ordinary_turn_projects_terminal_and_assistant_output() {
        let _guard = crate::test_support::lock_process_env();
        let home = tempfile::tempdir().unwrap();
        let previous = std::env::var_os("ORCA_HOME");
        unsafe { std::env::set_var("ORCA_HOME", home.path()) };
        let mut config = crate::test_support::test_run_config();
        config.cwd = Some(home.path().to_path_buf());
        config.history_mode = HistoryMode::Record;
        let host = RuntimeHost::start().expect("runtime host");
        let thread = host
            .start_thread(config.clone(), "typed TUI turn")
            .expect("runtime thread");
        let controller = TuiSurfaceTaskControl::isolated_for_test();
        let (event_tx, event_rx) = mpsc::unbounded();

        let outcome = run_through_dispatch(
            &thread,
            HostedTurnRequest::new("hello from typed TUI"),
            config,
            &controller,
            &event_tx,
        )
        .expect("typed operation");
        let events = event_rx.try_iter().collect::<Vec<_>>();

        assert!(matches!(
            outcome,
            TuiHostedOperationOutcome::Turn { status } if status == "success"
        ));
        assert!(events.iter().any(|event| matches!(
            event,
            TuiEvent::MessageDelta(_) | TuiEvent::AssistantResponseCompleted(_, _)
        )));
        assert!(events.iter().any(|event| matches!(
            event,
            TuiEvent::TurnStarted {
                task: Some(TuiTaskLifecycle { status, .. }),
                ..
            } if status == "running"
        )));
        assert!(events.iter().any(
            |event| matches!(event, TuiEvent::SessionCompleted { status } if status == "success")
        ));
        let projection = events
            .iter()
            .rev()
            .find_map(|event| match event {
                TuiEvent::SurfaceProjectionSynced(projection) => Some(projection.as_ref()),
                _ => None,
            })
            .expect("typed projection must finish each batch with a reducer snapshot");
        assert_eq!(projection.title, "typed TUI turn");
        assert!(projection.usage_revision > 0);
        assert!(projection.foreground_operation_id.is_none());
        assert!(controller.current_id().is_none());
        assert!(!controller.has_surface_active());

        thread.shutdown().expect("thread shutdown");
        host.shutdown().expect("host shutdown");
        match previous {
            Some(previous) => unsafe { std::env::set_var("ORCA_HOME", previous) },
            None => unsafe { std::env::remove_var("ORCA_HOME") },
        }
    }

    #[test]
    fn typed_tui_four_interaction_matrix_projects_and_commits_typed_responses() {
        for kind in [
            SurfaceInteractionKind::ToolApproval,
            SurfaceInteractionKind::PermissionRequest,
            SurfaceInteractionKind::UserInput,
            SurfaceInteractionKind::McpElicitation,
        ] {
            let _guard = crate::test_support::lock_process_env();
            let home = tempfile::tempdir().unwrap();
            let previous = std::env::var_os("ORCA_HOME");
            unsafe { std::env::set_var("ORCA_HOME", home.path()) };
            let mut config = crate::test_support::test_run_config();
            config.cwd = Some(home.path().to_path_buf());
            config.history_mode = HistoryMode::Record;
            let (host, mcp_response_rx) = if kind == SurfaceInteractionKind::McpElicitation {
                let (response_tx, response_rx) = std::sync::mpsc::sync_channel(1);
                (
                    RuntimeHost::start_with_executor(Arc::new(TuiMcpInteractionExecutor {
                        response_tx,
                    }))
                    .expect("runtime host"),
                    Some(response_rx),
                )
            } else {
                (RuntimeHost::start().expect("runtime host"), None)
            };
            let thread = host
                .start_thread(config.clone(), &format!("typed TUI matrix {kind:?}"))
                .expect("runtime thread");
            let controller = TuiSurfaceTaskControl::isolated_for_test();
            let (event_tx, event_rx) = mpsc::unbounded();
            let worker_controller = controller.clone();
            let worker_thread = thread.clone();
            let worker_config = config.clone();
            let worker_event_tx = event_tx.clone();
            let (worker_result_tx, worker_result_rx) = std::sync::mpsc::sync_channel(1);
            let prompt = match kind {
                SurfaceInteractionKind::ToolApproval => "bash printf tui-matrix-approval",
                SurfaceInteractionKind::PermissionRequest => {
                    "request_network_permissions_then_done example.com"
                }
                SurfaceInteractionKind::UserInput => "ask continue?",
                SurfaceInteractionKind::McpElicitation => "elicit through TUI matrix",
                SurfaceInteractionKind::BackgroundApproval => unreachable!(),
            };
            let worker = std::thread::spawn(move || {
                let result = run_through_dispatch(
                    &worker_thread,
                    HostedTurnRequest::new(prompt),
                    worker_config,
                    &worker_controller,
                    &worker_event_tx,
                );
                worker_result_tx
                    .send(result)
                    .expect("report bounded TUI matrix worker result");
            });
            let (key, response) = loop {
                let event = event_rx
                    .recv_timeout(Duration::from_secs(10))
                    .unwrap_or_else(|error| {
                        panic!("missing TUI matrix event for {kind:?}: {error}")
                    });
                match (kind, event) {
                    (
                        SurfaceInteractionKind::ToolApproval,
                        TuiEvent::ApprovalNeeded { key, .. },
                    ) => break (key, crate::protocol::TuiInteractionResponse::Approval(true)),
                    (
                        SurfaceInteractionKind::PermissionRequest,
                        TuiEvent::PermissionApprovalNeeded { key, .. },
                    ) => {
                        break (
                            key,
                            crate::protocol::TuiInteractionResponse::Permission(
                                crate::protocol::TuiPermissionDecision::AllowOnce,
                            ),
                        );
                    }
                    (
                        SurfaceInteractionKind::UserInput,
                        TuiEvent::UserInputRequested { key, .. },
                    ) => {
                        break (
                            key,
                            crate::protocol::TuiInteractionResponse::UserInput("yes".to_string()),
                        );
                    }
                    (
                        SurfaceInteractionKind::McpElicitation,
                        TuiEvent::McpElicitationRequested { key, mode, .. },
                    ) => {
                        assert_eq!(mode, crate::protocol::TuiMcpElicitationMode::Url);
                        break (
                            key,
                            crate::protocol::TuiInteractionResponse::McpElicitation {
                                accepted: false,
                                content_json: None,
                            },
                        );
                    }
                    _ => {}
                }
            };
            assert_eq!(response.kind(), key.kind);
            assert!(
                controller
                    .respond_surface_interaction(&key, &response)
                    .unwrap_or_else(|error| panic!(
                        "TUI matrix response failed for {kind:?}: {error}"
                    ))
            );
            if let Some(response_rx) = mcp_response_rx {
                assert_eq!(
                    response_rx.recv_timeout(Duration::from_secs(10)).unwrap(),
                    McpElicitationResponse::Decline
                );
            }
            match host.shutdown() {
                Ok(()) | Err(orca_runtime::runtime_host::RuntimeHostError::ThreadUnavailable) => {}
                Err(error) => panic!("TUI matrix shutdown failed for {kind:?}: {error}"),
            }
            let worker_result = worker_result_rx
                .recv_timeout(Duration::from_secs(10))
                .unwrap_or_else(|error| {
                    panic!("TUI matrix worker did not settle for {kind:?}: {error}")
                })
                .unwrap_or_else(|error| panic!("TUI matrix worker failed for {kind:?}: {error}"));
            let status = match worker_result {
                TuiHostedOperationOutcome::Turn { status } => status,
                TuiHostedOperationOutcome::ManualCompaction => {
                    panic!("TUI matrix worker returned manual compaction for {kind:?}")
                }
            };
            assert!(
                matches!(
                    status.as_str(),
                    "success" | "cancelled" | "budget_exhausted" | "not_admitted" | "failed"
                ),
                "unexpected TUI matrix worker status for {kind:?}: {status}"
            );
            worker
                .join()
                .unwrap_or_else(|_| panic!("TUI matrix worker panicked for {kind:?}"));
            match previous {
                Some(previous) => unsafe { std::env::set_var("ORCA_HOME", previous) },
                None => unsafe { std::env::remove_var("ORCA_HOME") },
            }
        }
    }

    #[test]
    fn typed_manual_compaction_projects_durable_lifecycle() {
        let _guard = crate::test_support::lock_process_env();
        let home = tempfile::tempdir().unwrap();
        let previous = std::env::var_os("ORCA_HOME");
        unsafe { std::env::set_var("ORCA_HOME", home.path()) };
        let mut config = crate::test_support::test_run_config();
        config.cwd = Some(home.path().to_path_buf());
        config.history_mode = HistoryMode::Record;
        let host = RuntimeHost::start().expect("runtime host");
        let thread = host
            .start_thread(config, "typed TUI manual compaction")
            .expect("runtime thread");
        let controller = TuiSurfaceTaskControl::isolated_for_test();
        let (event_tx, event_rx) = mpsc::unbounded();

        let outcome = manual_compact(&thread.typed_surface(), &controller, &event_tx)
            .expect("typed manual compaction");
        let events = event_rx.try_iter().collect::<Vec<_>>();
        let started = events
            .iter()
            .position(|event| matches!(event, TuiEvent::CompactionStarted))
            .expect("compaction started");
        let completed = events
            .iter()
            .position(|event| matches!(event, TuiEvent::Compacted { .. }))
            .expect("compaction completed");
        let projection = events
            .iter()
            .rposition(|event| matches!(event, TuiEvent::SurfaceProjectionSynced(_)))
            .expect("compaction projection snapshot");
        let terminal = events
            .iter()
            .position(
                |event| matches!(event, TuiEvent::SessionCompleted { status } if status == "success"),
            )
            .expect("compaction terminal");

        assert!(matches!(
            outcome,
            TuiHostedOperationOutcome::ManualCompaction
        ));
        assert!(started < projection);
        assert!(projection < completed);
        assert!(completed < terminal);
        assert!(controller.current_id().is_none());
        assert!(!controller.has_surface_active());

        thread.shutdown().expect("thread shutdown");
        host.shutdown().expect("host shutdown");
        match previous {
            Some(previous) => unsafe { std::env::set_var("ORCA_HOME", previous) },
            None => unsafe { std::env::remove_var("ORCA_HOME") },
        }
    }

    #[test]
    fn typed_ordinary_turn_interrupt_uses_surface_cancel() {
        let _guard = crate::test_support::lock_process_env();
        let home = tempfile::tempdir().unwrap();
        let previous = std::env::var_os("ORCA_HOME");
        unsafe { std::env::set_var("ORCA_HOME", home.path()) };
        let mut config = crate::test_support::test_run_config();
        config.cwd = Some(home.path().to_path_buf());
        config.history_mode = HistoryMode::Record;
        let host = RuntimeHost::start().expect("runtime host");
        let thread = host
            .start_thread(config.clone(), "typed TUI cancellation")
            .expect("runtime thread");
        let controller = TuiSurfaceTaskControl::isolated_for_test();
        let (event_tx, _event_rx) = mpsc::unbounded();
        let (result_tx, result_rx) = mpsc::bounded(1);
        let run_thread = thread.clone();
        let run_controller = controller.clone();
        let run_config = config;
        let worker = std::thread::spawn(move || {
            let result = run_through_dispatch(
                &run_thread,
                HostedTurnRequest::new("mock_stream_delay_ms 5000"),
                run_config,
                &run_controller,
                &event_tx,
            );
            let _ = result_tx.send(result);
        });
        assert_surface_active(
            &controller,
            "typed cancellation must install the TUI controller",
        );

        let _ = controller.interrupt_current();
        assert_surface_inactive(
            &controller,
            "typed cancellation must reach a terminal controller state",
        );
        worker.join().expect("typed TUI worker");
        let outcome = result_rx
            .recv()
            .expect("typed cancellation terminal")
            .expect("typed cancellation outcome");

        assert!(matches!(
            outcome,
            TuiHostedOperationOutcome::Turn { status } if status == "cancelled"
        ));
        assert!(!controller.has_surface_active());

        thread.shutdown().expect("thread shutdown");
        host.shutdown().expect("host shutdown");
        match previous {
            Some(previous) => unsafe { std::env::set_var("ORCA_HOME", previous) },
            None => unsafe { std::env::remove_var("ORCA_HOME") },
        }
    }

    #[test]
    fn typed_ordinary_turn_backgrounds_only_after_durable_surface_handoff() {
        let _guard = crate::test_support::lock_process_env();
        let home = tempfile::tempdir().unwrap();
        let previous = std::env::var_os("ORCA_HOME");
        unsafe { std::env::set_var("ORCA_HOME", home.path()) };
        let mut config = crate::test_support::test_run_config();
        config.cwd = Some(home.path().to_path_buf());
        config.history_mode = HistoryMode::Record;
        let host = RuntimeHost::start().expect("runtime host");
        let thread = host
            .start_thread(config.clone(), "typed TUI background handoff")
            .expect("runtime thread");
        let controller = TuiSurfaceTaskControl::isolated_for_test();
        let (event_tx, event_rx) = mpsc::unbounded();
        let (result_tx, result_rx) = mpsc::bounded(1);
        let run_thread = thread.clone();
        let run_controller = controller.clone();
        let next_config = config.clone();
        let worker = std::thread::spawn(move || {
            let result = run_through_dispatch(
                &run_thread,
                HostedTurnRequest::new("mock_stream_delay_ms 1000")
                    .with_task_description("typed background turn"),
                config,
                &run_controller,
                &event_tx,
            );
            let _ = result_tx.send(result);
        });
        assert_surface_active(
            &controller,
            "typed background turn must install the TUI controller",
        );
        let first_delta_deadline = Instant::now() + Duration::from_secs(2);
        loop {
            if event_rx.try_iter().any(|event| {
                matches!(
                    event,
                    TuiEvent::MessageDelta(ref text) if text == "Mock slow stream started."
                )
            }) {
                break;
            }
            assert!(
                Instant::now() < first_delta_deadline,
                "first provider delta must be displayed before backgrounding"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(controller.request_background_current());

        let outcome = result_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("typed background handoff")
            .expect("typed background outcome");
        worker.join().expect("typed TUI worker");
        assert!(matches!(
            outcome,
            TuiHostedOperationOutcome::Turn { status } if status == "backgrounded"
        ));
        assert!(!controller.has_surface_active());

        let snapshot = read_snapshot(&thread.typed_surface()).expect("typed snapshot");
        assert_eq!(snapshot.background_operations.len(), 1);
        let background = &snapshot.background_operations[0];
        let background_operation_id = background.operation_id.clone();
        assert!(
            !controller
                .surface_delivery_watermark(&background_operation_id)
                .is_empty(),
            "background detach must retain the exact displayed stream offsets"
        );
        let task_id = background
            .task_id
            .as_ref()
            .expect("background handoff owns a task")
            .clone();
        let task = snapshot
            .tasks
            .iter()
            .find(|task| task.task_id == task_id)
            .expect("background task is durable");
        assert_eq!(
            task.task_type,
            orca_runtime::surface::SurfaceTaskType::MainSession
        );
        assert!(task.backgrounded);
        assert!(
            task.background_fence.as_ref() == Some(&background.fence),
            "task and operation must share the exact background owner"
        );

        let (next_event_tx, _next_event_rx) = mpsc::unbounded();
        let next_outcome = run_through_dispatch(
            &thread,
            HostedTurnRequest::new("mock_stream_delay_ms 1500"),
            next_config,
            &controller,
            &next_event_tx,
        )
        .expect("next typed foreground turn");
        assert!(matches!(
            next_outcome,
            TuiHostedOperationOutcome::Turn { status } if status == "success"
        ));
        let background_monitor_events = event_rx.try_iter().collect::<Vec<_>>();
        assert!(
            background_monitor_events.iter().all(|event| matches!(
                event,
                TuiEvent::Notice(_)
                    | TuiEvent::BackgroundApprovalNeeded { .. }
                    | TuiEvent::SurfaceProjectionSynced(_)
            )),
            "background observer must not project a later foreground operation: \
             {background_monitor_events:?}"
        );

        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            let snapshot = read_snapshot(&thread.typed_surface()).expect("terminal snapshot");
            let task_completed = snapshot.tasks.iter().any(|task| {
                task.task_id == task_id
                    && task.status == orca_runtime::surface::SurfaceTaskStatus::Completed
            });
            let operation_terminal = snapshot.operation_history.iter().any(|operation| {
                operation.operation_id == background_operation_id && operation.terminal.is_some()
            });
            if task_completed && operation_terminal {
                assert!(
                    snapshot
                        .background_operations
                        .iter()
                        .all(|operation| operation.operation_id != background_operation_id)
                );
                break;
            }
            assert!(
                Instant::now() < deadline,
                "background provider must durably terminalize"
            );
            std::thread::sleep(Duration::from_millis(20));
        }

        thread.shutdown().expect("thread shutdown");
        host.shutdown().expect("host shutdown");
        match previous {
            Some(previous) => unsafe { std::env::set_var("ORCA_HOME", previous) },
            None => unsafe { std::env::remove_var("ORCA_HOME") },
        }
    }

    #[test]
    fn sessionless_foreground_requires_runtime_surface() {
        let _guard = crate::test_support::lock_process_env();
        let home = tempfile::tempdir().unwrap();
        let mut config = crate::test_support::test_run_config();
        config.cwd = Some(home.path().to_path_buf());
        config.history_mode = HistoryMode::Disabled;
        let host = RuntimeHost::start().expect("runtime host");
        let thread = host
            .start_thread(config, "sessionless foreground")
            .expect("runtime thread");
        let registry = thread.task_registry();
        let task = registry.create_main_session("legacy background task".to_string());
        registry.mark_running(&task.id).expect("task running");
        registry
            .mark_backgrounded(&task.id)
            .expect("task backgrounded");
        let controller = TuiSurfaceTaskControl::isolated_for_test();
        let (event_tx, _event_rx) = mpsc::unbounded();

        let error = foreground_task(&thread.typed_surface(), &task.id, &controller, &event_tx)
            .expect_err("sessionless task must not bypass the typed surface");
        assert!(error.contains("attachment unavailable"), "{error}");

        thread.shutdown().expect("thread shutdown");
        host.shutdown().expect("host shutdown");
    }

    #[test]
    fn foreground_after_background_before_first_delta_hydrates_typed_output_and_terminal() {
        let _guard = crate::test_support::lock_process_env();
        let home = tempfile::tempdir().unwrap();
        let previous = std::env::var_os("ORCA_HOME");
        unsafe { std::env::set_var("ORCA_HOME", home.path()) };
        let mut config = crate::test_support::test_run_config();
        config.cwd = Some(home.path().to_path_buf());
        config.history_mode = HistoryMode::Record;
        let host = RuntimeHost::start().expect("runtime host");
        let thread = host
            .start_thread(config.clone(), "foreground completed background output")
            .expect("runtime thread");
        let controller = TuiSurfaceTaskControl::isolated_for_test();
        let (event_tx, event_rx) = mpsc::unbounded();
        let (result_tx, result_rx) = mpsc::bounded(1);
        let run_thread = thread.clone();
        let run_controller = controller.clone();
        let worker = std::thread::spawn(move || {
            let result = run_through_dispatch(
                &run_thread,
                HostedTurnRequest::new("mock_stream_delay_ms 250")
                    .with_task_description("completed background output"),
                config,
                &run_controller,
                &event_tx,
            );
            let _ = result_tx.send(result);
        });
        let turn_started_deadline = Instant::now() + Duration::from_secs(2);
        loop {
            if event_rx
                .try_iter()
                .any(|event| matches!(event, TuiEvent::TurnStarted { .. }))
            {
                break;
            }
            assert!(
                Instant::now() < turn_started_deadline,
                "turn must start before backgrounding"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(controller.request_background_current());
        let backgrounded = result_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("background handoff")
            .expect("background outcome");
        worker.join().expect("background worker");
        assert!(matches!(
            backgrounded,
            TuiHostedOperationOutcome::Turn { status } if status == "backgrounded"
        ));
        let background_snapshot =
            read_snapshot(&thread.typed_surface()).expect("background snapshot");
        let background = background_snapshot
            .background_operations
            .first()
            .expect("background operation");
        let operation_id = background.operation_id.clone();
        let task_id = background
            .task_id
            .as_ref()
            .expect("background task")
            .as_str()
            .to_string();

        let terminal_deadline = Instant::now() + Duration::from_secs(3);
        loop {
            let snapshot = read_snapshot(&thread.typed_surface()).expect("terminal snapshot");
            if snapshot.operation_history.iter().any(|operation| {
                operation.operation_id == operation_id && operation.terminal.is_some()
            }) {
                break;
            }
            assert!(
                Instant::now() < terminal_deadline,
                "background provider must terminalize before foreground attach"
            );
            std::thread::sleep(Duration::from_millis(10));
        }

        let (foreground_tx, foreground_rx) = mpsc::unbounded();
        foreground_task(
            &thread.typed_surface(),
            &task_id,
            &controller,
            &foreground_tx,
        )
        .expect("terminal foreground attach");
        let foreground_events = foreground_rx.try_iter().collect::<Vec<_>>();
        assert!(foreground_events.iter().any(|event| {
            matches!(
                event,
                TuiEvent::MessageDelta(text)
                    if text.contains("Mock slow stream completed.")
            )
        }));
        assert!(foreground_events.iter().any(|event| {
            matches!(event, TuiEvent::SessionCompleted { status } if status == "success")
        }));
        assert!(
            !controller
                .surface_delivery_watermark(&operation_id)
                .is_empty()
        );
        let restarted_controller = TuiSurfaceTaskControl::isolated_for_test();
        let (restart_tx, restart_rx) = mpsc::unbounded();
        foreground_task(
            &thread.typed_surface(),
            &task_id,
            &restarted_controller,
            &restart_tx,
        )
        .expect("restart-local terminal attach hydrates typed output");
        let restart_events = restart_rx.try_iter().collect::<Vec<_>>();
        assert!(restart_events.iter().any(|event| {
            matches!(
                event,
                TuiEvent::MessageDelta(text)
                    if text.contains("Mock slow stream completed.")
            )
        }));
        assert!(restart_events.iter().any(|event| {
            matches!(event, TuiEvent::SessionCompleted { status } if status == "success")
        }));

        let (duplicate_tx, duplicate_rx) = mpsc::unbounded();
        let duplicate = foreground_task(
            &thread.typed_surface(),
            &task_id,
            &restarted_controller,
            &duplicate_tx,
        )
        .expect_err("same controller rejects a duplicate terminal delivery");
        assert!(duplicate.contains("already delivered"));
        assert!(duplicate_rx.try_recv().is_err());

        thread.shutdown().expect("thread shutdown");
        host.shutdown().expect("host shutdown");
        match previous {
            Some(previous) => unsafe { std::env::set_var("ORCA_HOME", previous) },
            None => unsafe { std::env::remove_var("ORCA_HOME") },
        }
    }

    #[test]
    fn foregrounded_provider_can_be_backgrounded_again_without_changing_execution_owner() {
        let _guard = crate::test_support::lock_process_env();
        let home = tempfile::tempdir().unwrap();
        let previous = std::env::var_os("ORCA_HOME");
        unsafe { std::env::set_var("ORCA_HOME", home.path()) };
        let mut config = crate::test_support::test_run_config();
        config.cwd = Some(home.path().to_path_buf());
        config.history_mode = HistoryMode::Record;
        let host = RuntimeHost::start().expect("runtime host");
        let thread = host
            .start_thread(config.clone(), "foreground and re-background")
            .expect("runtime thread");
        let controller = TuiSurfaceTaskControl::isolated_for_test();
        let (event_tx, event_rx) = mpsc::unbounded();
        let (result_tx, result_rx) = mpsc::bounded(1);
        let run_thread = thread.clone();
        let run_controller = controller.clone();
        let worker = std::thread::spawn(move || {
            let result = run_through_dispatch(
                &run_thread,
                HostedTurnRequest::new("mock_stream_delay_ms 3000")
                    .with_task_description("re-background provider"),
                config,
                &run_controller,
                &event_tx,
            );
            let _ = result_tx.send(result);
        });
        let first_delta_deadline = Instant::now() + Duration::from_secs(2);
        loop {
            if event_rx.try_iter().any(|event| {
                matches!(
                    event,
                    TuiEvent::MessageDelta(ref text) if text == "Mock slow stream started."
                )
            }) {
                break;
            }
            assert!(
                Instant::now() < first_delta_deadline,
                "first delta must be displayed before backgrounding"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(controller.request_background_current());
        let backgrounded = result_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("first background handoff")
            .expect("first background outcome");
        worker.join().expect("first background worker");
        assert!(matches!(
            backgrounded,
            TuiHostedOperationOutcome::Turn { status } if status == "backgrounded"
        ));
        let snapshot = read_snapshot(&thread.typed_surface()).expect("background snapshot");
        let task_id = snapshot.background_operations[0]
            .task_id
            .as_ref()
            .expect("provider task")
            .as_str()
            .to_string();
        let surface = thread.typed_surface().surface();
        let direct_foreground = match surface.attach_fresh(FreshAttachRequest {
            request_id: SurfaceRequestId::new(),
            role: SurfaceAttachmentRole::Tui,
            requested_capabilities: BTreeSet::from([
                SurfaceCapability::ReadSnapshot,
                SurfaceCapability::ManageTask,
                SurfaceCapability::ControlBoundOperation,
            ]),
            interaction_capabilities: BTreeSet::new(),
        }) {
            AttachResult::FreshAttached { attachment } => attachment,
            _ => panic!("direct foreground attachment failed"),
        };
        let task = direct_foreground
            .baseline
            .snapshot
            .tasks
            .iter()
            .find(|task| task.task_id.as_str() == task_id)
            .expect("direct foreground task");
        assert!(matches!(
            direct_foreground.client.task_control(
                SurfaceRequestId::new(),
                TaskControlAction::Foreground {
                    fence: SurfaceTaskFence {
                        task_id: task.task_id.clone(),
                        task_revision: task.revision,
                        background_owner: task.background_fence.clone(),
                    },
                },
            ),
            Ok(MutationReply::Committed { .. })
        ));
        detach(&surface, &direct_foreground.client);

        let (foreground_tx, foreground_rx) = mpsc::bounded(1);
        let foreground_thread = thread.typed_surface();
        let foreground_controller = controller.clone();
        let foreground_task_id = task_id.clone();
        let (foreground_event_tx, _foreground_event_rx) = mpsc::unbounded();
        let foreground_worker = std::thread::spawn(move || {
            let result = foreground_task(
                &foreground_thread,
                &foreground_task_id,
                &foreground_controller,
                &foreground_event_tx,
            );
            let _ = foreground_tx.send(result);
        });
        assert_surface_active(
            &controller,
            "foreground attach must install the TUI controller",
        );
        assert!(controller.request_background_current());
        let projection = match foreground_rx.recv_timeout(Duration::from_secs(2)) {
            Ok(result) => result.expect("second background handoff"),
            Err(error) => {
                let _ = controller.interrupt_current();
                let _ = foreground_rx.recv_timeout(Duration::from_secs(3));
                foreground_worker
                    .join()
                    .expect("foreground worker after cancellation");
                panic!("foregrounded provider did not re-background: {error}");
            }
        };
        foreground_worker
            .join()
            .expect("foreground re-background worker");
        assert!(
            projection
                .workflow_tasks
                .iter()
                .any(|task| task.id == task_id && task.is_backgrounded)
        );
        let rebackgrounded =
            read_snapshot(&thread.typed_surface()).expect("re-backgrounded snapshot");
        assert_eq!(rebackgrounded.background_operations.len(), 1);
        assert!(
            rebackgrounded
                .tasks
                .iter()
                .any(|task| task.task_id.as_str() == task_id && task.backgrounded)
        );

        thread.shutdown().expect("thread shutdown");
        host.shutdown().expect("host shutdown");
        match previous {
            Some(previous) => unsafe { std::env::set_var("ORCA_HOME", previous) },
            None => unsafe { std::env::remove_var("ORCA_HOME") },
        }
    }

    #[test]
    fn typed_background_approval_suspends_original_operation_and_requests_bound_interaction() {
        let _guard = crate::test_support::lock_process_env();
        let home = tempfile::tempdir().unwrap();
        let previous = std::env::var_os("ORCA_HOME");
        unsafe { std::env::set_var("ORCA_HOME", home.path()) };
        let mut config = crate::test_support::test_run_config();
        config.cwd = Some(home.path().to_path_buf());
        config.history_mode = HistoryMode::Record;
        let host = RuntimeHost::start().expect("runtime host");
        let thread = host
            .start_thread(config.clone(), "typed background approval")
            .expect("runtime thread");
        let controller = TuiSurfaceTaskControl::isolated_for_test();
        let (event_tx, _event_rx) = mpsc::unbounded();
        let (result_tx, result_rx) = mpsc::bounded(1);
        let release_marker = home.path().join("release-background-tool-call");
        let prompt = format!(
            "mock_stream_tool_release_marker {}",
            serde_json::json!({
                "marker": release_marker.display().to_string(),
                "toolPrompt": "task_list",
            })
        );
        let run_thread = thread.clone();
        let run_controller = controller.clone();
        let worker = std::thread::spawn(move || {
            let result = run_through_dispatch(
                &run_thread,
                HostedTurnRequest::new(prompt).with_task_description("typed approval background"),
                config,
                &run_controller,
                &event_tx,
            );
            let _ = result_tx.send(result);
        });
        assert_surface_active(
            &controller,
            "typed approval background must install the TUI controller",
        );
        assert!(controller.request_background_current());
        let outcome = result_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("typed background handoff")
            .expect("typed background outcome");
        worker.join().expect("typed TUI worker");
        assert!(matches!(
            outcome,
            TuiHostedOperationOutcome::Turn { status } if status == "backgrounded"
        ));
        std::fs::write(&release_marker, "release").expect("release backgrounded tool stream");

        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            let snapshot = read_snapshot(&thread.typed_surface()).expect("typed snapshot");
            let observed = snapshot
                .tasks
                .iter()
                .map(|task| {
                    format!(
                        "{}:{:?}:{}",
                        task.task_id.as_str(),
                        task.status,
                        task.description.as_str()
                    )
                })
                .collect::<Vec<_>>();
            let task = snapshot.tasks.iter().find(|task| {
                task.task_type == orca_runtime::surface::SurfaceTaskType::MainSession
                    && task.status == orca_runtime::surface::SurfaceTaskStatus::ApprovalRequired
            });
            if let Some(task) = task {
                let operation_id = task
                    .parent_operation
                    .as_ref()
                    .expect("approval task keeps its operation identity");
                let background = snapshot
                    .background_operations
                    .iter()
                    .find(|operation| &operation.operation_id == operation_id)
                    .expect("approval operation remains durably suspended in background");
                let pending_tool = snapshot
                    .tools
                    .iter()
                    .find(|tool| tool.request.tool_call_id.as_str() == "mock-tool-1")
                    .expect("approval task keeps its typed provider tool request");
                assert_eq!(pending_tool.request.name.as_str(), "task_list");
                assert_eq!(
                    pending_tool.request.action,
                    orca_runtime::surface::SurfaceToolAction::Read
                );
                assert_eq!(pending_tool.request.raw_arguments.as_str(), "{}");
                assert!(pending_tool.result.is_none());
                let operation = snapshot
                    .operation_history
                    .iter()
                    .find(|operation| &operation.operation_id == operation_id)
                    .expect("background operation keeps its durable operation record");
                assert!(operation.finalization.is_none());
                assert!(operation.terminal.is_none());
                let interaction = snapshot
                    .interactions
                    .iter()
                    .find(|interaction| {
                        interaction.fence.operation_id == *operation_id
                            && interaction.kind
                                == orca_runtime::surface::SurfaceInteractionKind::BackgroundApproval
                    })
                    .expect("approval task exposes a typed background approval");
                let orca_runtime::surface::SurfaceInteractionRequest::BackgroundApproval {
                    task: task_fence,
                    tool,
                    ..
                } = &interaction.request
                else {
                    panic!("background approval uses the exact typed request");
                };
                assert_eq!(task_fence.task_id, task.task_id);
                assert!(task_fence.background_owner.as_ref() == Some(&background.fence));
                assert_eq!(background.fence.operation_fence, interaction.fence);
                assert_eq!(tool, &pending_tool.request);
                break;
            }
            assert!(
                Instant::now() < deadline,
                "approval-required task and suspended interaction must converge; observed {observed:?}"
            );
            std::thread::sleep(Duration::from_millis(20));
        }

        thread.shutdown().expect("thread shutdown");
        host.shutdown().expect("host shutdown");
        match previous {
            Some(previous) => unsafe { std::env::set_var("ORCA_HOME", previous) },
            None => unsafe { std::env::remove_var("ORCA_HOME") },
        }
    }

    /// Runs the tries of one stop against scripted replies, one reply per
    /// try; a try past the script is a failure of the test.
    fn stop_with_replies(
        replies: Vec<Result<SubagentStopTry, String>>,
    ) -> (Result<TaskStopDisposition, TaskStopError>, usize) {
        let mut replies = replies.into_iter();
        let mut tries = 0;
        let result = stop_subagent_until_not_stale(
            orca_runtime::surface::StopOrigin::AgentsPanel,
            || "\"alpha writes essay\"".to_string(),
            || {
                tries += 1;
                replies.next().expect("no try past the scripted replies")
            },
        );
        (result, tries)
    }

    #[test]
    fn a_stop_refused_because_the_row_moved_is_sent_again_and_taken() {
        // Seen in a terminal: `s` pressed as the agent's row was first
        // listed carried the row's first revision, and the runtime, which
        // had already bound the agent's thread, refused it as stale.
        let (result, tries) =
            stop_with_replies(vec![Ok(SubagentStopTry::Stale), Ok(SubagentStopTry::Taken)]);
        assert_eq!(result, Ok(TaskStopDisposition::Stopping));
        assert_eq!(tries, 2, "the stop is sent once more, and taken");
    }

    #[test]
    fn a_stop_refused_as_stale_four_times_says_to_press_s_again() {
        let (result, tries) = stop_with_replies(vec![Ok(SubagentStopTry::Stale); 4]);
        assert_eq!(tries, 4, "no more than four tries for one press");
        let error = result.expect_err("four stale refusals are not a stop");
        assert_eq!(
            error,
            TaskStopError::RowKeptChanging(
                "Could not stop \"alpha writes essay\". Press s again.".to_string()
            )
        );
        assert!(
            matches!(
                error.into_event(),
                TuiEvent::Notice(line)
                    if line == "Could not stop \"alpha writes essay\". Press s again."
            ),
            "a plain line, not the runtime's error"
        );
    }

    #[test]
    fn a_stop_refused_as_stale_of_an_agent_that_has_since_ended_is_done() {
        let (result, tries) = stop_with_replies(vec![
            Ok(SubagentStopTry::Stale),
            Ok(SubagentStopTry::AlreadyEnded),
        ]);
        assert_eq!(result, Ok(TaskStopDisposition::AlreadyEnded));
        assert_eq!(tries, 2, "and nothing is sent once it has");
    }

    #[test]
    fn a_stop_refused_for_another_reason_is_shown_as_it_is() {
        let refusal = "typed TUI subagent stop did not commit: Invalid".to_string();
        let (result, tries) = stop_with_replies(vec![Err(refusal.clone())]);
        assert_eq!(tries, 1, "only a stale refusal is sent again");
        let error = result.expect_err("the refusal stands");
        assert_eq!(error, TaskStopError::Failed(refusal.clone()));
        assert!(matches!(error.into_event(), TuiEvent::Error(message) if message == refusal));

        let (result, tries) =
            stop_with_replies(vec![Ok(SubagentStopTry::Stale), Err(refusal.clone())]);
        assert_eq!(tries, 2);
        assert_eq!(result, Err(TaskStopError::Failed(refusal)));
    }

    #[test]
    fn launched_workflow_monitor_receives_provider_retry_and_clear() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        assert!(orca_runtime::workflow::host::WorkflowHost::node_available());
        let home = crate::test_support::isolate_orca_home();
        let cwd = tempfile::tempdir().unwrap();
        let workflows = cwd.path().join(".orca/workflows");
        std::fs::create_dir_all(&workflows).unwrap();
        std::fs::write(workflows.join("tui-retry.js"),
            "export const meta = { name: 'tui-retry', description: 'tui retry', phases: ['main'] };\nexport default await phase('main', async () => agent('respond with hello'));",
        ).unwrap();
        orca_core::config::folder_trust::set_trust_with_config_dir(
            cwd.path(),
            home.path(),
            orca_core::config::folder_trust::TrustLevel::Trusted,
        )
        .unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(10);
            let body = "data: {\"choices\":[{\"delta\":{\"content\":\"hello\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";
            for (status, headers, body) in [
                (
                    "429 Too Many Requests",
                    "Retry-After: 1\r\nX-Request-Id: workflow-wait\r\n",
                    "",
                ),
                ("200 OK", "Content-Type: text/event-stream\r\n", body),
            ] {
                let mut socket = loop {
                    match listener.accept() {
                        Ok((socket, _)) => break socket,
                        Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                            assert!(Instant::now() < deadline, "workflow request never arrived");
                            std::thread::sleep(Duration::from_millis(5));
                        }
                        Err(error) => panic!("accept: {error}"),
                    }
                };
                socket.set_nonblocking(false).unwrap();
                socket
                    .set_read_timeout(Some(Duration::from_secs(2)))
                    .unwrap();
                let mut request = Vec::new();
                let mut chunk = [0; 4096];
                loop {
                    let count = socket.read(&mut chunk).unwrap();
                    assert!(count > 0);
                    request.extend_from_slice(&chunk[..count]);
                    let Some(end) = request.windows(4).position(|w| w == b"\r\n\r\n") else {
                        continue;
                    };
                    let length = String::from_utf8_lossy(&request[..end])
                        .lines()
                        .find_map(|line| {
                            line.to_ascii_lowercase()
                                .strip_prefix("content-length: ")
                                .and_then(|v| v.parse::<usize>().ok())
                        })
                        .unwrap();
                    if request.len() >= end + 4 + length {
                        break;
                    }
                }
                write!(socket, "HTTP/1.1 {status}\r\n{headers}Content-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
            }
        });
        let mut config = crate::test_support::test_run_config();
        config.cwd = Some(cwd.path().to_path_buf());
        config.history_mode = HistoryMode::Record;
        config.provider = orca_core::config::ProviderKind::DeepSeek;
        config.api_key = Some("workflow-fixture-key".into());
        config.base_url = Some(base_url);
        let host = RuntimeHost::start().unwrap();
        let thread = host
            .start_thread(config, "typed TUI workflow retry")
            .unwrap();
        let (event_tx, event_rx) = mpsc::unbounded();
        launch_workflow(&thread.typed_surface(), "tui-retry", None, &event_tx).unwrap();
        server.join().unwrap();
        let mut retry_events = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(3);
        while let Ok(event) = event_rx.recv_deadline(deadline) {
            if let TuiEvent::WorkflowProviderRetry {
                operation_id,
                retry,
            } = event
            {
                let cleared = retry.is_none();
                retry_events.push((operation_id, retry));
                if cleared {
                    break;
                }
            }
        }
        thread.shutdown().unwrap();
        host.shutdown().unwrap();
        let [(started, Some(retry)), (cleared, None)] = retry_events.as_slice() else {
            panic!("expected a workflow retry and clear, got {retry_events:?}");
        };
        assert_eq!(started, cleared);
        assert_eq!(retry.attempt, 1);
        assert!(retry.delay_ms > 0);
        assert!(
            retry
                .reason
                .contains("(HTTP 429, request id workflow-wait)")
        );
    }

    #[test]
    fn typed_workflow_stop_routes_through_operation_cancel() {
        if !orca_runtime::workflow::host::WorkflowHost::node_available() {
            return;
        }
        let _guard = crate::test_support::lock_process_env();
        let home = tempfile::tempdir().unwrap();
        let cwd = tempfile::tempdir().unwrap();
        let workflow_dir = cwd.path().join(".orca").join("workflows");
        std::fs::create_dir_all(&workflow_dir).expect("workflow directory");
        std::fs::write(
            workflow_dir.join("tui-stop.js"),
            "export const meta = { name: 'tui-stop', description: 'tui stop', phases: ['main'] };\nexport default await phase('main', async () => agent('mock_stream_delay_ms 30000'));",
        )
        .expect("workflow source");
        orca_core::config::folder_trust::set_trust_with_config_dir(
            cwd.path(),
            home.path(),
            orca_core::config::folder_trust::TrustLevel::Trusted,
        )
        .expect("trusted workflow workspace");
        let previous = std::env::var_os("ORCA_HOME");
        unsafe { std::env::set_var("ORCA_HOME", home.path()) };
        let mut config = crate::test_support::test_run_config();
        config.cwd = Some(cwd.path().to_path_buf());
        config.history_mode = HistoryMode::Record;
        config.approval_mode = orca_core::approval_types::ApprovalMode::FullAuto;
        let host = RuntimeHost::start().expect("runtime host");
        let thread = host
            .start_thread(config, "typed TUI workflow stop")
            .expect("runtime thread");
        let actions = crate::surface_actions::TuiSurfaceActions::new(thread.typed_surface());
        let (event_tx, _event_rx) = mpsc::unbounded();

        actions
            .launch_workflow("tui-stop", None, &event_tx)
            .expect("typed workflow launch");
        let deadline = Instant::now() + Duration::from_secs(5);
        let (task_id, operation_id, workflow_run_id) = loop {
            let snapshot = actions.read_snapshot().expect("workflow snapshot");
            if let Some(task) = snapshot
                .tasks
                .iter()
                .find(|task| task.workflow_run_id.is_some() && task.background_fence.is_some())
            {
                break (
                    task.task_id.as_str().to_string(),
                    task.background_fence
                        .as_ref()
                        .expect("background fence")
                        .operation_fence
                        .operation_id
                        .clone(),
                    task.workflow_run_id.clone().expect("workflow run"),
                );
            }
            assert!(
                Instant::now() < deadline,
                "typed workflow never became background-owned"
            );
            std::thread::sleep(Duration::from_millis(10));
        };

        let controller = TuiSurfaceTaskControl::isolated_for_test();
        let (projection, disposition) = stop_task(
            &thread.typed_surface(),
            &task_id,
            orca_runtime::surface::StopOrigin::AgentsPanel,
            &controller,
            &event_tx,
        )
        .expect("typed workflow stop");
        assert_eq!(disposition, TaskStopDisposition::Stopping);
        assert!(
            projection.workflow_tasks.iter().any(|task| {
                task.id == task_id
                    && matches!(
                        task.status,
                        orca_core::task_types::TaskStatus::Stopping
                            | orca_core::task_types::TaskStatus::Stopped
                            | orca_core::task_types::TaskStatus::Cancelled
                    )
            }),
            "TUI stop result must come from the typed task projection"
        );

        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let snapshot = actions.read_snapshot().expect("terminal workflow snapshot");
            let cancelled = snapshot.operation_history.iter().any(|operation| {
                operation.operation_id == operation_id
                    && operation.terminal.as_ref().is_some_and(|record| {
                        matches!(record.terminal, OperationTerminal::Cancelled { .. })
                    })
            });
            let workflow_stopped = snapshot.workflows.iter().any(|workflow| {
                workflow.workflow_run_id == workflow_run_id
                    && matches!(
                        workflow.status,
                        orca_runtime::surface::SurfaceWorkflowStatus::Stopped
                            | orca_runtime::surface::SurfaceWorkflowStatus::Cancelled
                    )
            });
            if cancelled && workflow_stopped {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "typed workflow stop never reached cancelled terminal"
            );
            std::thread::sleep(Duration::from_millis(10));
        }

        thread.shutdown().expect("thread shutdown");
        host.shutdown().expect("host shutdown");
        match previous {
            Some(previous) => unsafe { std::env::set_var("ORCA_HOME", previous) },
            None => unsafe { std::env::remove_var("ORCA_HOME") },
        }
    }

    #[test]
    fn typed_late_interrupt_does_not_cancel_next_turn() {
        let _guard = crate::test_support::lock_process_env();
        let home = tempfile::tempdir().unwrap();
        let previous = std::env::var_os("ORCA_HOME");
        unsafe { std::env::set_var("ORCA_HOME", home.path()) };
        let mut config = crate::test_support::test_run_config();
        config.cwd = Some(home.path().to_path_buf());
        config.history_mode = HistoryMode::Record;
        let host = RuntimeHost::start().expect("runtime host");
        let thread = host
            .start_thread(config.clone(), "typed late interrupt")
            .expect("runtime thread");
        let controller = TuiSurfaceTaskControl::isolated_for_test();
        let (first_event_tx, _first_event_rx) = mpsc::unbounded();
        let first = run_through_dispatch(
            &thread,
            HostedTurnRequest::new("first completed turn"),
            config.clone(),
            &controller,
            &first_event_tx,
        )
        .expect("first typed turn");
        assert!(matches!(
            first,
            TuiHostedOperationOutcome::Turn { status } if status == "success"
        ));

        let _ = controller.interrupt_current();

        let (second_event_tx, second_event_rx) = mpsc::unbounded();
        let second = run_through_dispatch(
            &thread,
            HostedTurnRequest::new("second turn after late interrupt"),
            config,
            &controller,
            &second_event_tx,
        )
        .expect("second typed turn");
        assert!(matches!(
            second,
            TuiHostedOperationOutcome::Turn { status } if status == "success"
        ));
        assert!(second_event_rx.try_iter().any(
            |event| matches!(event, TuiEvent::SessionCompleted { status } if status == "success")
        ));

        thread.shutdown().expect("thread shutdown");
        host.shutdown().expect("host shutdown");
        match previous {
            Some(previous) => unsafe { std::env::set_var("ORCA_HOME", previous) },
            None => unsafe { std::env::remove_var("ORCA_HOME") },
        }
    }

    #[test]
    fn typed_failed_prearmed_activation_does_not_cancel_next_turn() {
        let _guard = crate::test_support::lock_process_env();
        let home = tempfile::tempdir().unwrap();
        let previous = std::env::var_os("ORCA_HOME");
        unsafe { std::env::set_var("ORCA_HOME", home.path()) };
        let mut config = crate::test_support::test_run_config();
        config.cwd = Some(home.path().to_path_buf());
        config.history_mode = HistoryMode::Record;
        let host = RuntimeHost::start().expect("runtime host");
        let thread = host
            .start_thread(config.clone(), "typed prearmed activation failure")
            .expect("runtime thread");
        let controller = TuiSurfaceTaskControl::isolated_for_test();
        assert!(controller.begin_surface_activation().expect("prearm"));

        let mut mismatched = config.clone();
        mismatched.approval_mode = orca_core::approval_types::ApprovalMode::AutoEdit;
        let (failed_event_tx, _failed_event_rx) = mpsc::unbounded();
        let typed_thread = thread.typed_surface();
        let error = match run_typed_thread(
            &typed_thread,
            HostedTurnRequest::new("must fail before reservation"),
            mismatched,
            &controller,
            &failed_event_tx,
        ) {
            Ok(_) => panic!("mismatched settings must reject the activation"),
            Err(error) => error,
        };
        assert!(error.to_string().contains("config differs"));

        let _ = controller.interrupt_current();

        let (event_tx, event_rx) = mpsc::unbounded();
        let typed_thread = thread.typed_surface();
        let outcome = run_typed_thread(
            &typed_thread,
            HostedTurnRequest::new("turn after failed activation"),
            config,
            &controller,
            &event_tx,
        )
        .expect("next typed turn");
        assert!(matches!(
            outcome,
            TuiHostedOperationOutcome::Turn { status } if status == "success"
        ));
        assert!(event_rx.try_iter().any(
            |event| matches!(event, TuiEvent::SessionCompleted { status } if status == "success")
        ));

        thread.shutdown().expect("thread shutdown");
        host.shutdown().expect("host shutdown");
        match previous {
            Some(previous) => unsafe { std::env::set_var("ORCA_HOME", previous) },
            None => unsafe { std::env::remove_var("ORCA_HOME") },
        }
    }

    #[test]
    fn typed_ordinary_turn_routes_tool_approval_through_runtime_surface() {
        let _guard = crate::test_support::lock_process_env();
        let home = tempfile::tempdir().unwrap();
        let previous = std::env::var_os("ORCA_HOME");
        unsafe { std::env::set_var("ORCA_HOME", home.path()) };
        std::fs::write(home.path().join("approval.txt"), "old").expect("approval fixture");
        let mut config = crate::test_support::test_run_config();
        config.cwd = Some(home.path().to_path_buf());
        config.history_mode = HistoryMode::Record;
        let host = RuntimeHost::start().expect("runtime host");
        let thread = host
            .start_thread(config.clone(), "typed TUI approval")
            .expect("runtime thread");
        let controller = TuiSurfaceTaskControl::isolated_for_test();
        let (event_tx, event_rx) = mpsc::unbounded();
        let worker_controller = controller.clone();
        let worker_thread = thread.clone();
        let worker_config = config.clone();
        let worker_event_tx = event_tx.clone();
        let (worker_result_tx, worker_result_rx) = mpsc::bounded(1);
        let worker = std::thread::spawn(move || {
            let result = run_through_dispatch(
                &worker_thread,
                HostedTurnRequest::new("edit approval.txt :: old => new"),
                worker_config,
                &worker_controller,
                &worker_event_tx,
            );
            let _ = worker_result_tx.send(result);
        });
        let key = loop {
            match event_rx
                .recv_timeout(Duration::from_secs(10))
                .expect("approval event")
            {
                TuiEvent::ApprovalNeeded { key, .. } => break key,
                _ => {}
            }
        };
        assert!(
            controller
                .respond_surface_interaction(
                    &key,
                    &crate::protocol::TuiInteractionResponse::Approval(true)
                )
                .expect("typed approval response")
        );
        let outcome = worker_result_rx
            .recv_timeout(Duration::from_secs(10))
            .unwrap_or_else(|error| {
                let pending_events = event_rx.try_iter().collect::<Vec<_>>();
                panic!("typed approval worker timed out: {error}; events={pending_events:?}")
            })
            .expect("typed approval");
        worker.join().expect("typed approval worker");
        assert!(matches!(
            outcome,
            TuiHostedOperationOutcome::Turn { status } if status == "success"
        ));
        assert_eq!(
            std::fs::read_to_string(home.path().join("approval.txt")).unwrap(),
            "new"
        );
        let events = event_rx.try_iter().collect::<Vec<_>>();
        // The mock sends the edit as DeepSeek does, a read with no target;
        // its row still shows what it changed.
        assert!(events.iter().any(|event| matches!(
            event,
            TuiEvent::ToolCompleted { name, diff: Some(diff), .. }
                if name == "edit" && diff.contains("-old") && diff.contains("+new")
        )));
        assert!(events.iter().any(
            |event| matches!(event, TuiEvent::SessionCompleted { status } if status == "success")
        ));

        thread.shutdown().expect("thread shutdown");
        host.shutdown().expect("host shutdown");
        match previous {
            Some(previous) => unsafe { std::env::set_var("ORCA_HOME", previous) },
            None => unsafe { std::env::remove_var("ORCA_HOME") },
        }
    }

    /// A turn the user ended by denying its approval reads the same when its
    /// conversation is rebuilt from the snapshot, back from a side
    /// conversation or an agent's view, as it did live: the notice, not
    /// "Approval could not be requested". The runtime still ends the turn as
    /// failed for want of an approval.
    #[test]
    fn a_turn_ended_by_a_denied_approval_is_rebuilt_with_the_notice() {
        let _guard = crate::test_support::lock_process_env();
        let home = tempfile::tempdir().unwrap();
        let previous = std::env::var_os("ORCA_HOME");
        unsafe { std::env::set_var("ORCA_HOME", home.path()) };
        let mut config = crate::test_support::test_run_config();
        config.cwd = Some(home.path().to_path_buf());
        config.history_mode = HistoryMode::Record;
        let host = RuntimeHost::start().expect("runtime host");
        let thread = host
            .start_thread(config.clone(), "typed TUI denial")
            .expect("runtime thread");
        let controller = TuiSurfaceTaskControl::isolated_for_test();
        let (event_tx, event_rx) = mpsc::unbounded();
        let worker_controller = controller.clone();
        let worker_thread = thread.clone();
        let worker_event_tx = event_tx.clone();
        let (worker_result_tx, worker_result_rx) = mpsc::bounded(1);
        let worker = std::thread::spawn(move || {
            let result = run_through_dispatch(
                &worker_thread,
                HostedTurnRequest::new("bash pwd"),
                config,
                &worker_controller,
                &worker_event_tx,
            );
            let _ = worker_result_tx.send(result);
        });
        let key = loop {
            match event_rx
                .recv_timeout(Duration::from_secs(10))
                .expect("approval event")
            {
                TuiEvent::ApprovalNeeded { key, .. } => break key,
                _ => {}
            }
        };
        assert!(
            controller
                .respond_surface_interaction(
                    &key,
                    &crate::protocol::TuiInteractionResponse::Approval(false)
                )
                .expect("typed denial")
        );
        let outcome = worker_result_rx
            .recv_timeout(Duration::from_secs(10))
            .unwrap_or_else(|error| {
                let pending_events = event_rx.try_iter().collect::<Vec<_>>();
                panic!("typed denial worker timed out: {error}; events={pending_events:?}")
            })
            .expect("typed denial");
        worker.join().expect("typed denial worker");
        assert!(matches!(
            outcome,
            TuiHostedOperationOutcome::Turn { status } if status == "failed"
        ));

        let snapshot = crate::surface_actions::TuiSurfaceActions::new(thread.typed_surface())
            .read_snapshot()
            .expect("snapshot after the denial");
        let (_, conversation) = crate::hosted_session::hosted_projection_batch_from_snapshot(
            &thread,
            &snapshot,
            crate::hosted_session::HistoryTarget::Conversation,
        );
        let messages = conversation.messages;
        assert!(
            matches!(
                messages.last(),
                Some(crate::transcript_state::ChatMessage::System { text, .. })
                    if text == "Denied. Tell Orca what to do instead."
            ),
            "{messages:?}"
        );
        assert!(
            !messages.iter().any(|message| matches!(
                message,
                crate::transcript_state::ChatMessage::Diagnostic(_)
            )),
            "{messages:?}"
        );
        // Nobody asked, or a headless run answered no for nobody: the turn
        // still ends with its diagnostic.
        let shows_approval_unavailable = |snapshot: &orca_runtime::surface::SurfaceSnapshot| {
            matches!(
                crate::surface_projection::latest_terminal_message(snapshot),
                Some(crate::transcript_state::ChatMessage::Diagnostic(diagnostic))
                    if diagnostic.code() == "permission.approval_unavailable"
            )
        };
        let mut nobody_asked = snapshot.clone();
        nobody_asked.interactions.clear();
        assert!(shows_approval_unavailable(&nobody_asked));
        let mut headless = snapshot.clone();
        for operation in headless
            .foreground_operation
            .iter_mut()
            .chain(headless.operation_history.iter_mut())
        {
            operation.intent.origin = orca_runtime::surface::OperationOrigin::Headless;
        }
        assert!(shows_approval_unavailable(&headless));

        thread.shutdown().expect("thread shutdown");
        host.shutdown().expect("host shutdown");
        match previous {
            Some(previous) => unsafe { std::env::set_var("ORCA_HOME", previous) },
            None => unsafe { std::env::remove_var("ORCA_HOME") },
        }
    }

    #[test]
    fn typed_ordinary_turn_routes_permission_through_runtime_surface() {
        let _guard = crate::test_support::lock_process_env();
        let home = tempfile::tempdir().unwrap();
        let previous = std::env::var_os("ORCA_HOME");
        unsafe { std::env::set_var("ORCA_HOME", home.path()) };
        let mut config = crate::test_support::test_run_config();
        config.cwd = Some(home.path().to_path_buf());
        config.history_mode = HistoryMode::Record;
        let host = RuntimeHost::start().expect("runtime host");
        let thread = host
            .start_thread(config.clone(), "typed TUI permission")
            .expect("runtime thread");
        let controller = TuiSurfaceTaskControl::isolated_for_test();
        let (event_tx, event_rx) = mpsc::unbounded();
        let worker_controller = controller.clone();
        let worker_thread = thread.clone();
        let worker_config = config.clone();
        let worker_event_tx = event_tx.clone();
        let worker = std::thread::spawn(move || {
            run_through_dispatch(
                &worker_thread,
                HostedTurnRequest::new("request_network_permissions_then_done example.com"),
                worker_config,
                &worker_controller,
                &worker_event_tx,
            )
        });
        let key = loop {
            match event_rx
                .recv_timeout(Duration::from_secs(10))
                .expect("permission event")
            {
                TuiEvent::PermissionApprovalNeeded { key, .. } => break key,
                _ => {}
            }
        };
        assert!(
            controller
                .respond_surface_interaction(
                    &key,
                    &crate::protocol::TuiInteractionResponse::Permission(
                        crate::protocol::TuiPermissionDecision::AllowOnce,
                    )
                )
                .expect("typed permission response")
        );
        let outcome = worker
            .join()
            .expect("typed permission worker")
            .expect("typed permission");
        assert!(matches!(
            outcome,
            TuiHostedOperationOutcome::Turn { status } if status == "success"
        ));
        assert!(event_rx.try_iter().any(
            |event| matches!(event, TuiEvent::SessionCompleted { status } if status == "success")
        ));

        thread.shutdown().expect("thread shutdown");
        host.shutdown().expect("host shutdown");
        match previous {
            Some(previous) => unsafe { std::env::set_var("ORCA_HOME", previous) },
            None => unsafe { std::env::remove_var("ORCA_HOME") },
        }
    }

    /// A trusted git repository under a private ORCA_HOME, for bash runs that
    /// need the real workspace sandbox. `None` when this host has no enforced
    /// sandbox or no git.
    #[cfg(unix)]
    fn git_sandbox_fixture(
        approval_mode: orca_core::approval_types::ApprovalMode,
    ) -> Option<(tempfile::TempDir, std::path::PathBuf, RunConfig)> {
        if orca_tools::sandbox::enforcement_state()
            != orca_core::capability::EnforcementState::Enforced
            || std::process::Command::new("git")
                .arg("--version")
                .output()
                .is_err()
        {
            eprintln!("skipping git sandbox test: no enforced sandbox or no git on this host");
            return None;
        }
        let home = tempfile::tempdir().unwrap();
        let repo = home.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        for args in [
            &["init", "-q"][..],
            &["config", "user.name", "Orca Test"],
            &["config", "user.email", "orca@example.com"],
            &["config", "commit.gpgsign", "false"],
        ] {
            let status = std::process::Command::new("git")
                .args(args)
                .current_dir(&repo)
                .status()
                .unwrap();
            assert!(status.success(), "git {args:?}");
        }
        // Some git installs skip the sample hooks; the grant needs the directory.
        std::fs::create_dir_all(repo.join(".git/hooks")).unwrap();
        let repo = repo.canonicalize().unwrap();
        orca_core::config::folder_trust::set_trust_with_config_dir(
            &repo,
            home.path(),
            orca_core::config::folder_trust::TrustLevel::Trusted,
        )
        .unwrap();
        let mut config = crate::test_support::test_run_config();
        config.cwd = Some(repo.clone());
        config.history_mode = HistoryMode::Record;
        config.approval_mode = approval_mode;
        Some((home, repo, config))
    }

    #[cfg(unix)]
    fn spawn_git_turn(
        thread: &RuntimeThreadHandle,
        config: &RunConfig,
        controller: &TuiSurfaceTaskControl,
        event_tx: &mpsc::Sender<TuiEvent>,
        prompt: &str,
    ) -> mpsc::Receiver<io::Result<TuiHostedOperationOutcome>> {
        let (result_tx, result_rx) = mpsc::bounded(1);
        let thread = thread.clone();
        let config = config.clone();
        let controller = controller.clone();
        let event_tx = event_tx.clone();
        // The tests check what the command did once its turn has ended. A
        // shell call waits for its command 10 s by default and then returns
        // with the command still running, and the turn ends: a `git commit`
        // slower than that on a loaded machine made no commit yet when the
        // test counted (seen at about 11 s). So the call waits the longest a
        // call can (30 s); `assert_git_turn_succeeded` waits longer still.
        let prompt = match prompt.strip_prefix("bash ") {
            Some(command) => format!("bash_wait 30000 :: {command}"),
            None => prompt.to_string(),
        };
        std::thread::spawn(move || {
            let result = run_through_dispatch(
                &thread,
                HostedTurnRequest::new(prompt.as_str()),
                config,
                &controller,
                &event_tx,
            );
            let _ = result_tx.send(result);
        });
        result_rx
    }

    #[cfg(unix)]
    fn wait_for_git_permission(
        event_rx: &mpsc::Receiver<TuiEvent>,
    ) -> (crate::protocol::TuiInteractionKey, String) {
        loop {
            if let TuiEvent::PermissionApprovalNeeded { key, preview, .. } = event_rx
                .recv_timeout(Duration::from_secs(10))
                .expect("git write permission event")
            {
                return (key, preview.unwrap_or_default());
            }
        }
    }

    #[cfg(unix)]
    fn assert_git_turn_succeeded(
        result_rx: &mpsc::Receiver<io::Result<TuiHostedOperationOutcome>>,
    ) {
        // Longer than the 30 s its shell call may wait (see `spawn_git_turn`).
        let outcome = result_rx
            .recv_timeout(Duration::from_secs(60))
            .expect("git turn finished without a second prompt")
            .expect("git turn");
        assert!(matches!(
            outcome,
            TuiHostedOperationOutcome::Turn { status } if status == "success"
        ));
    }

    #[cfg(unix)]
    fn commit_count(repo: &std::path::Path) -> usize {
        let output = std::process::Command::new("git")
            .args(["rev-list", "--count", "--all"])
            .current_dir(repo)
            .output()
            .unwrap();
        String::from_utf8_lossy(&output.stdout)
            .trim()
            .parse()
            .unwrap_or(0)
    }

    #[cfg(unix)]
    #[test]
    fn auto_edit_git_write_asks_once_and_opens_git_for_that_command_only() {
        let _guard = crate::test_support::lock_process_env();
        let Some((home, repo, config)) =
            git_sandbox_fixture(orca_core::approval_types::ApprovalMode::AutoEdit)
        else {
            return;
        };
        let previous = std::env::var_os("ORCA_HOME");
        unsafe { std::env::set_var("ORCA_HOME", home.path()) };
        let host = RuntimeHost::start().expect("runtime host");
        let thread = host
            .start_thread(config.clone(), "git write approval")
            .expect("runtime thread");
        let controller = TuiSurfaceTaskControl::isolated_for_test();
        let (event_tx, event_rx) = mpsc::unbounded();

        // The commit is approved; the hook write in the same command is not.
        let turn = spawn_git_turn(
            &thread,
            &config,
            &controller,
            &event_tx,
            "bash git commit --allow-empty -m first && printf x > .git/hooks/probe",
        );
        let (key, preview) = wait_for_git_permission(&event_rx);
        assert!(preview.contains(".git"), "{preview}");
        assert!(
            controller
                .respond_surface_interaction(
                    &key,
                    &crate::protocol::TuiInteractionResponse::Permission(
                        crate::protocol::TuiPermissionDecision::AllowOnce
                    )
                )
                .expect("permission response")
        );
        assert_git_turn_succeeded(&turn);
        assert_eq!(commit_count(&repo), 1);
        assert!(
            !repo.join(".git/hooks/probe").exists(),
            "hooks stay read-only"
        );

        // The next command gets no grant and no prompt.
        let turn = spawn_git_turn(
            &thread,
            &config,
            &controller,
            &event_tx,
            "bash printf x > .git/probe",
        );
        assert_git_turn_succeeded(&turn);
        assert!(
            !repo.join(".git/probe").exists(),
            "the grant covered one command"
        );
        assert!(
            !event_rx
                .try_iter()
                .any(|event| matches!(event, TuiEvent::PermissionApprovalNeeded { .. }))
        );

        // Security regression guard: "allow once" must act as exactly that,
        // not as "allow for the rest of the session". A second recognized
        // git write still asks, independently of the first command's grant.
        let turn = spawn_git_turn(
            &thread,
            &config,
            &controller,
            &event_tx,
            "bash git commit --allow-empty -m second",
        );
        let (key, preview) = wait_for_git_permission(&event_rx);
        assert!(preview.contains(".git"), "{preview}");
        assert!(
            controller
                .respond_surface_interaction(
                    &key,
                    &crate::protocol::TuiInteractionResponse::Permission(
                        crate::protocol::TuiPermissionDecision::AllowOnce
                    )
                )
                .expect("permission response")
        );
        assert_git_turn_succeeded(&turn);
        assert_eq!(commit_count(&repo), 2);

        thread.shutdown().expect("thread shutdown");
        host.shutdown().expect("host shutdown");
        match previous {
            Some(previous) => unsafe { std::env::set_var("ORCA_HOME", previous) },
            None => unsafe { std::env::remove_var("ORCA_HOME") },
        }
    }

    #[cfg(unix)]
    #[test]
    fn denied_or_session_allowed_git_writes_follow_the_answer() {
        let _guard = crate::test_support::lock_process_env();
        let Some((home, repo, config)) =
            git_sandbox_fixture(orca_core::approval_types::ApprovalMode::AutoEdit)
        else {
            return;
        };
        let previous = std::env::var_os("ORCA_HOME");
        unsafe { std::env::set_var("ORCA_HOME", home.path()) };
        let host = RuntimeHost::start().expect("runtime host");
        let thread = host
            .start_thread(config.clone(), "git write answers")
            .expect("runtime thread");
        let controller = TuiSurfaceTaskControl::isolated_for_test();
        let (event_tx, event_rx) = mpsc::unbounded();
        let respond = |key: &crate::protocol::TuiInteractionKey,
                       decision: crate::protocol::TuiPermissionDecision| {
            assert!(
                controller
                    .respond_surface_interaction(
                        key,
                        &crate::protocol::TuiInteractionResponse::Permission(decision)
                    )
                    .expect("permission response")
            );
        };

        // Denied: nothing runs.
        let turn = spawn_git_turn(
            &thread,
            &config,
            &controller,
            &event_tx,
            "bash git commit --allow-empty -m denied",
        );
        let (key, _) = wait_for_git_permission(&event_rx);
        respond(&key, crate::protocol::TuiPermissionDecision::Deny);
        let _ = turn
            .recv_timeout(Duration::from_secs(20))
            .expect("denied turn finished");
        assert_eq!(commit_count(&repo), 0);

        // Allowed for the session: the next git write does not ask.
        let turn = spawn_git_turn(
            &thread,
            &config,
            &controller,
            &event_tx,
            "bash git commit --allow-empty -m first",
        );
        let (key, _) = wait_for_git_permission(&event_rx);
        respond(&key, crate::protocol::TuiPermissionDecision::AllowSession);
        assert_git_turn_succeeded(&turn);
        let turn = spawn_git_turn(
            &thread,
            &config,
            &controller,
            &event_tx,
            "bash git commit --allow-empty -m second",
        );
        assert_git_turn_succeeded(&turn);
        assert_eq!(commit_count(&repo), 2);

        // The session switch is not a directory grant.
        let turn = spawn_git_turn(
            &thread,
            &config,
            &controller,
            &event_tx,
            "bash printf x > .git/probe",
        );
        assert_git_turn_succeeded(&turn);
        assert!(!repo.join(".git/probe").exists());

        thread.shutdown().expect("thread shutdown");
        host.shutdown().expect("host shutdown");
        match previous {
            Some(previous) => unsafe { std::env::set_var("ORCA_HOME", previous) },
            None => unsafe { std::env::remove_var("ORCA_HOME") },
        }
    }

    #[cfg(unix)]
    #[test]
    fn suggest_names_git_in_its_approval_and_asks_only_once() {
        let _guard = crate::test_support::lock_process_env();
        let Some((home, repo, config)) =
            git_sandbox_fixture(orca_core::approval_types::ApprovalMode::Suggest)
        else {
            return;
        };
        let previous = std::env::var_os("ORCA_HOME");
        unsafe { std::env::set_var("ORCA_HOME", home.path()) };
        let host = RuntimeHost::start().expect("runtime host");
        let thread = host
            .start_thread(config.clone(), "suggest git write")
            .expect("runtime thread");
        let controller = TuiSurfaceTaskControl::isolated_for_test();
        let (event_tx, event_rx) = mpsc::unbounded();

        let turn = spawn_git_turn(
            &thread,
            &config,
            &controller,
            &event_tx,
            "bash git commit --allow-empty -m first",
        );
        let (key, preview) = loop {
            match event_rx
                .recv_timeout(Duration::from_secs(10))
                .expect("approval event")
            {
                TuiEvent::ApprovalNeeded { key, preview, .. } => {
                    break (key, preview.unwrap_or_default());
                }
                TuiEvent::PermissionApprovalNeeded { .. } => {
                    panic!("suggest asked for .git separately from the command approval")
                }
                _ => {}
            }
        };
        assert!(preview.contains(".git"), "{preview}");
        assert!(
            controller
                .respond_surface_interaction(
                    &key,
                    &crate::protocol::TuiInteractionResponse::Approval(true)
                )
                .expect("approval response")
        );
        assert_git_turn_succeeded(&turn);
        assert_eq!(commit_count(&repo), 1);
        assert!(
            !event_rx
                .try_iter()
                .any(|event| matches!(event, TuiEvent::PermissionApprovalNeeded { .. }))
        );

        thread.shutdown().expect("thread shutdown");
        host.shutdown().expect("host shutdown");
        match previous {
            Some(previous) => unsafe { std::env::set_var("ORCA_HOME", previous) },
            None => unsafe { std::env::remove_var("ORCA_HOME") },
        }
    }

    #[test]
    fn typed_ordinary_turn_routes_user_input_through_runtime_surface() {
        let _guard = crate::test_support::lock_process_env();
        let home = tempfile::tempdir().unwrap();
        let previous = std::env::var_os("ORCA_HOME");
        unsafe { std::env::set_var("ORCA_HOME", home.path()) };
        let mut config = crate::test_support::test_run_config();
        config.cwd = Some(home.path().to_path_buf());
        config.history_mode = HistoryMode::Record;
        let host = RuntimeHost::start().expect("runtime host");
        let thread = host
            .start_thread(config.clone(), "typed TUI user input")
            .expect("runtime thread");
        let controller = TuiSurfaceTaskControl::isolated_for_test();
        let (event_tx, event_rx) = mpsc::unbounded();
        let worker_controller = controller.clone();
        let worker_thread = thread.clone();
        let worker_config = config.clone();
        let worker_event_tx = event_tx.clone();
        let worker = std::thread::spawn(move || {
            run_through_dispatch(
                &worker_thread,
                HostedTurnRequest::new("ask continue?"),
                worker_config,
                &worker_controller,
                &worker_event_tx,
            )
        });
        let key = loop {
            match event_rx
                .recv_timeout(Duration::from_secs(10))
                .expect("user input event")
            {
                TuiEvent::UserInputRequested { key, .. } => break key,
                _ => {}
            }
        };
        assert!(
            controller
                .respond_surface_interaction(
                    &key,
                    &crate::protocol::TuiInteractionResponse::UserInput("yes".to_string()),
                )
                .expect("typed user input response")
        );
        let outcome = worker
            .join()
            .expect("typed user input worker")
            .expect("typed user input");
        assert!(matches!(
            outcome,
            TuiHostedOperationOutcome::Turn { status } if status == "success"
        ));
        assert!(event_rx.try_iter().any(
            |event| matches!(event, TuiEvent::SessionCompleted { status } if status == "success")
        ));

        thread.shutdown().expect("thread shutdown");
        host.shutdown().expect("host shutdown");
        match previous {
            Some(previous) => unsafe { std::env::set_var("ORCA_HOME", previous) },
            None => unsafe { std::env::remove_var("ORCA_HOME") },
        }
    }

    #[test]
    fn typed_ordinary_turn_routes_mcp_elicitation_through_runtime_surface() {
        let _guard = crate::test_support::lock_process_env();
        let home = tempfile::tempdir().unwrap();
        let previous = std::env::var_os("ORCA_HOME");
        unsafe { std::env::set_var("ORCA_HOME", home.path()) };
        let mut config = crate::test_support::test_run_config();
        config.cwd = Some(home.path().to_path_buf());
        config.history_mode = HistoryMode::Record;
        let (response_tx, response_rx) = std::sync::mpsc::sync_channel(1);
        let host =
            RuntimeHost::start_with_executor(Arc::new(TuiMcpInteractionExecutor { response_tx }))
                .expect("runtime host");
        let thread = host
            .start_thread(config.clone(), "typed TUI MCP elicitation")
            .expect("runtime thread");
        let controller = TuiSurfaceTaskControl::isolated_for_test();
        let (event_tx, event_rx) = mpsc::unbounded();
        let worker_controller = controller.clone();
        let worker_thread = thread.clone();
        let worker_config = config.clone();
        let worker_event_tx = event_tx.clone();
        let worker = std::thread::spawn(move || {
            run_through_dispatch(
                &worker_thread,
                HostedTurnRequest::new("elicit through TUI"),
                worker_config,
                &worker_controller,
                &worker_event_tx,
            )
        });
        let key = loop {
            match event_rx
                .recv_timeout(Duration::from_secs(10))
                .expect("MCP elicitation event")
            {
                TuiEvent::McpElicitationRequested { key, mode, .. } => {
                    assert_eq!(mode, crate::protocol::TuiMcpElicitationMode::Url);
                    break key;
                }
                _ => {}
            }
        };
        assert!(
            controller
                .respond_surface_interaction(
                    &key,
                    &crate::protocol::TuiInteractionResponse::McpElicitation {
                        accepted: false,
                        content_json: None,
                    },
                )
                .expect("typed MCP elicitation response")
        );
        assert_eq!(
            response_rx.recv_timeout(Duration::from_secs(10)).unwrap(),
            McpElicitationResponse::Decline
        );
        let outcome = worker
            .join()
            .expect("typed MCP elicitation worker")
            .expect("typed MCP elicitation");
        assert!(matches!(
            outcome,
            TuiHostedOperationOutcome::Turn { status } if status == "success"
        ));
        assert!(event_rx.try_iter().any(
            |event| matches!(event, TuiEvent::SessionCompleted { status } if status == "success")
        ));

        thread.shutdown().expect("thread shutdown");
        host.shutdown().expect("host shutdown");
        match previous {
            Some(previous) => unsafe { std::env::set_var("ORCA_HOME", previous) },
            None => unsafe { std::env::remove_var("ORCA_HOME") },
        }
    }

    #[test]
    fn typed_ordinary_turn_reloads_and_runs_after_runtime_restart() {
        let _guard = crate::test_support::lock_process_env();
        let home = tempfile::tempdir().unwrap();
        let previous = std::env::var_os("ORCA_HOME");
        unsafe { std::env::set_var("ORCA_HOME", home.path()) };
        let mut config = crate::test_support::test_run_config();
        config.cwd = Some(home.path().to_path_buf());
        config.history_mode = HistoryMode::Record;

        let host = RuntimeHost::start().expect("runtime host");
        let thread = host
            .start_thread(config.clone(), "typed restart source")
            .expect("runtime thread");
        let controller = TuiSurfaceTaskControl::isolated_for_test();
        let (event_tx, event_rx) = mpsc::unbounded();
        let first = run_through_dispatch(
            &thread,
            HostedTurnRequest::new("before runtime restart"),
            config.clone(),
            &controller,
            &event_tx,
        )
        .expect("first typed turn");
        assert!(matches!(
            first,
            TuiHostedOperationOutcome::Turn { status } if status == "success"
        ));
        assert!(event_rx.try_iter().any(
            |event| matches!(event, TuiEvent::SessionCompleted { status } if status == "success")
        ));
        let thread_id = thread.thread_id().to_string();
        thread.shutdown().expect("first thread shutdown");
        host.shutdown().expect("first host shutdown");

        let mut resumed_config = config;
        resumed_config.history_mode = HistoryMode::Resume(thread_id);
        let resumed_host = RuntimeHost::start().expect("resumed runtime host");
        let resumed_thread = resumed_host
            .start_thread(resumed_config.clone(), "typed restart resumed")
            .expect("resumed runtime thread");
        let resumed_controller = TuiSurfaceTaskControl::isolated_for_test();
        let (resumed_event_tx, resumed_event_rx) = mpsc::unbounded();
        let second = run_through_dispatch(
            &resumed_thread,
            HostedTurnRequest::new("after runtime restart"),
            resumed_config,
            &resumed_controller,
            &resumed_event_tx,
        )
        .expect("resumed typed turn");
        assert!(matches!(
            second,
            TuiHostedOperationOutcome::Turn { status } if status == "success"
        ));
        let resumed_events = resumed_event_rx.try_iter().collect::<Vec<_>>();
        assert!(resumed_events.iter().any(
            |event| matches!(event, TuiEvent::SessionCompleted { status } if status == "success")
        ));
        assert!(
            resumed_events
                .iter()
                .any(|event| matches!(event, TuiEvent::MessageDelta(text) if !text.is_empty()))
        );

        resumed_thread.shutdown().expect("resumed thread shutdown");
        resumed_host.shutdown().expect("resumed host shutdown");
        match previous {
            Some(previous) => unsafe { std::env::set_var("ORCA_HOME", previous) },
            None => unsafe { std::env::remove_var("ORCA_HOME") },
        }
    }

    #[test]
    fn typed_background_owner_is_terminalized_before_restart_reopens_the_thread() {
        let _guard = crate::test_support::lock_process_env();
        let home = tempfile::tempdir().unwrap();
        let previous = std::env::var_os("ORCA_HOME");
        unsafe { std::env::set_var("ORCA_HOME", home.path()) };
        let mut config = crate::test_support::test_run_config();
        config.cwd = Some(home.path().to_path_buf());
        config.history_mode = HistoryMode::Record;

        let host = RuntimeHost::start().expect("runtime host");
        let thread = host
            .start_thread(config.clone(), "typed background restart source")
            .expect("runtime thread");
        let controller = TuiSurfaceTaskControl::isolated_for_test();
        let (event_tx, _event_rx) = mpsc::unbounded();
        let (result_tx, result_rx) = mpsc::bounded(1);
        let run_thread = thread.clone();
        let run_controller = controller.clone();
        let run_config = config.clone();
        let worker = std::thread::spawn(move || {
            let result = run_through_dispatch(
                &run_thread,
                HostedTurnRequest::new("mock_stream_delay_ms 5000"),
                run_config,
                &run_controller,
                &event_tx,
            );
            let _ = result_tx.send(result);
        });
        assert_surface_active(
            &controller,
            "typed background owner must install the TUI controller",
        );
        assert!(controller.request_background_current());
        let outcome = result_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("typed background handoff")
            .expect("typed background outcome");
        worker.join().expect("typed background worker");
        assert!(matches!(
            outcome,
            TuiHostedOperationOutcome::Turn { status } if status == "backgrounded"
        ));
        let before = read_snapshot(&thread.typed_surface()).expect("background snapshot");
        let operation_id = before.background_operations[0].operation_id.clone();
        let thread_id = thread.thread_id().to_string();

        host.shutdown()
            .expect("host shutdown settles typed background owner");

        let mut resumed_config = config;
        resumed_config.history_mode = HistoryMode::Resume(thread_id);
        let resumed_host = RuntimeHost::start().expect("resumed runtime host");
        let resumed_thread = resumed_host
            .start_thread(resumed_config.clone(), "typed background restart resumed")
            .expect("resumed runtime thread");
        let resumed_snapshot =
            read_snapshot(&resumed_thread.typed_surface()).expect("resumed snapshot");
        assert!(resumed_snapshot.background_operations.is_empty());
        let recovered = resumed_snapshot
            .operation_history
            .iter()
            .find(|operation| operation.operation_id == operation_id)
            .expect("background operation survives as terminal history");
        assert!(matches!(
            recovered.terminal.as_ref().map(|record| &record.terminal),
            Some(OperationTerminal::Shutdown { .. })
        ));

        let resumed_controller = TuiSurfaceTaskControl::isolated_for_test();
        let (resumed_event_tx, _resumed_event_rx) = mpsc::unbounded();
        let next = run_through_dispatch(
            &resumed_thread,
            HostedTurnRequest::new("after background restart"),
            resumed_config,
            &resumed_controller,
            &resumed_event_tx,
        )
        .expect("next turn after background restart");
        assert!(matches!(
            next,
            TuiHostedOperationOutcome::Turn { status } if status == "success"
        ));

        resumed_thread.shutdown().expect("resumed thread shutdown");
        resumed_host.shutdown().expect("resumed host shutdown");
        match previous {
            Some(previous) => unsafe { std::env::set_var("ORCA_HOME", previous) },
            None => unsafe { std::env::remove_var("ORCA_HOME") },
        }
    }

    #[test]
    fn typed_cancelled_turn_restarts_and_next_turn_commits() {
        let _guard = crate::test_support::lock_process_env();
        let home = tempfile::tempdir().unwrap();
        let previous = std::env::var_os("ORCA_HOME");
        unsafe { std::env::set_var("ORCA_HOME", home.path()) };
        let mut config = crate::test_support::test_run_config();
        config.cwd = Some(home.path().to_path_buf());
        config.history_mode = HistoryMode::Record;

        let host = RuntimeHost::start().expect("runtime host");
        let thread = host
            .start_thread(config.clone(), "typed cancellation restart source")
            .expect("runtime thread");
        let controller = TuiSurfaceTaskControl::isolated_for_test();
        let (event_tx, _event_rx) = mpsc::unbounded();
        let (result_tx, result_rx) = mpsc::bounded(1);
        let run_thread = thread.clone();
        let run_controller = controller.clone();
        let run_config = config.clone();
        let worker = std::thread::spawn(move || {
            let result = run_through_dispatch(
                &run_thread,
                HostedTurnRequest::new("mock_stream_delay_ms 5000"),
                run_config,
                &run_controller,
                &event_tx,
            );
            let _ = result_tx.send(result);
        });
        assert_surface_active(
            &controller,
            "typed cancellation restart must install the TUI controller",
        );
        let _ = controller.interrupt_current();

        assert_surface_inactive(
            &controller,
            "typed cancellation restart must reach a terminal controller state",
        );
        worker.join().expect("cancelled worker");
        let cancelled = result_rx
            .recv()
            .expect("cancelled terminal")
            .expect("cancelled typed turn");
        assert!(matches!(
            cancelled,
            TuiHostedOperationOutcome::Turn { status } if status == "cancelled"
        ));
        let thread_id = thread.thread_id().to_string();
        thread.shutdown().expect("source thread shutdown");
        host.shutdown().expect("source host shutdown");

        let mut resumed_config = config;
        resumed_config.history_mode = HistoryMode::Resume(thread_id);
        let resumed_host = RuntimeHost::start().expect("resumed runtime host");
        let resumed_thread = resumed_host
            .start_thread(resumed_config.clone(), "typed cancellation restart resumed")
            .expect("resumed runtime thread");
        let resumed_controller = TuiSurfaceTaskControl::isolated_for_test();
        let (resumed_event_tx, resumed_event_rx) = mpsc::unbounded();
        let resumed = run_through_dispatch(
            &resumed_thread,
            HostedTurnRequest::new("after cancellation restart"),
            resumed_config,
            &resumed_controller,
            &resumed_event_tx,
        )
        .expect("resumed typed turn");
        assert!(matches!(
            resumed,
            TuiHostedOperationOutcome::Turn { status } if status == "success"
        ));
        assert!(resumed_event_rx.try_iter().any(
            |event| matches!(event, TuiEvent::SessionCompleted { status } if status == "success")
        ));

        resumed_thread.shutdown().expect("resumed thread shutdown");
        resumed_host.shutdown().expect("resumed host shutdown");
        match previous {
            Some(previous) => unsafe { std::env::set_var("ORCA_HOME", previous) },
            None => unsafe { std::env::remove_var("ORCA_HOME") },
        }
    }
}
