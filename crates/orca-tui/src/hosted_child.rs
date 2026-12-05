//! Live hosted child conversation focus and attachment fencing.
//!
//! A child focus is deliberately resolved from the parent's typed surface on
//! every request.  The TUI never accepts a child thread id from an action, so
//! a stale row cannot redirect the session to an unrelated runtime thread.

use std::collections::BTreeSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use crossbeam_channel as mpsc;
use orca_core::conversation::Message;
use orca_runtime::agent_child::is_delegated_child_context;
use orca_runtime::runtime_host::{RuntimeHostHandle, RuntimeThreadHandle};
use orca_runtime::surface::{
    AttachResult, FreshAttachRequest, RuntimeSurfaceClientHandle, RuntimeSurfaceHandle,
    SurfaceCapability, SurfaceEvent, SurfaceInteractionKind, SurfaceInteractionLifecycle,
    SurfaceOperationId, SurfaceRequestId, SurfaceSnapshot, SurfaceSubagentStatus,
    SurfaceSubscriptionItem, SurfaceTaskId,
};

use crate::attachment_routing::{
    AttachmentRouting, send_attached_event, spawn_attached_event_sender_with_routing,
};
use crate::hosted_session::{
    HistoryTarget, HostedConversation, hosted_projection_batch_from_snapshot,
};
use crate::operation_controller::TuiSurfaceTaskControl;
use crate::protocol::{SessionAttachmentId, TuiEvent};
use crate::surface_projection::{SurfaceProjectionState, TuiSurfaceProjection};
use crate::types::SideParentStatus;

pub(crate) struct FocusedAgent {
    task_id: String,
    started_at_ms: Option<u64>,
}

impl FocusedAgent {
    pub(crate) fn from_parent(task_id: &str, parent: &SurfaceSnapshot) -> Self {
        let started_at_ms = parent
            .tasks
            .iter()
            .find(|row| row.task_id.as_str() == task_id)
            .and_then(|row| row.started_at)
            .and_then(|time| u64::try_from(time.get()).ok());
        Self {
            task_id: task_id.to_owned(),
            started_at_ms,
        }
    }

    pub(crate) fn projection(&self, child: &SurfaceSnapshot) -> TuiSurfaceProjection {
        TuiSurfaceProjection::for_child(child, self.started_at_ms)
    }
}

/// A controller-owned attachment pair for an interactive child.
///
/// The child handle is borrowed from the runtime host's live-thread table. It
/// is not reconstructed from a saved-session selector and is not owned by the
/// TUI transcript. The parent remains available so its exact attachment and
/// event sender can be restored on return.
pub(crate) struct HostedChildFocus {
    pub(crate) parent_thread: RuntimeThreadHandle,
    pub(crate) parent_event_tx: mpsc::Sender<TuiEvent>,
    pub(crate) parent_attachment: SessionAttachmentId,
    pub(crate) interactive: Option<(RuntimeThreadHandle, HostedChildEventBridge)>,
    task_id: String,
    bound_thread_id: String,
    pub(crate) child_event_tx: mpsc::Sender<TuiEvent>,
    pub(crate) child_attachment: SessionAttachmentId,
}

impl HostedChildFocus {
    pub(crate) fn accepts_stop(
        &self,
        target: &crate::protocol::SubmissionTarget,
        id: &str,
    ) -> bool {
        use crate::protocol::MessageTarget;
        target.attachment == Some(self.child_attachment)
            && matches!(&target.destination, MessageTarget::Agent { owner, task_id, thread }
                if owner == self.parent_thread.thread_id() && task_id == id
                    && task_id == &self.task_id && thread == &self.bound_thread_id)
    }
}

/// Passive typed-surface subscription for a focused child's conversation. The
/// bridge owns no operation control; it only projects committed child batches
/// into the currently attached TUI sender. It follows the child from one
/// operation to the next: the one running when the child was focused, if any,
/// then each the child starts. It ends when it is stopped, when the TUI stops
/// receiving, or when the child's thread closes.
pub(crate) struct HostedChildEventBridge {
    roots: Vec<std::path::PathBuf>,
    main_mcp_subscription: Option<orca_mcp::McpChangeSubscription>,
    stop: Arc<AtomicBool>,
    started: Arc<(Mutex<bool>, Condvar)>,
    handle: Option<JoinHandle<()>>,
    surface: RuntimeSurfaceHandle,
    client: RuntimeSurfaceClientHandle,
    control: TuiSurfaceTaskControl,
}

impl HostedChildEventBridge {
    fn prepare(
        thread: &RuntimeThreadHandle,
        agent: FocusedAgent,
        child_attachment: SessionAttachmentId,
        event_tx: mpsc::Sender<TuiEvent>,
        control: &TuiSurfaceTaskControl,
    ) -> Result<
        (
            Self,
            SurfaceProjectionState,
            HostedConversation,
            Vec<TuiEvent>,
        ),
        String,
    > {
        let surface = thread.surface();
        let attachment = match surface.attach_fresh(FreshAttachRequest {
            request_id: SurfaceRequestId::new(),
            role: orca_runtime::surface::SurfaceAttachmentRole::Tui,
            requested_capabilities: BTreeSet::from([
                SurfaceCapability::ReadSnapshot,
                SurfaceCapability::RespondGrantedInteraction,
            ]),
            interaction_capabilities: child_interaction_capabilities(),
        }) {
            AttachResult::FreshAttached { attachment } => attachment,
            AttachResult::Denied { reason } => {
                return Err(format!(
                    "child live transcript attachment denied: {reason:?}"
                ));
            }
            AttachResult::Unavailable { reason } => {
                return Err(format!(
                    "child live transcript attachment unavailable: {reason:?}"
                ));
            }
            AttachResult::ThreadClosed { .. } => {
                return Err("child live transcript thread is closed".to_string());
            }
            AttachResult::CursorAttached { .. }
            | AttachResult::SnapshotRequired { .. }
            | AttachResult::InvalidCursor { .. } => {
                return Err("child live transcript attachment was not fresh".to_string());
            }
        };
        let client = attachment.client.clone();
        let snapshot = attachment.baseline.snapshot.clone();
        let (initial_projection, conversation) =
            hosted_projection_batch_from_snapshot(thread, &snapshot, HistoryTarget::Conversation);
        let settings = &snapshot.settings.effective;
        let roots = if settings.workspace_roots.is_empty() {
            vec![settings.cwd.as_path().to_owned()]
        } else {
            settings
                .workspace_roots
                .iter()
                .map(|root| root.as_path().to_owned())
                .collect()
        };
        let mut projection = agent.projection(&snapshot);
        let operation_id = snapshot
            .foreground_operation
            .as_ref()
            .filter(|operation| operation.terminal.is_none())
            .map(|operation| operation.operation_id.clone());
        if let Some(operation_id) = operation_id.as_ref() {
            if let Err(error) =
                control.install_focused_child_surface(client.clone(), operation_id.clone())
            {
                detach_child_surface(&surface, &client);
                return Err(error.to_string());
            }
        }
        let initial_interactions = register_requested_interactions(&snapshot, control);
        let Some(subscription) = surface.claim_subscription(&attachment.subscription) else {
            detach_child_surface(&surface, &client);
            if let Some(operation_id) = operation_id.as_ref() {
                control.clear_focused_child_surface(operation_id);
            }
            return Err("child live transcript subscription unavailable".to_string());
        };
        let stop = Arc::new(AtomicBool::new(false));
        let started = Arc::new((Mutex::new(false), Condvar::new()));
        let stop_for_thread = Arc::clone(&stop);
        let started_for_thread = Arc::clone(&started);
        let surface_for_thread = surface.clone();
        let client_for_thread = client.clone();
        let control_for_thread = control.clone();
        let operation_id_for_thread = operation_id.clone();
        let queue = thread.subscribe_prompt_queue();
        let thread_id = thread.thread_id().to_owned();
        let handle = std::thread::Builder::new()
            .name(format!(
                "orca-child-surface-{}",
                thread.thread_id().chars().take(8).collect::<String>()
            ))
            .spawn(move || {
                run_child_surface_bridge(
                    ChildSurfaceReader {
                        subscription,
                        operation_id: operation_id_for_thread,
                        surface: surface_for_thread,
                        client: client_for_thread,
                        queue,
                        thread_id,
                        attachment: child_attachment,
                    },
                    &mut projection,
                    event_tx,
                    stop_for_thread,
                    started_for_thread,
                    control_for_thread,
                    agent,
                );
            })
            .map_err(|error| {
                detach_child_surface(&surface, &client);
                format!("failed to start child live transcript bridge: {error}")
            })?;
        Ok((
            Self {
                roots,
                main_mcp_subscription: None,
                stop,
                started,
                handle: Some(handle),
                surface,
                client,
                control: control.clone(),
            },
            initial_projection,
            conversation,
            initial_interactions,
        ))
    }

    fn start(&self) {
        let (started, wake) = &*self.started;
        if let Ok(mut value) = started.lock() {
            *value = true;
            wake.notify_one();
        }
    }

    fn follow_main_catalog(
        &mut self,
        parent: &RuntimeThreadHandle,
        sender: mpsc::Sender<TuiEvent>,
    ) {
        let registry = parent.mcp_registry();
        let order = Mutex::new(());
        let report = Arc::new(move |registry: &orca_mcp::McpRegistry| {
            let _order = order
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let _ = sender.send(TuiEvent::MainMcpCatalogWhileVisiting(
                crate::surface_projection::McpCatalogView::from_registry(registry),
            ));
        });
        self.main_mcp_subscription = Some(registry.subscribe(report.clone()));
        report(&registry);
    }

    pub(crate) fn stop(&mut self) {
        self.main_mcp_subscription = None;
        self.stop.store(true, Ordering::Release);
        self.start();
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
        self.control.clear_any_focused_child_surface();
    }
}

impl Drop for HostedChildEventBridge {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        self.start();
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
        // The worker normally detaches on exit. This is idempotent and also
        // covers a panic before the worker reaches its cleanup path.
        detach_child_surface(&self.surface, &self.client);
        self.control.clear_any_focused_child_surface();
    }
}

struct ChildSurfaceReader {
    subscription: orca_runtime::surface::SurfaceSubscriptionReceiver,
    operation_id: Option<SurfaceOperationId>,
    surface: RuntimeSurfaceHandle,
    client: RuntimeSurfaceClientHandle,
    queue: tokio::sync::watch::Receiver<orca_runtime::prompt_queue::PromptQueueSnapshot>,
    thread_id: String,
    attachment: SessionAttachmentId,
}

fn run_child_surface_bridge(
    reader: ChildSurfaceReader,
    projection: &mut TuiSurfaceProjection,
    event_tx: mpsc::Sender<TuiEvent>,
    stop: Arc<AtomicBool>,
    started: Arc<(Mutex<bool>, Condvar)>,
    control: TuiSurfaceTaskControl,
    agent: FocusedAgent,
) {
    let ChildSurfaceReader {
        mut subscription,
        operation_id,
        surface,
        mut client,
        mut queue,
        thread_id,
        attachment,
    } = reader;
    let publish_queue = |snapshot| {
        send_event(
            &event_tx,
            TuiEvent::ChildQueueUpdated {
                thread_id: thread_id.clone(),
                attachment,
                snapshot,
                edit: None,
            },
        )
    };
    let (started_guard, wake) = &*started;
    let mut started_guard = match started_guard.lock() {
        Ok(guard) => guard,
        Err(_) => {
            detach_child_surface(&surface, &client);
            control.clear_any_focused_child_surface();
            return;
        }
    };
    while !*started_guard && !stop.load(Ordering::Acquire) {
        let result = wake.wait_timeout(started_guard, Duration::from_millis(100));
        started_guard = match result {
            Ok((guard, _)) => guard,
            Err(_) => {
                detach_child_surface(&surface, &client);
                control.clear_any_focused_child_surface();
                return;
            }
        };
    }
    drop(started_guard);
    if stop.load(Ordering::Acquire) {
        detach_child_surface(&surface, &client);
        control.clear_any_focused_child_surface();
        return;
    }

    if publish_queue(queue.borrow_and_update().clone()).is_err() {
        detach_child_surface(&surface, &client);
        control.clear_any_focused_child_surface();
        return;
    }
    for event in projection.hydrate_open_streams() {
        if event_tx.send(event).is_err() {
            detach_child_surface(&surface, &client);
            control.clear_any_focused_child_surface();
            return;
        }
    }
    // The child's operation being followed, if any. The view stays open
    // between operations: a child just created has none yet, and one that
    // finished a turn starts another when it is sent a follow-up.
    let mut followed = operation_id;
    loop {
        if stop.load(Ordering::Acquire) {
            break;
        }
        if matches!(queue.has_changed(), Ok(true))
            && publish_queue(queue.borrow_and_update().clone()).is_err()
        {
            break;
        }
        let Some(item) = subscription.recv_timeout(Duration::from_millis(50)) else {
            continue;
        };
        let end = match item {
            SurfaceSubscriptionItem::Batch { batch } => {
                // Followed before the batch is projected: the projection
                // shows a turn's start and end only for the operation it is
                // focused on, and the child's requests are registered only
                // for the operation installed for it.
                if followed.is_none()
                    && let Some(next) = operation_started_in(&batch)
                {
                    projection.focus_operation(next.clone());
                    // This fails only once the controller is shutting down;
                    // the view, and this bridge with it, goes with it.
                    let _ = control.install_focused_child_surface(client.clone(), next.clone());
                    followed = Some(next);
                }
                let mut end = false;
                for envelope in batch.events.as_slice() {
                    if let SurfaceEvent::Interaction(
                        orca_runtime::surface::InteractionPatch::Requested { interaction },
                    ) = &envelope.event
                        && let Some(event) = control.register_surface_interaction(interaction)
                        && event_tx.send(event).is_err()
                    {
                        end = true;
                        break;
                    }
                }
                match projection.project_typed_batch(&batch) {
                    Ok(events) => {
                        for mut event in events {
                            if let TuiEvent::TurnStarted { started_at_ms, .. } = &mut event {
                                *started_at_ms = agent.started_at_ms;
                            }
                            if event_tx.send(event).is_err() {
                                end = true;
                                break;
                            }
                        }
                    }
                    Err(error) => {
                        let _ = event_tx.send(TuiEvent::Error(format!(
                            "child live transcript projection failed: {error:?}"
                        )));
                        end = true;
                    }
                }
                if let Some(ended) =
                    followed.take_if(|operation_id| operation_ended_in(&batch, operation_id))
                {
                    control.clear_focused_child_surface(&ended);
                }
                end
            }
            SurfaceSubscriptionItem::ProviderRetry {
                operation_id,
                retry,
            } => projection
                .project_provider_retry(&operation_id, retry)
                .is_some_and(|event| event_tx.send(event).is_err()),
            SurfaceSubscriptionItem::Gap { required } => {
                match recover_child_surface(
                    &surface,
                    &mut client,
                    &mut subscription,
                    &mut followed,
                    &mut *projection,
                    &agent,
                    &event_tx,
                    &control,
                ) {
                    Ok(()) => publish_queue(queue.borrow_and_update().clone()).is_err(),
                    Err(error) => {
                        let _ = event_tx.send(TuiEvent::Error(format!(
                            "child live transcript recovery failed after {:?}: {error}",
                            required.reason
                        )));
                        true
                    }
                }
            }
            SurfaceSubscriptionItem::Sealed { .. } => {
                // A child whose last operation ended closes its thread when
                // it is finished: that is the end of its conversation.
                if followed.is_some() {
                    let _ = event_tx.send(TuiEvent::Error(
                        "child live transcript ended before the conversation completed".to_string(),
                    ));
                }
                true
            }
        };
        if end {
            break;
        }
    }
    detach_child_surface(&surface, &client);
    control.clear_any_focused_child_surface();
}

/// The first operation `batch` requests or admits: the one the child starts.
fn operation_started_in(
    batch: &orca_runtime::surface::SurfaceCommitBatch,
) -> Option<SurfaceOperationId> {
    batch
        .events
        .as_slice()
        .iter()
        .find_map(|envelope| match &envelope.event {
            SurfaceEvent::Operation(orca_runtime::surface::OperationPatch::Requested {
                operation,
            }) if operation.terminal.is_none() => Some(operation.operation_id.clone()),
            SurfaceEvent::Operation(orca_runtime::surface::OperationPatch::Admitted {
                operation_id,
                ..
            }) => Some(operation_id.clone()),
            _ => None,
        })
}

fn operation_ended_in(
    batch: &orca_runtime::surface::SurfaceCommitBatch,
    operation_id: &SurfaceOperationId,
) -> bool {
    batch.events.as_slice().iter().any(|envelope| {
        matches!(
            &envelope.event,
            SurfaceEvent::Operation(orca_runtime::surface::OperationPatch::Terminal { record })
                if &record.operation_id == operation_id
        )
    })
}

fn child_interaction_capabilities() -> BTreeSet<SurfaceInteractionKind> {
    BTreeSet::from([
        SurfaceInteractionKind::ToolApproval,
        SurfaceInteractionKind::PermissionRequest,
        SurfaceInteractionKind::UserInput,
        SurfaceInteractionKind::McpElicitation,
    ])
}

fn register_requested_interactions(
    snapshot: &SurfaceSnapshot,
    control: &TuiSurfaceTaskControl,
) -> Vec<TuiEvent> {
    snapshot
        .interactions
        .iter()
        .filter(|interaction| {
            interaction.lifecycle == SurfaceInteractionLifecycle::Requested
                && !crate::surface_client::snapshot_operation_is_terminal(
                    snapshot,
                    &interaction.fence.operation_id,
                )
        })
        .filter_map(|interaction| control.register_surface_interaction(interaction))
        .collect()
}

fn recover_child_surface(
    surface: &RuntimeSurfaceHandle,
    client: &mut RuntimeSurfaceClientHandle,
    subscription: &mut orca_runtime::surface::SurfaceSubscriptionReceiver,
    operation_id: &mut Option<SurfaceOperationId>,
    projection: &mut TuiSurfaceProjection,
    agent: &FocusedAgent,
    event_tx: &mpsc::Sender<TuiEvent>,
    control: &TuiSurfaceTaskControl,
) -> Result<(), String> {
    detach_child_surface(surface, client);
    let attachment = match surface.attach_fresh(FreshAttachRequest {
        request_id: SurfaceRequestId::new(),
        role: orca_runtime::surface::SurfaceAttachmentRole::Tui,
        requested_capabilities: BTreeSet::from([
            SurfaceCapability::ReadSnapshot,
            SurfaceCapability::RespondGrantedInteraction,
        ]),
        interaction_capabilities: child_interaction_capabilities(),
    }) {
        AttachResult::FreshAttached { attachment } => attachment,
        AttachResult::Denied { reason } => return Err(format!("attachment denied: {reason:?}")),
        AttachResult::Unavailable { reason } => {
            return Err(format!("attachment unavailable: {reason:?}"));
        }
        AttachResult::ThreadClosed { .. } => return Err("child thread closed".to_string()),
        AttachResult::CursorAttached { .. }
        | AttachResult::SnapshotRequired { .. }
        | AttachResult::InvalidCursor { .. } => {
            return Err("fresh attachment was not returned".to_string());
        }
    };
    let snapshot = attachment.baseline.snapshot;
    // The child may be between operations; the view then follows none until
    // the child starts its next one.
    let next_operation = snapshot
        .foreground_operation
        .as_ref()
        .filter(|operation| operation.terminal.is_none())
        .map(|operation| operation.operation_id.clone());
    let projection_state = SurfaceProjectionState::from_surface_snapshot(&snapshot);
    let conversation = HostedConversation::from_snapshot(
        &snapshot,
        HistoryTarget::Conversation,
        &projection_state,
    );
    if let Some(previous) = operation_id.take() {
        control.clear_focused_child_surface(&previous);
    }
    *client = attachment.client.clone();
    if let Some(next_operation) = next_operation.as_ref()
        && let Err(error) =
            control.install_focused_child_surface(attachment.client.clone(), next_operation.clone())
    {
        detach_child_surface(surface, &attachment.client);
        return Err(error.to_string());
    }
    *operation_id = next_operation;
    *projection = agent.projection(&snapshot);
    send_event(
        event_tx,
        TuiEvent::ChildProjectionReset {
            task_id: agent.task_id.clone(),
            main_status: None,
            projection: Box::new(projection_state),
            input_context: None,
        },
    )?;
    send_event(event_tx, conversation.into_event(None))?;
    for event in projection.hydrate_open_streams() {
        send_event(event_tx, event)?;
    }
    for event in register_requested_interactions(&snapshot, control) {
        send_event(event_tx, event)?;
    }
    let Some(next_subscription) = surface.claim_subscription(&attachment.subscription) else {
        detach_child_surface(surface, &attachment.client);
        return Err("recovered child subscription unavailable".to_string());
    };
    *subscription = next_subscription;
    Ok(())
}

fn send_event(event_tx: &mpsc::Sender<TuiEvent>, event: TuiEvent) -> Result<(), String> {
    event_tx
        .send(event)
        .map_err(|_| "TUI event receiver closed".to_string())
}

pub(crate) fn project_hosted_child_attached(
    task_id: String,
    parent: &SurfaceSnapshot,
    projection: SurfaceProjectionState,
    conversation: HostedConversation,
    attachment: SessionAttachmentId,
    root_event_tx: &mpsc::Sender<TuiEvent>,
    input_context: Option<crate::protocol::ChildInputContext>,
) -> Result<(), String> {
    send_attached_event(
        root_event_tx,
        attachment,
        TuiEvent::ChildProjectionReset {
            task_id,
            main_status: Some(main_status_for_child(parent)),
            projection: Box::new(projection),
            input_context,
        },
    )
    .map_err(|error| error.to_string())?;
    send_attached_event(root_event_tx, attachment, conversation.into_event(None))
        .map_err(|error| error.to_string())?;
    send_attached_event(
        root_event_tx,
        attachment,
        TuiEvent::MainMcpCatalogWhileVisiting(
            crate::surface_projection::McpCatalogView::from_surface(&parent.mcp_catalog),
        ),
    )
    .map_err(|error| error.to_string())
}

fn detach_child_surface(surface: &RuntimeSurfaceHandle, client: &RuntimeSurfaceClientHandle) {
    let _ = surface.detach(
        client,
        orca_runtime::surface::DetachRequest {
            request_id: SurfaceRequestId::new(),
        },
    );
}

fn main_status_for_child(snapshot: &SurfaceSnapshot) -> SideParentStatus {
    let Some(operation) = snapshot
        .foreground_operation
        .as_ref()
        .filter(|operation| operation.terminal.is_none())
    else {
        return SideParentStatus::Idle;
    };
    let mut status = SideParentStatus::Running;
    for interaction in &snapshot.interactions {
        if interaction.fence.operation_id != operation.operation_id
            || interaction.lifecycle != SurfaceInteractionLifecycle::Requested
        {
            continue;
        }
        match interaction.kind {
            SurfaceInteractionKind::UserInput => return SideParentStatus::NeedsInput,
            SurfaceInteractionKind::ToolApproval
            | SurfaceInteractionKind::PermissionRequest
            | SurfaceInteractionKind::McpElicitation => status = SideParentStatus::NeedsApproval,
            SurfaceInteractionKind::BackgroundApproval => {}
        }
    }
    status
}

pub(crate) struct FinishedTask {
    attachment: SessionAttachmentId,
    task_id: String,
    bound_thread_id: String,
}

pub(crate) fn ended(status: orca_core::task_types::TaskStatus) -> bool {
    use orca_core::task_types::TaskStatus::*;
    matches!(status, Completed | Failed | Cancelled | Stopped | Blocked)
}

impl FinishedTask {
    pub(crate) fn for_view(
        state: &crate::types::AppState,
        rows: &[orca_core::task_types::BackgroundTaskSummary],
    ) -> Option<Self> {
        if state.finished_child {
            return None;
        }
        let task_id = state.conversation_target().task_id()?;
        let row = rows
            .iter()
            .find(|row| row.id == task_id && ended(row.status))?;
        Some(Self {
            attachment: state.active_session_attachment?,
            task_id: row.id.clone(),
            bound_thread_id: row.subagent_child_thread_id.clone()?,
        })
    }
}

pub(crate) enum HostedChildAction {
    Finished(FinishedTask),
    Focus {
        task_id: String,
        expected_revision: u64,
    },
    Return,
}

/// Handle a typed live-child action and update the controller's active thread
/// and attachment sender. This function is intentionally the only place where
/// the runtime-owned child thread id is resolved.
#[allow(clippy::too_many_arguments)]
pub(crate) fn handle_hosted_child_action(
    action: HostedChildAction,
    thread: &mut Option<RuntimeThreadHandle>,
    focus: &mut Option<HostedChildFocus>,
    side_active: bool,
    host: &RuntimeHostHandle,
    root_event_tx: &mpsc::Sender<TuiEvent>,
    event_tx: &mut mpsc::Sender<TuiEvent>,
    session_attachment: &mut SessionAttachmentId,
    attachment_routing: &Arc<Mutex<AttachmentRouting>>,
    control: &TuiSurfaceTaskControl,
) {
    match action {
        HostedChildAction::Finished(FinishedTask {
            attachment,
            task_id,
            bound_thread_id,
        }) => {
            let Some(current) = focus.as_mut().filter(|current| {
                current.child_attachment == attachment
                    && current.task_id == task_id
                    && current.bound_thread_id == bound_thread_id
                    && current.interactive.is_some()
            }) else {
                return;
            };
            let Ok(parent) = read_parent_snapshot(&current.parent_thread) else {
                return;
            };
            let Ok(binding) = child_binding(&parent, &task_id, 0) else {
                return;
            };
            let Some(revision) = finished_revision(&parent, &task_id) else {
                return;
            };
            if binding.child_thread_id != bound_thread_id {
                return;
            }
            let (child, bridge) = current.interactive.take().unwrap();
            drop(bridge);
            show_finished_child(
                current,
                &parent,
                revision,
                Some(&child),
                attachment_routing,
                root_event_tx,
                control,
            );
        }
        HostedChildAction::Focus {
            task_id,
            expected_revision,
        } => focus_child(
            task_id,
            expected_revision,
            thread,
            focus,
            side_active,
            host,
            root_event_tx,
            event_tx,
            session_attachment,
            attachment_routing,
            control,
        ),
        HostedChildAction::Return => return_to_parent(
            thread,
            focus,
            root_event_tx,
            event_tx,
            session_attachment,
            attachment_routing,
            control,
        ),
    }
}

#[allow(clippy::too_many_arguments)]
fn focus_child(
    task_id: String,
    expected_revision: u64,
    thread: &mut Option<RuntimeThreadHandle>,
    focus: &mut Option<HostedChildFocus>,
    side_active: bool,
    host: &RuntimeHostHandle,
    root_event_tx: &mpsc::Sender<TuiEvent>,
    event_tx: &mut mpsc::Sender<TuiEvent>,
    session_attachment: &mut SessionAttachmentId,
    attachment_routing: &Arc<Mutex<AttachmentRouting>>,
    control: &TuiSurfaceTaskControl,
) {
    if side_active {
        reject(
            event_tx,
            "live child focus is unavailable in a side conversation",
        );
        return;
    }
    if focus.is_some() {
        reject(event_tx, "a live child conversation is already focused");
        return;
    }
    let Some(parent_thread) = thread.as_ref().cloned() else {
        reject(
            event_tx,
            "focus a main conversation before selecting a child",
        );
        return;
    };

    let parent_snapshot = match read_parent_snapshot(&parent_thread) {
        Ok(snapshot) => snapshot,
        Err(error) => {
            reject(event_tx, &format!("failed to read parent surface: {error}"));
            return;
        }
    };
    let scheduled = orca_runtime::tasks::TaskRecord::is_scheduled_run_id(&task_id);
    let (first_run, binding) = match if scheduled {
        scheduled_child_binding(&parent_thread, &task_id).map(|(run, binding)| (Some(run), binding))
    } else {
        child_binding(&parent_snapshot, &task_id, expected_revision).map(|binding| (None, binding))
    } {
        Ok(binding) => binding,
        Err(error) => {
            reject(event_tx, &error);
            return;
        }
    };

    // Never resume a child to focus it. A finished child may be read from
    // disk after its binding has been checked again.
    let child_thread = host.resolve_live_thread(&binding.child_thread_id).ok();
    if child_thread
        .as_ref()
        .is_some_and(|child| child.parent_thread_id() != Some(parent_thread.thread_id()))
    {
        reject(
            event_tx,
            "the selected child is not owned by this conversation",
        );
        return;
    }

    // The host lookup can race the child's terminal commit. Read the parent
    // surface again and require the task to be bound to the same thread
    // before changing what is on screen.
    let current_snapshot = match read_parent_snapshot(&parent_thread) {
        Ok(snapshot) => snapshot,
        Err(error) => {
            reject(
                event_tx,
                &format!("failed to recheck parent surface: {error}"),
            );
            return;
        }
    };
    let mut live_run = None;
    let decision = if scheduled {
        scheduled_child_binding(&parent_thread, &task_id).map(|(run, binding)| {
            live_run = Some(run);
            (binding, ChildOpen::Interactive)
        })
    } else {
        resolve_child_open(&current_snapshot, &task_id, expected_revision)
    };
    let (current_binding, open) = match decision {
        Ok(decision) => decision,
        Err(error) => {
            reject(event_tx, &error);
            return;
        }
    };
    if current_binding.child_thread_id != binding.child_thread_id
        || first_run.as_ref().map(|run| &run.run_id) != live_run.as_ref().map(|run| &run.run_id)
    {
        reject(
            event_tx,
            "child focus became stale: the bound conversation changed",
        );
        return;
    }

    let parent_attachment = *session_attachment;
    let parent_event_tx = event_tx.clone();
    if let ChildOpen::Finished { revision } = open {
        let mut finished = HostedChildFocus {
            parent_thread,
            parent_event_tx,
            parent_attachment,
            interactive: None,
            task_id,
            bound_thread_id: binding.child_thread_id,
            child_event_tx: event_tx.clone(),
            child_attachment: parent_attachment,
        };
        show_finished_child(
            &mut finished,
            &current_snapshot,
            revision,
            child_thread.as_ref(),
            attachment_routing,
            root_event_tx,
            control,
        );
        *focus = Some(finished);
        return;
    }
    let Some(child_thread) = child_thread else {
        reject(
            event_tx,
            "the selected child no longer has a live conversation",
        );
        return;
    };
    let child_attachment = AttachmentRouting::allocate_next(attachment_routing);
    let child_event_tx = spawn_attached_event_sender_with_routing(
        root_event_tx.clone(),
        child_attachment,
        Some(attachment_routing.clone()),
    );
    let agent = live_run.as_ref().map_or_else(
        || FocusedAgent::from_parent(&task_id, &current_snapshot),
        |run| FocusedAgent {
            task_id: task_id.clone(),
            started_at_ms: u64::try_from(run.started_at_ms).ok(),
        },
    );
    let (mut child_bridge, child_projection, child_messages, child_interactions) =
        match HostedChildEventBridge::prepare(
            &child_thread,
            agent,
            child_attachment,
            child_event_tx.clone(),
            control,
        ) {
            Ok(batch) => batch,
            Err(error) => {
                reject(event_tx, &error);
                return;
            }
        };

    #[cfg(test)]
    let defer_bridge_start = BEFORE_CHILD_RESET
        .take()
        .is_some_and(|before_reset| before_reset(&child_bridge));
    AttachmentRouting::switch_attachment(
        attachment_routing,
        root_event_tx,
        child_attachment,
        Some(parent_attachment),
        false,
    );
    *thread = Some(child_thread.clone());
    *event_tx = child_event_tx.clone();
    *session_attachment = child_attachment;

    if let Err(error) = project_hosted_child_attached(
        task_id.clone(),
        &current_snapshot,
        child_projection,
        child_messages,
        child_attachment,
        root_event_tx,
        Some(crate::protocol::ChildInputContext {
            owner: parent_thread.thread_id().to_owned(),
            thread_id: child_thread.thread_id().to_owned(),
            surface: child_thread.typed_surface(),
            roots: child_bridge.roots.clone(),
            scheduled_label: live_run
                .as_ref()
                .map(crate::surface_projection::scheduled_run_label),
        }),
    ) {
        // Projection is the commit point for a focus transition. If the
        // child snapshot cannot be installed, restore the parent attachment
        // and leave the controller's active-thread state untouched.
        AttachmentRouting::switch_attachment(
            attachment_routing,
            root_event_tx,
            parent_attachment,
            None,
            true,
        );
        *thread = Some(parent_thread.clone());
        *event_tx = parent_event_tx.clone();
        *session_attachment = parent_attachment;
        *focus = None;
        reject(
            event_tx,
            &format!("failed to project child conversation: {error}"),
        );
        return;
    }
    if let Some(status) = control
        .pending_queue_interactions(parent_thread.thread_id())
        .iter()
        .find_map(crate::attachment_routing::side_parent_status_for_event)
    {
        let _ = send_attached_event(
            root_event_tx,
            child_attachment,
            TuiEvent::SideParentStatusChanged(status),
        );
    }
    child_bridge.follow_main_catalog(&parent_thread, child_event_tx.clone());
    *focus = Some(HostedChildFocus {
        parent_thread,
        parent_event_tx,
        parent_attachment,
        task_id,
        bound_thread_id: binding.child_thread_id,
        child_event_tx,
        child_attachment,
        interactive: Some((child_thread, child_bridge)),
    });
    // Start the relay only after the child reset is queued so hydration and
    // live child events cannot race ahead of the visible focus transition.
    for interaction in child_interactions {
        let _ = send_attached_event(root_event_tx, child_attachment, interaction);
    }
    if let Some(current) = focus.as_ref()
        && let Some((_, bridge)) = &current.interactive
    {
        #[cfg(test)]
        if !defer_bridge_start {
            bridge.start();
        }
        #[cfg(not(test))]
        bridge.start();
        if let Ok(parent) = read_parent_snapshot(&current.parent_thread)
            && finished_revision(&parent, &current.task_id).is_some()
        {
            let _ = send_attached_event(
                root_event_tx,
                current.child_attachment,
                TuiEvent::BackgroundTasksUpdated(
                    crate::surface_projection::workflow_task_summaries(&parent),
                ),
            );
        }
    }
}

pub(crate) const READ_ONLY: &str = "This agent has finished. Its conversation is read-only.";
const CHECKPOINT: &str =
    "This agent's conversation could not be loaded. Showing its last checkpoint.";

#[cfg(test)]
type BeforeChildReset = Box<dyn FnOnce(&HostedChildEventBridge) -> bool>;
#[cfg(test)]
thread_local! { static BEFORE_CHILD_RESET: std::cell::Cell<Option<BeforeChildReset>> = const { std::cell::Cell::new(None) }; }

fn finished_revision(parent: &SurfaceSnapshot, task_id: &str) -> Option<u64> {
    parent
        .tasks
        .iter()
        .find(|task| {
            task.task_id.as_str() == task_id
                && ended(crate::surface_projection::task_status(task.status))
        })
        .map(|task| task.revision.get())
}

fn show_finished_child(
    focus: &mut HostedChildFocus,
    parent: &SurfaceSnapshot,
    revision: u64,
    live: Option<&RuntimeThreadHandle>,
    routing: &Arc<Mutex<AttachmentRouting>>,
    root: &mpsc::Sender<TuiEvent>,
    control: &TuiSurfaceTaskControl,
) {
    let live_view = live.and_then(|child| {
        let snapshot = read_parent_snapshot(child).ok()?;
        let (projection, conversation) =
            hosted_projection_batch_from_snapshot(child, &snapshot, HistoryTarget::Conversation);
        Some((Some(Box::new(projection)), conversation))
    });
    let (projection, mut conversation, closed_queue) = match live_view {
        Some((projection, conversation))
            if sole_task_binding(&focus.parent_thread, &focus.task_id, &focus.bound_thread_id) =>
        {
            // Finishing retires the live event sender. Read the watch directly
            // so a close published before the task ends survives that switch.
            let queue = live
                .map(|child| child.subscribe_prompt_queue().borrow().clone())
                .filter(|snapshot| snapshot.closed.is_some());
            (projection, conversation, queue)
        }
        Some(_) => (
            None,
            checkpoint_conversation(task_checkpoint(
                &focus.parent_thread,
                &focus.task_id,
                revision,
            )),
            None,
        ),
        None => (
            None,
            saved_or_checkpoint(
                &focus.parent_thread,
                &focus.task_id,
                revision,
                &focus.bound_thread_id,
            ),
            None,
        ),
    };
    for message in &mut conversation.messages {
        if let crate::transcript_state::ChatMessage::Diagnostic(diagnostic) = message {
            diagnostic.for_read_only_child();
        }
    }
    conversation
        .messages
        .push(crate::transcript_state::ChatMessage::System {
            text: READ_ONLY.to_string(),
            expanded: false,
        });
    let attachment = AttachmentRouting::allocate_next(routing);
    focus.child_attachment = attachment;
    focus.child_event_tx =
        spawn_attached_event_sender_with_routing(root.clone(), attachment, Some(routing.clone()));
    AttachmentRouting::switch_attachment(
        routing,
        root,
        attachment,
        Some(focus.parent_attachment),
        false,
    );
    // Keep parent events ordered with the reset. Main may have finished while
    // we were loading the child's transcript from the earlier snapshot.
    {
        let Ok(_routing) = routing.lock() else {
            return;
        };
        let main_status = control
            .pending_queue_interactions(focus.parent_thread.thread_id())
            .iter()
            .find_map(crate::attachment_routing::side_parent_status_for_event)
            .unwrap_or_else(|| {
                let latest = read_parent_snapshot(&focus.parent_thread).ok();
                main_status_for_child(latest.as_ref().unwrap_or(parent))
            });
        let _ = send_attached_event(
            root,
            attachment,
            TuiEvent::FinishedChildProjection {
                task_id: focus.task_id.clone(),
                main_status,
                projection,
                closed_queue,
            },
        );
    }
    let _ = send_attached_event(root, attachment, conversation.into_event(None));
    let _ = send_attached_event(
        root,
        attachment,
        TuiEvent::MainMcpCatalogWhileVisiting(
            crate::surface_projection::McpCatalogView::from_surface(&parent.mcp_catalog),
        ),
    );
}

fn saved_or_checkpoint(
    parent: &RuntimeThreadHandle,
    task_id: &str,
    revision: u64,
    child_id: &str,
) -> HostedConversation {
    let saved = crate::hosted_session::load_saved_history_fallback(child_id)
        .ok()
        .filter(|_| sole_task_binding(parent, task_id, child_id));
    cold_conversation(parent.thread_id(), child_id, saved, || {
        task_checkpoint(parent, task_id, revision)
    })
}

fn sole_task_binding(parent: &RuntimeThreadHandle, task_id: &str, child_id: &str) -> bool {
    let registry = parent.task_registry();
    // An unavailable capacity means the registry snapshot could not be read; list masks that error.
    if registry.session_id() != parent.thread_id()
        || !registry
            .execution_scope(&Default::default())
            .capacity()
            .available
    {
        return false;
    }
    !registry
        .list()
        .iter()
        .any(|row| row.id != task_id && row.subagent_child_thread_id.as_deref() == Some(child_id))
        && registry
            .summary(task_id)
            .is_some_and(|row| row.subagent_child_thread_id.as_deref() == Some(child_id))
}

fn task_checkpoint(
    parent: &RuntimeThreadHandle,
    task_id: &str,
    revision: u64,
) -> Vec<orca_runtime::surface::TaskTranscriptItem> {
    let request = crate::protocol::TaskTranscriptRequest {
        task_id: task_id.to_string(),
        expected_revision: revision,
    };
    match crate::surface_client::read_task_transcript(&parent.typed_surface(), &request) {
        crate::protocol::TaskTranscriptResult::Found(record)
            if record.task_id.as_str() == task_id && record.checkpoint_revision != 0 =>
        {
            record.items
        }
        _ => Vec::new(),
    }
}

fn cold_conversation(
    parent_id: &str,
    child_id: &str,
    transcript: Option<orca_runtime::history::SessionTranscript>,
    checkpoint: impl FnOnce() -> Vec<orca_runtime::surface::TaskTranscriptItem>,
) -> HostedConversation {
    if let Some(mut saved) = transcript.filter(|saved| {
        saved.meta.session_id == child_id && saved.meta.parent_id.as_deref() == Some(parent_id)
    }) {
        let replay =
            crate::hosted_session::HistoryReplay::with_saved_diffs(saved.saved_tool_diffs());
        let terminal = saved
            .semantic_events
            .iter()
            .rev()
            .find(|event| event.event_type == orca_core::event_schema::EventType::SessionCompleted)
            .and_then(|event| event.payload.get("terminal"))
            .and_then(|terminal| {
                serde_json::from_value::<orca_core::budget::OperationTerminal>(terminal.clone())
                    .ok()
            });
        let cancellation = match terminal {
            Some(orca_core::budget::OperationTerminal::Cancelled {
                reason: orca_core::budget::CancelReason::User,
                ..
            }) => crate::diagnostics::TuiDiagnostic::from_surface_terminal(
                &orca_runtime::surface::OperationTerminal::Cancelled {
                    reason: orca_runtime::surface::CancelReason::User,
                },
            )
            .map(crate::transcript_state::ChatMessage::Diagnostic),
            _ => None,
        };
        saved.messages.retain(|message| {
            !matches!(message, Message::User { content, .. } if is_delegated_child_context(content))
        });
        let mut messages = replay.convert_all(saved.messages);
        messages.extend(cancellation);
        return HostedConversation {
            messages,
            plan: saved.plan,
            agent_lines: Default::default(),
        };
    }
    checkpoint_conversation(checkpoint())
}

fn checkpoint_conversation(
    items: Vec<orca_runtime::surface::TaskTranscriptItem>,
) -> HostedConversation {
    use crate::transcript_state::ChatMessage;
    use orca_core::tool_types::ToolStatus;
    use orca_runtime::surface::{TaskTranscriptItem, TaskTranscriptToolStatus};
    let mut messages = vec![ChatMessage::System {
        text: CHECKPOINT.to_owned(),
        expanded: false,
    }];
    for item in items {
        let row = match item {
            TaskTranscriptItem::User { content } => ChatMessage::User(content.as_str().to_owned()),
            TaskTranscriptItem::Assistant { content } => {
                ChatMessage::Assistant(content.as_str().to_owned())
            }
            TaskTranscriptItem::ToolCall { id, name } => checkpoint_tool(
                id.as_str(),
                name.as_str(),
                ToolStatus::Running.as_str().into(),
                None,
            ),
            TaskTranscriptItem::ToolResult {
                id,
                content,
                status,
            } => {
                let status = match status {
                    TaskTranscriptToolStatus::Completed => ToolStatus::Completed,
                    TaskTranscriptToolStatus::Failed => ToolStatus::Failed,
                    TaskTranscriptToolStatus::Denied => ToolStatus::Denied,
                    TaskTranscriptToolStatus::NotImplemented => ToolStatus::NotImplemented,
                    TaskTranscriptToolStatus::Cancelled => ToolStatus::Cancelled,
                    TaskTranscriptToolStatus::Indeterminate => ToolStatus::Indeterminate,
                }
                .as_str()
                .to_owned();
                let output = Some(content.as_str().to_owned());
                let call = messages.iter_mut().rev().find(|message| {
                    matches!(message, ChatMessage::ToolCall { id: call, .. } if call == id.as_str())
                });
                if let Some(ChatMessage::ToolCall {
                    status: old,
                    output: text,
                    ..
                }) = call
                {
                    *old = status;
                    *text = output;
                    continue;
                }
                checkpoint_tool(id.as_str(), "tool", status, output)
            }
        };
        messages.push(row);
    }
    HostedConversation {
        messages,
        plan: None,
        agent_lines: Default::default(),
    }
}

fn checkpoint_tool(
    id: &str,
    name: &str,
    status: String,
    output: Option<String>,
) -> crate::transcript_state::ChatMessage {
    crate::transcript_state::ChatMessage::ToolCall {
        id: id.into(),
        name: name.into(),
        target: None,
        status,
        output,
        diff: None,
        kind: None,
        expanded: false,
    }
}

fn return_to_parent(
    thread: &mut Option<RuntimeThreadHandle>,
    focus: &mut Option<HostedChildFocus>,
    root_event_tx: &mpsc::Sender<TuiEvent>,
    event_tx: &mut mpsc::Sender<TuiEvent>,
    session_attachment: &mut SessionAttachmentId,
    attachment_routing: &Arc<Mutex<AttachmentRouting>>,
    control: &TuiSurfaceTaskControl,
) {
    let Some(mut child_focus) = focus.take() else {
        return;
    };
    let projected = snapshot_for_return(
        attachment_routing,
        root_event_tx,
        child_focus.parent_attachment,
        || {
            read_parent_snapshot(&child_focus.parent_thread)
                .map_err(|error| format!("failed to return to parent conversation: {error}"))
        },
    )
    .and_then(|parent_snapshot| {
        project_returned_main(
            &child_focus.parent_thread,
            &parent_snapshot,
            child_focus.parent_attachment,
            root_event_tx,
            control,
            attachment_routing,
        )
        .map_err(|error| format!("failed to project parent conversation: {error}"))
    });
    if let Err(error) = projected {
        // Restore the child attachment as the active route before returning;
        // otherwise the focus record and event routing would disagree.
        // Keeping the focus record lets a subsequent return retry without
        // accepting a raw thread id.
        AttachmentRouting::switch_attachment(
            attachment_routing,
            root_event_tx,
            child_focus.child_attachment,
            Some(child_focus.parent_attachment),
            false,
        );
        AttachmentRouting::cancel_deferred_parent_events(attachment_routing, root_event_tx);
        reject(event_tx, &error);
        *focus = Some(child_focus);
        return;
    }
    *thread = Some(child_focus.parent_thread.clone());
    *event_tx = child_focus.parent_event_tx.clone();
    *session_attachment = child_focus.parent_attachment;
    if let Some((_, bridge)) = child_focus.interactive.as_mut() {
        bridge.stop();
    }
    AttachmentRouting::release_deferred_parent_events(attachment_routing, root_event_tx);
    let _ = send_attached_event(
        root_event_tx,
        child_focus.parent_attachment,
        TuiEvent::ChildFocusChanged { task_id: None },
    );
}

fn reject(event_tx: &mpsc::Sender<TuiEvent>, message: &str) {
    let _ = event_tx.send(TuiEvent::OperationRejected(message.to_string()));
}

pub(crate) fn snapshot_for_return(
    routing: &Arc<Mutex<AttachmentRouting>>,
    sender: &mpsc::Sender<TuiEvent>,
    attachment: SessionAttachmentId,
    read: impl FnOnce() -> Result<SurfaceSnapshot, String>,
) -> Result<SurfaceSnapshot, String> {
    routing
        .lock()
        .map_err(|error| error.to_string())?
        .defer_parent(attachment);
    let snapshot = read()?;
    AttachmentRouting::switch_attachment_deferred(routing, sender, attachment, None);
    Ok(snapshot)
}

pub(crate) fn project_returned_main(
    thread: &RuntimeThreadHandle,
    snapshot: &SurfaceSnapshot,
    attachment: SessionAttachmentId,
    sender: &mpsc::Sender<TuiEvent>,
    control: &TuiSurfaceTaskControl,
    routing: &Arc<Mutex<AttachmentRouting>>,
) -> Result<(), String> {
    project_returned_main_with_label(thread, snapshot, attachment, sender, control, routing, None)
}

pub(crate) fn project_returned_main_with_label(
    thread: &RuntimeThreadHandle,
    snapshot: &SurfaceSnapshot,
    attachment: SessionAttachmentId,
    sender: &mpsc::Sender<TuiEvent>,
    control: &TuiSurfaceTaskControl,
    routing: &Arc<Mutex<AttachmentRouting>>,
    label: Option<&str>,
) -> Result<(), String> {
    let (projection, conversation) =
        hosted_projection_batch_from_snapshot(thread, snapshot, HistoryTarget::Conversation);
    let owner = snapshot
        .foreground_operation
        .as_ref()
        .filter(|owner| owner.terminal.is_none());
    let recovery = owner.and_then(|owner| {
        control
            .follow_recovery(&owner.operation_id)
            .map(|message| (&owner.operation_id, message))
    });
    let requests = register_requested_interactions(snapshot, control);
    let reader_live = owner
        .and_then(|owner| control.main_reader(&owner.operation_id))
        .is_some_and(|reader| reader.seed(&snapshot.cursor));
    let seed = routing
        .lock()
        .map_err(|error| error.to_string())?
        .snapshot_projected(
            attachment,
            snapshot,
            &requests,
            recovery.map(|(owner, _)| owner.clone()),
            reader_live,
        );
    send_attached_event(
        sender,
        attachment,
        TuiEvent::ReturnedMainProjection(Box::new(projection), seed),
    )
    .map_err(|error| error.to_string())?;
    send_attached_event(sender, attachment, conversation.into_event(label))
        .map_err(|error| error.to_string())?;
    if let Some(generation) = snapshot
        .foreground_operation
        .as_ref()
        .or_else(|| snapshot.operation_history.last())
        .and_then(|operation| operation.generations.last())
    {
        send_attached_event(
            sender,
            attachment,
            TuiEvent::RuntimeTurnRestored(generation.logical_turn_id.clone()),
        )
        .map_err(|error| error.to_string())?;
    }
    let mut streams =
        TuiSurfaceProjection::for_conversation(snapshot, main_started_at_ms(thread, snapshot));
    for event in streams.hydrate_conversation() {
        send_attached_event(sender, attachment, event).map_err(|error| error.to_string())?;
    }
    send_attached_event(
        sender,
        attachment,
        TuiEvent::MentionRuntimeReady(thread.typed_surface()),
    )
    .map_err(|error| error.to_string())?;
    if let Ok(queue) = thread.prompt_queue(orca_runtime::prompt_queue::PromptQueueAction::List) {
        send_attached_event(sender, attachment, TuiEvent::PromptQueueUpdated(queue))
            .map_err(|error| error.to_string())?;
    }
    send_attached_event(
        sender,
        attachment,
        TuiEvent::AlarmsUpdated(thread.alarms().map(|store| store.view())),
    )
    .map_err(|error| error.to_string())?;
    send_attached_event(
        sender,
        attachment,
        TuiEvent::SchedulesUpdated(thread.schedules().map(|store| store.view())),
    )
    .map_err(|error| error.to_string())?;
    if let Some((owner, message)) = recovery {
        send_attached_event(
            sender,
            attachment,
            TuiEvent::TerminalRecoveryNeeded(message.into()).at_operation_cursor(
                true,
                &snapshot.cursor,
                owner,
            ),
        )
        .map_err(|error| error.to_string())?;
    }
    for event in requests {
        send_attached_event(sender, attachment, event).map_err(|error| error.to_string())?;
    }
    Ok(())
}

fn main_started_at_ms(thread: &RuntimeThreadHandle, snapshot: &SurfaceSnapshot) -> Option<u64> {
    let operation = snapshot
        .foreground_operation
        .as_ref()
        .filter(|op| op.terminal.is_none())?;
    let generation_start = |generation: &orca_runtime::surface::GenerationRecord| {
        let task_id = operation
            .agent_loop_turns
            .iter()
            .filter(|turn| turn.fence == generation.fence)
            .find_map(|turn| turn.admitted_main_task_id.as_ref())?;
        let start = snapshot
            .tasks
            .iter()
            .find(|row| {
                &row.task_id == task_id
                    && row.task_type == orca_runtime::surface::SurfaceTaskType::MainSession
            })
            .and_then(|row| row.started_at)
            .map(|time| time.get())
            .or_else(|| {
                // Remove the cache fallback once admission publishes the main task's start on the surface.
                thread
                    .task_registry()
                    .get_cached(task_id.as_str())
                    .filter(|row| row.task_type == orca_core::task_types::TaskType::MainSession)
                    .and_then(|row| row.started_at_ms)
            })?;
        u64::try_from(start).ok()
    };
    let (first, later) = operation.generations.split_first()?;
    generation_start(first).or_else(|| later.iter().rev().find_map(generation_start))
}

fn read_parent_snapshot(thread: &RuntimeThreadHandle) -> Result<SurfaceSnapshot, String> {
    crate::surface_actions::TuiSurfaceActions::new(thread.typed_surface())
        .read_snapshot()
        .map_err(|error| error.to_string())
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct ChildBinding {
    child_thread_id: String,
}

#[derive(Debug, Eq, PartialEq)]
enum ChildOpen {
    Finished { revision: u64 },
    Interactive,
}

fn resolve_child_open(
    snapshot: &SurfaceSnapshot,
    task_id: &str,
    expected_revision: u64,
) -> Result<(ChildBinding, ChildOpen), String> {
    let binding = child_binding(snapshot, task_id, expected_revision)
        .map_err(|error| format!("child focus became stale: {error}"))?;
    if let Some(revision) = finished_revision(snapshot, task_id) {
        return Ok((binding, ChildOpen::Finished { revision }));
    }
    let bound_id = snapshot
        .tasks
        .iter()
        .find(|task| task.task_id.as_str() == task_id)
        .and_then(|task| task.subagent_id.as_ref());
    if snapshot.subagents.iter().any(|agent| {
        agent.task_id.as_str() == task_id
            && Some(&agent.subagent_id) == bound_id
            && agent.status == SurfaceSubagentStatus::Running
    }) {
        Ok((binding, ChildOpen::Interactive))
    } else {
        Err("the selected child is no longer running".to_owned())
    }
}

pub(crate) fn scheduled_run(
    thread: &RuntimeThreadHandle,
    task_id: &str,
) -> Option<orca_runtime::schedules::LiveRun> {
    thread
        .schedules()?
        .view()
        .live
        .into_iter()
        .find(|run| run.agent_task_id == task_id)
}

fn scheduled_child_binding(
    parent: &RuntimeThreadHandle,
    task_id: &str,
) -> Result<(orca_runtime::schedules::LiveRun, ChildBinding), String> {
    let run = scheduled_run(parent, task_id)
        .ok_or_else(|| "the selected child is no longer running".to_owned())?;
    let child_thread_id = run
        .thread_id
        .clone()
        .ok_or_else(|| "the selected child has no live conversation".to_owned())?;
    Ok((run, ChildBinding { child_thread_id }))
}

pub(crate) fn validate_message_binding(
    parent: &RuntimeThreadHandle,
    task_id: &str,
    bound_thread: &str,
) -> Result<String, String> {
    let stale = || "the conversation is unavailable".to_owned();
    if orca_runtime::tasks::TaskRecord::is_scheduled_run_id(task_id) {
        let run = scheduled_run(parent, task_id)
            .ok_or_else(|| crate::hosted_view::FINISHED_AGENT.to_owned())?;
        if run.thread_id.as_deref() != Some(bound_thread) {
            return Err(stale());
        }
        return Ok(crate::surface_projection::scheduled_run_label(&run));
    }
    let snapshot = read_parent_snapshot(parent).map_err(|_| stale())?;
    let binding = child_binding(&snapshot, task_id, 0).map_err(|_| stale())?;
    if binding.child_thread_id != bound_thread {
        return Err(stale());
    }
    match resolve_child_open(&snapshot, task_id, 0) {
        Ok((_, ChildOpen::Interactive)) => {
            let task = snapshot
                .tasks
                .iter()
                .find(|task| task.task_id.as_str() == task_id)
                .ok_or_else(stale)?;
            Ok(crate::surface_projection::task_name(&snapshot, task)
                .unwrap_or(task.description.as_str())
                .to_owned())
        }
        Ok((_, ChildOpen::Finished { .. })) => Err(crate::hosted_view::FINISHED_AGENT.to_owned()),
        Err(_) => Err(stale()),
    }
}

fn child_binding(
    snapshot: &SurfaceSnapshot,
    task_id: &str,
    expected_revision: u64,
) -> Result<ChildBinding, String> {
    let task_id = SurfaceTaskId::try_new(task_id.to_string())
        .map_err(|_| "invalid child task identity".to_string())?;
    let task = snapshot
        .tasks
        .iter()
        .find(|task| task.task_id == task_id)
        .ok_or_else(|| "the selected child task is no longer present".to_string())?;
    // A child that is writing moves its task's revision several times a
    // second, so the revision seen at the click is behind by the time this
    // runs. The task is the same task: its identity and the thread it is
    // bound to are what must hold, and `focus_child` reads the binding twice
    // to see that the thread did not change. Only a snapshot from before the
    // click is stale.
    if task.revision.get() < expected_revision {
        return Err(format!(
            "the selected child task is stale (expected revision {expected_revision})"
        ));
    }
    let subagent_id = task
        .subagent_id
        .as_ref()
        .ok_or_else(|| "the selected task is not a delegated child".to_string())?;
    let subagent = snapshot
        .subagents
        .iter()
        .find(|subagent| &subagent.subagent_id == subagent_id && subagent.task_id == task_id)
        .ok_or_else(|| "the selected child has no surface binding".to_string())?;
    let child_thread_id = subagent
        .child_thread_id
        .as_ref()
        .ok_or_else(|| "the selected child has no live conversation".to_string())?;
    Ok(ChildBinding {
        child_thread_id: uuid::Uuid::from_bytes(*child_thread_id.as_bytes()).to_string(),
    })
}

/// The focused child is runtime-owned; the controller only has a borrowed
/// handle. Shutdown still settles the active child before the parent when the
/// TUI itself exits, matching the side-conversation lifecycle contract.
pub(crate) fn shutdown_attached_child_on_controller_exit(focus: HostedChildFocus) {
    if let Some((child, _)) = focus.interactive {
        let _ = child.shutdown_with_timeout(Duration::from_secs(5));
    }
    let _ = focus
        .parent_thread
        .shutdown_with_timeout(Duration::from_secs(5));
}

/// A view with a live child on screen, for tests of what a message does
/// there. The child is a thread of a runtime host, as the bridge reads
/// nothing but a thread's surface.
#[cfg(test)]
pub(crate) mod live_child_for_test {
    use crate::hosted_view::HostedView;
    use crate::operation_controller::TuiSurfaceTaskControl;
    use crate::protocol::{SessionAttachmentId, TuiEvent};

    pub(crate) struct ViewOnChild {
        pub(crate) view: HostedView,
        pub(crate) control: TuiSurfaceTaskControl,
        pub(crate) events: crossbeam_channel::Receiver<TuiEvent>,
        host: orca_runtime::runtime_host::RuntimeHost,
        parent: orca_runtime::runtime_host::RuntimeThreadHandle,
        child: orca_runtime::runtime_host::RuntimeThreadHandle,
        _home: crate::test_support::OrcaHomeGuard,
    }

    impl ViewOnChild {
        /// The view is bound to `control` and shows the child.
        pub(crate) fn start() -> Self {
            Self::configured(|_| {})
        }

        fn configured(configure: impl FnOnce(&mut orca_core::config::RunConfig)) -> Self {
            Self::with_host(
                || orca_runtime::runtime_host::RuntimeHost::start().unwrap(),
                configure,
            )
        }

        fn with_host(
            start_host: impl FnOnce() -> orca_runtime::runtime_host::RuntimeHost,
            configure: impl FnOnce(&mut orca_core::config::RunConfig),
        ) -> Self {
            let home = crate::test_support::isolate_orca_home();
            let host = start_host();
            let mut config = crate::test_support::test_run_config();
            config.cwd = Some(home.path().to_path_buf());
            config.history_mode = orca_core::config::HistoryMode::Record;
            host.handle().keep_subagents_in_process();
            let child_config = config.clone();
            configure(&mut config);
            let parent = host
                .start_thread(config.clone(), "parent")
                .expect("parent thread");
            let child = host
                .handle()
                .start_side_thread(&parent, child_config, "child")
                .expect("child thread");
            assert_eq!(child.parent_thread_id(), Some(parent.thread_id()));
            let control = TuiSurfaceTaskControl::isolated_for_test();
            let (event_tx, events) = crossbeam_channel::unbounded();
            let main_attachment = SessionAttachmentId::new(1);
            let child_attachment = SessionAttachmentId::new(2);
            let view = HostedView::new(
                host.handle(),
                event_tx.clone(),
                std::sync::Arc::new(std::sync::Mutex::new(
                    crate::attachment_routing::AttachmentRouting::new(main_attachment),
                )),
                event_tx.clone(),
                main_attachment,
            );
            let (event_bridge, _projection, _messages, _interactions) =
                super::HostedChildEventBridge::prepare(
                    &child,
                    super::FocusedAgent {
                        task_id: "child".to_string(),
                        started_at_ms: None,
                    },
                    child_attachment,
                    event_tx.clone(),
                    &control,
                )
                .expect("attach the child's view");
            view.show_child_for_test(super::HostedChildFocus {
                parent_thread: parent.clone(),
                parent_event_tx: event_tx.clone(),
                parent_attachment: main_attachment,
                task_id: "child".into(),
                bound_thread_id: child.thread_id().to_owned(),
                child_event_tx: event_tx,
                child_attachment,
                interactive: Some((child.clone(), event_bridge)),
            });
            control.bind_view(view.clone());
            Self {
                view,
                control,
                events,
                host,
                parent,
                child,
                _home: home,
            }
        }

        pub(crate) fn shutdown(self) {
            self.control.unbind_view();
            drop(self.view.close());
            self.child.shutdown().expect("child thread shutdown");
            self.parent.shutdown().expect("parent thread shutdown");
            self.host.shutdown().expect("host shutdown");
        }

        fn bind_main_controller(&self) {
            let sender = self.view.main_sender();
            self.view.record_controller_binding(
                Some(&self.parent),
                &sender,
                SessionAttachmentId::new(1),
                false,
            );
            if self.control.runtime_thread().is_none() {
                crate::hosted_session::announce_runtime_ready(&self.parent, &sender, &self.control);
            }
            assert_eq!(
                self.control.runtime_thread().unwrap().thread_id(),
                self.parent.thread_id()
            );
        }

        fn enqueue(&self, prompt: impl Into<String>) -> crossbeam_channel::Receiver<TuiEvent> {
            let (sender, events) = crossbeam_channel::unbounded();
            crate::hosted_session::announce_runtime_ready(&self.parent, &sender, &self.control);
            self.parent
                .prompt_queue(orca_runtime::prompt_queue::PromptQueueAction::Add {
                    input: orca_runtime::prompt_queue::PromptQueueInput::text(prompt),
                })
                .unwrap();
            events
        }

        fn wait_for<T>(&self, mut find: impl FnMut(super::SurfaceSnapshot) -> Option<T>) -> T {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
            loop {
                if let Some(result) = find(super::read_parent_snapshot(&self.parent).unwrap()) {
                    return result;
                }
                assert!(
                    std::time::Instant::now() < deadline,
                    "expected change on main's surface; registry: {:?}",
                    self.parent
                        .task_registry()
                        .list()
                        .iter()
                        .map(|task| (&task.description, &task.status, &task.error))
                        .collect::<Vec<_>>()
                );
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
        }
    }

    #[test]
    fn a_reply_interrupted_during_a_child_visit_is_kept_once_on_return() {
        use orca_core::conversation::CutShort;

        let fixture = ViewOnChild::start();
        let marker = fixture._home.path().join("keep-interrupted-reply");
        let events = fixture.enqueue(format!("mock_stream_release_marker {}", marker.display()));
        let prefix = "Mock release-marker stream started.";
        let deadline = std::time::Instant::now() + super::Duration::from_secs(10);
        let mut live = MainDisplay::new();
        let mut kept = 0;
        let mut completed = 0;
        let completion = loop {
            let event = events.recv_deadline(deadline).unwrap();
            let started = matches!(&event, TuiEvent::SurfaceDelivery(delivery)
                if matches!(&delivery.1, TuiEvent::MessageDelta(text) if text.contains(prefix)));
            live.send(event);
            if started {
                break fixture
                    .parent
                    .interrupt_active_with_completion()
                    .unwrap()
                    .unwrap();
            }
        };
        loop {
            let event = events.recv_deadline(deadline).unwrap();
            let (is_kept, is_completion) = match &event {
                TuiEvent::SurfaceDelivery(delivery) => (
                    matches!(
                        delivery.1,
                        TuiEvent::AssistantReplyKept(CutShort::Interrupted)
                    ),
                    delivery.2.is_some()
                        && matches!(&delivery.1, TuiEvent::SessionCompleted { .. }),
                ),
                _ => (false, false),
            };
            let accepted = live.send(event);
            kept += usize::from(is_kept && accepted);
            completed += usize::from(is_completion && accepted);
            if is_completion {
                break;
            }
        }
        completion
            .wait_timeout(super::Duration::from_secs(10))
            .expect("interrupted main settles");
        assert_eq!((kept, completed), (1, 1));
        let mut returned = fresh_state();
        returned.active_session_attachment = Some(SessionAttachmentId::new(2));
        fixture
            .view
            .handle(super::HostedChildAction::Return, &fixture.control);
        for event in fixture.events.try_iter() {
            if let Some(event) =
                crate::attachment_routing::accept_attached_tui_event(&mut returned, event).unwrap()
            {
                returned.update(event);
            }
        }
        for mut state in [live.state, returned, returned_state(&fixture)] {
            let frame = crate::test_support::frame_string(&mut state, 120, 40);
            assert_eq!(state.status, crate::types::AppStatus::Idle, "{frame}");
            assert_eq!(frame.matches(prefix).count(), 1, "{frame}");
            assert_eq!(frame.matches("(interrupted)").count(), 1, "{frame}");
            assert!(
                !frame.contains("Mock release-marker stream completed."),
                "{frame}"
            );
        }
        assert!(
            events.try_iter().all(|event| !matches!(
                event.into_test_payload(),
                TuiEvent::SessionCompleted { .. }
            ))
        );
        fixture.shutdown();
    }

    pub(super) struct StagedRetry {
        prompt: &'static str,
        started: crossbeam_channel::Sender<()>,
        publish: crossbeam_channel::Receiver<()>,
        finish: crossbeam_channel::Receiver<()>,
    }

    pub(super) struct RetryControls {
        pub(super) started: crossbeam_channel::Receiver<()>,
        pub(super) publish: crossbeam_channel::Sender<()>,
        pub(super) finish: crossbeam_channel::Sender<()>,
    }

    impl StagedRetry {
        pub(super) fn new(prompt: &'static str) -> (Self, RetryControls) {
            let (started, observed) = crossbeam_channel::bounded(1);
            let (publish, publishing) = crossbeam_channel::bounded(1);
            let (finish, finishing) = crossbeam_channel::bounded(1);
            (
                Self {
                    prompt,
                    started,
                    publish: publishing,
                    finish: finishing,
                },
                RetryControls {
                    started: observed,
                    publish,
                    finish,
                },
            )
        }
    }

    impl orca_runtime::runtime_host::ThreadOperationExecutor for StagedRetry {
        fn run_turn(
            &self,
            thread: &mut orca_runtime::thread::RuntimeThread,
            request: &orca_runtime::runtime_host::HostedTurnRequest,
            generation: &orca_runtime::runtime_host::GenerationContext,
            events: &mut orca_core::event_schema::EventFactory,
            writer: &mut (dyn std::io::Write + Send),
            cancel: &orca_core::cancel::CancelToken,
        ) -> std::io::Result<orca_runtime::runtime_host::ThreadOperationOutcome> {
            use orca_core::provider_types::{ProviderErrorKind, ProviderRetry, ProviderStep};
            use orca_core::thread_item_projection::ModelResponseIdentity;
            use orca_runtime::runtime_host::RuntimeHost;

            if request.prompt() == self.prompt {
                let timeout = super::Duration::from_secs(10);
                self.started.send(()).unwrap();
                self.publish.recv_timeout(timeout).unwrap();
                request
                    .thread_turn_request(generation)
                    .provider_response_ingress()
                    .unwrap()
                    .commit_provider_step(
                        &ModelResponseIdentity::new(request.turn_id().clone()),
                        &ProviderStep::Retry(Some(ProviderRetry {
                            attempt: 1,
                            max_attempts: 3,
                            delay_ms: 30_000,
                            kind: ProviderErrorKind::Transport,
                            reason: "controlled test retry".into(),
                        })),
                    )?;
                self.finish.recv_timeout(timeout).unwrap();
            }
            RuntimeHost::default_executor_for_test()
                .run_turn(thread, request, generation, events, writer, cancel)
        }
    }

    #[test]
    fn a_self_started_retry_changes_neither_cursor_nor_lifecycle() {
        let prompt = "retry on a queued main turn";
        let (executor, retry) = StagedRetry::new(prompt);
        let fixture = ViewOnChild::with_host(
            || {
                orca_runtime::runtime_host::RuntimeHost::start_with_executor(std::sync::Arc::new(
                    executor,
                ))
                .unwrap()
            },
            |_| {},
        );
        let events = fixture.enqueue(prompt);
        let timeout = super::Duration::from_secs(10);
        retry.started.recv_timeout(timeout).unwrap();
        let mut live = MainDisplay::new();
        let deadline = std::time::Instant::now() + timeout;
        while live.state.status != crate::types::AppStatus::Running {
            live.send(events.recv_deadline(deadline).unwrap());
        }
        let before = super::read_parent_snapshot(&fixture.parent).unwrap();
        let lifecycle = live.state.lifecycle_cursor.as_ref().unwrap().clone();
        retry.publish.send(()).unwrap();
        loop {
            let event = events.recv_deadline(deadline).unwrap();
            let is_retry = matches!(&event, TuiEvent::ProviderRetry(Some(report)) if report.reason == "controlled test retry");
            assert!(
                !matches!(&event, TuiEvent::SurfaceDelivery(delivery) if matches!(delivery.1, TuiEvent::ProviderRetry(_)))
            );
            live.send(event);
            if is_retry {
                break;
            }
        }
        let after = super::read_parent_snapshot(&fixture.parent).unwrap();
        assert_eq!(before.cursor, after.cursor);
        assert!(before.tasks == after.tasks);
        let current = live.state.lifecycle_cursor.as_ref().unwrap();
        assert_eq!(
            (
                &current.owner,
                &current.cursor,
                current.delivered,
                current.live
            ),
            (
                &lifecycle.owner,
                &lifecycle.cursor,
                lifecycle.delivered,
                lifecycle.live
            )
        );
        assert_eq!(live.state.status, crate::types::AppStatus::Running);
        assert!(live.state.provider_retry.is_some());
        retry.finish.send(()).unwrap();
        fixture.wait_for(|snapshot| {
            crate::surface_client::snapshot_operation_is_terminal(&snapshot, &lifecycle.owner)
                .then_some(())
        });
        fixture.shutdown();
    }

    #[test]
    fn queued_text_tool_text_and_terminal_follow_one_cursor() {
        let fixture = ViewOnChild::start();
        let marker = fixture._home.path().join("release-tool");
        let events = fixture.enqueue(format!(
            "mock_stream_tool_release_marker {}",
            serde_json::json!({"marker":marker,"toolPrompt":"task_list"})
        ));
        let mut observed = Vec::new();
        let mut last = 0;
        loop {
            let delivery = events
                .recv_timeout(std::time::Duration::from_secs(10))
                .unwrap();
            let (cursor, event) = match delivery {
                TuiEvent::SurfaceDelivery(pair) => (Some(pair.0.next_seq.get()), pair.1),
                other => (None, other),
            };
            let kind = match event {
                TuiEvent::MessageDelta(ref text)
                    if text.contains("Mock slow tool stream started.") =>
                {
                    std::fs::write(&marker, "").unwrap();
                    "prefix"
                }
                TuiEvent::ToolRequested { .. } => "tool",
                TuiEvent::MessageDelta(ref text)
                    if text.contains("Mock completed after tool execution.") =>
                {
                    "tail"
                }
                TuiEvent::SessionCompleted { .. } => "terminal",
                _ => continue,
            };
            let cursor =
                cursor.unwrap_or_else(|| panic!("{kind} did not come from a committed batch"));
            assert!(cursor >= last);
            last = cursor;
            observed.push(kind);
            if kind == "terminal" {
                break;
            }
        }
        assert_eq!(observed, ["prefix", "tool", "tail", "terminal"]);
        fixture.shutdown();
    }

    #[test]
    fn settings_after_return_target_main_while_the_child_keeps_running() {
        let fixture = ViewOnChild::start();
        fixture.bind_main_controller();
        fixture
            .control
            .bind_hosted_settings_config(std::sync::Arc::new(std::sync::Mutex::new(
                crate::test_support::test_run_config(),
            )));
        let marker = fixture._home.path().join("hold-settings-child");
        let operation = fixture
            .child
            .start_turn(
                orca_runtime::runtime_host::HostedTurnRequest::new(format!(
                    "mock_stream_release_marker {}",
                    marker.display()
                )),
                std::io::sink(),
            )
            .unwrap();
        fixture
            .view
            .handle(super::HostedChildAction::Return, &fixture.control);
        let encoded = crate::slash_command_actions::encode_confirmed_full_access_intent(None, None);
        let stamped = fixture.control.stamp_settings_action(encoded);
        assert!(fixture.child.is_busy());
        assert!(!fixture.control.try_apply_active_settings(&stamped));
        let queued = crate::hosted_settings::QueuedSettings::decode(&stamped).unwrap();
        assert_eq!(
            queued.thread_id.as_deref(),
            Some(fixture.parent.thread_id())
        );
        assert_eq!(
            fixture.control.runtime_thread().unwrap().thread_id(),
            fixture.parent.thread_id()
        );
        std::fs::write(marker, "").unwrap();
        operation
            .wait_timeout(std::time::Duration::from_secs(5))
            .expect("child finished");
        fixture.shutdown();
    }

    #[derive(Clone, Copy)]
    enum RequestTiming {
        BeforeVisit,
        BeforeControllerBindingCheck,
        AfterControllerBindingCheck,
        Cancelled,
        LegacyTerminal,
    }

    fn queued_approval(timing: RequestTiming) {
        use crate::attachment_routing::AttachmentRouting;
        let fixture = ViewOnChild::start();
        let parent = SessionAttachmentId::new(1);
        let routing = std::sync::Arc::new(std::sync::Mutex::new(AttachmentRouting::new(parent)));
        let (root, displayed) = crossbeam_channel::unbounded();
        let visit = || {
            AttachmentRouting::switch_attachment(
                &routing,
                &root,
                parent.next(),
                Some(parent),
                false,
            )
        };
        let marker = fixture._home.path().join("ask");
        let witness = fixture._home.path().join("witness.txt");
        std::fs::write(&witness, "before").unwrap();
        let events = fixture.enqueue(format!(
            "mock_stream_tool_release_marker {}",
            serde_json::json!({"marker":marker,"toolPrompt":"edit witness.txt :: before => after"})
        ));
        if !matches!(timing, RequestTiming::BeforeVisit) {
            visit();
        }
        if matches!(timing, RequestTiming::AfterControllerBindingCheck) {
            fixture.bind_main_controller();
        }
        std::fs::write(marker, "").unwrap();
        let request = loop {
            let event = events
                .recv_timeout(std::time::Duration::from_secs(10))
                .expect("request on main's relay");
            if matches!(&event, TuiEvent::SurfaceDelivery(delivery) if matches!(delivery.1, TuiEvent::ApprovalNeeded { .. }))
            {
                break event;
            }
        };
        routing
            .lock()
            .unwrap()
            .route(&root, parent, request.clone());
        let before = displayed.try_iter().collect::<Vec<_>>();
        if matches!(timing, RequestTiming::BeforeVisit) {
            assert!(before.iter().any(|event| matches!(event, TuiEvent::Attached(item) if item.attachment == Some(parent) && matches!(&item.event, TuiEvent::SurfaceDelivery(delivery) if matches!(delivery.1, TuiEvent::ApprovalNeeded { .. })))));
            visit();
            let (projection, conversation) = crate::hosted_session::read_hosted_projection_batch(
                &fixture.child,
                super::HistoryTarget::Conversation,
            )
            .unwrap();
            super::project_hosted_child_attached(
                "child".into(),
                &super::read_parent_snapshot(&fixture.parent).unwrap(),
                projection,
                conversation,
                parent.next(),
                &root,
                None,
            )
            .unwrap();
            let mut entering = fresh_state();
            for event in displayed.try_iter() {
                if let Some(event) =
                    crate::attachment_routing::accept_attached_tui_event(&mut entering, event)
                        .unwrap()
                {
                    entering.update(event);
                }
            }
            assert_eq!(
                entering.main_behind_child,
                Some(super::SideParentStatus::NeedsApproval)
            );
        } else {
            assert!(before.iter().any(|event| matches!(
                event,
                TuiEvent::SideParentStatusChanged(super::SideParentStatus::NeedsApproval)
            )));
            assert!(!before.iter().any(|event| matches!(event,TuiEvent::Attached(item) if matches!(item.event,TuiEvent::ApprovalNeeded{..}))));
        }
        if matches!(timing, RequestTiming::Cancelled) {
            assert!(fixture.control.interrupt_current().unwrap());
            fixture.wait_for(|snapshot| snapshot.operation_history.iter().any(|operation| matches!(&operation.terminal, Some(record) if matches!(record.terminal, orca_runtime::surface::OperationTerminal::Cancelled { .. }))).then_some(()));
        }
        let mut snapshot = super::snapshot_for_return(&routing, &root, parent, || {
            super::read_parent_snapshot(&fixture.parent)
        })
        .unwrap();
        if matches!(timing, RequestTiming::LegacyTerminal) {
            use orca_runtime::surface::{
                CancelReason, OperationPhase, OperationTerminal, OperationTerminalRecord,
                SurfaceFinalizeIntentId, UnixMillis,
            };
            let mut ended = snapshot.foreground_operation.take().unwrap();
            assert!(
                snapshot
                    .interactions
                    .iter()
                    .any(|request| request.fence.operation_id == ended.operation_id
                        && request.lifecycle
                            == orca_runtime::surface::SurfaceInteractionLifecycle::Requested)
            );
            ended.phase = OperationPhase::Terminal;
            ended.terminal = Some(OperationTerminalRecord {
                operation_id: ended.operation_id.clone(),
                finalize_intent_id: SurfaceFinalizeIntentId::try_from_bytes(
                    *ended.operation_id.as_bytes(),
                )
                .unwrap(),
                terminal: OperationTerminal::Cancelled {
                    reason: CancelReason::User,
                },
                usage: Default::default(),
                source_diagnostic_digest: None,
                settlement_receipts: vec![],
                completion_proof: Default::default(),
                committed_at: UnixMillis::new(1),
            });
            snapshot.operation_history.push(ended);
        }
        super::project_returned_main(
            &fixture.parent,
            &snapshot,
            parent,
            &root,
            &fixture.control,
            &routing,
        )
        .unwrap();
        AttachmentRouting::release_deferred_parent_events(&routing, &root);
        let displayed_keys = || {
            displayed
                .try_iter()
                .filter_map(|event| match event {
                    TuiEvent::Attached(item) => match item.event {
                        TuiEvent::ApprovalNeeded { key, .. } => Some(key),
                        TuiEvent::SurfaceDelivery(delivery) => match delivery.1 {
                            TuiEvent::ApprovalNeeded { key, .. } => Some(key),
                            _ => None,
                        },
                        _ => None,
                    },
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
        let keys = displayed_keys();
        routing
            .lock()
            .unwrap()
            .route(&root, parent, request.clone());
        let repeats = displayed_keys();
        let TuiEvent::SurfaceDelivery(delivery) = &request else {
            unreachable!()
        };
        let key = match &delivery.1 {
            TuiEvent::ApprovalNeeded { key, .. } => key,
            _ => unreachable!(),
        };
        if matches!(timing, RequestTiming::Cancelled) {
            assert!(
                keys.is_empty() && repeats.is_empty(),
                "cancelled request reopened"
            );
            assert_eq!(std::fs::read_to_string(witness).unwrap(), "before");
            fixture.shutdown();
            return;
        }
        assert!(
            fixture
                .control
                .respond_surface_interaction(
                    key,
                    &crate::protocol::TuiInteractionResponse::Approval(false)
                )
                .unwrap()
        );
        fixture.wait_for(|snapshot| {
            snapshot
                .operation_history
                .iter()
                .any(|operation| operation.terminal.is_some())
                .then_some(())
        });
        assert_eq!(std::fs::read_to_string(witness).unwrap(), "before");
        fixture.shutdown();
        if matches!(timing, RequestTiming::LegacyTerminal) {
            assert!(
                keys.is_empty() && repeats.is_empty(),
                "returned view offered an approval for a terminal operation: {keys:?}"
            );
            return;
        }
        assert_eq!(keys, [key.clone()], "restore, before any redelivery");
        assert!(repeats.is_empty(), "original request delivered again");
    }

    #[test]
    fn queued_approval_before_visit_is_restored() {
        queued_approval(RequestTiming::BeforeVisit);
    }
    #[test]
    fn queued_approval_before_adoption_stays_on_main() {
        queued_approval(RequestTiming::BeforeControllerBindingCheck);
    }
    #[test]
    fn queued_approval_after_adoption_stays_on_main() {
        queued_approval(RequestTiming::AfterControllerBindingCheck);
    }

    #[test]
    fn cancelled_queued_approval_is_not_restored() {
        queued_approval(RequestTiming::Cancelled);
    }

    #[test]
    fn return_ignores_requested_interaction_of_a_terminal_operation() {
        queued_approval(RequestTiming::LegacyTerminal);
    }

    fn fresh_state() -> crate::types::AppState {
        crate::types::AppState::new(
            crossbeam_channel::unbounded().0,
            "test".into(),
            "mock".into(),
            "/tmp".into(),
        )
    }

    fn returned_state(fixture: &ViewOnChild) -> crate::types::AppState {
        use crate::attachment_routing::{AttachmentRouting, accept_attached_tui_event};
        let parent = SessionAttachmentId::new(1);
        let routing = std::sync::Arc::new(std::sync::Mutex::new(AttachmentRouting::new(parent)));
        let (root, displayed) = crossbeam_channel::unbounded();
        AttachmentRouting::switch_attachment(&routing, &root, parent.next(), Some(parent), false);
        let snapshot = super::snapshot_for_return(&routing, &root, parent, || {
            super::read_parent_snapshot(&fixture.parent)
        })
        .unwrap();
        super::project_returned_main(
            &fixture.parent,
            &snapshot,
            parent,
            &root,
            &fixture.control,
            &routing,
        )
        .unwrap();
        AttachmentRouting::release_deferred_parent_events(&routing, &root);
        let mut state = fresh_state();
        for event in displayed.try_iter() {
            if let Some(event) = accept_attached_tui_event(&mut state, event).unwrap() {
                state.update(event);
            }
        }
        state
    }

    #[test]
    fn returning_to_main_restores_a_delivery_in_typed_order_and_deduplicates_its_event() {
        use crate::attachment_routing::{AttachmentRouting, accept_attached_tui_event};
        use crate::test_support::{DELIVERY_REPORT_NOTICE, append_saved_delivery, delivery};
        use crate::transcript_state::ChatMessage;
        use orca_runtime::surface::{
            DisplayText, SequenceNumber, SurfaceItem, SurfaceItemId, SurfaceTurnId,
        };

        let fixture = ViewOnChild::start();
        let store = orca_runtime::history::SessionStore::new();
        let path = store
            .load_session(fixture.parent.session_id().unwrap())
            .unwrap()
            .path;
        let mut report = delivery("r1", "Report while visiting a child", Some("Findings"));
        report.surface_seq = Some(10);
        append_saved_delivery(&path, &report, DELIVERY_REPORT_NOTICE);

        let parent = SessionAttachmentId::new(1);
        let routing = std::sync::Arc::new(std::sync::Mutex::new(AttachmentRouting::new(parent)));
        let (root, displayed) = crossbeam_channel::unbounded();
        AttachmentRouting::switch_attachment(&routing, &root, parent.next(), Some(parent), false);
        let mut state = fresh_state();
        for event in displayed.try_iter() {
            if let Some(event) = accept_attached_tui_event(&mut state, event).unwrap() {
                state.update(event);
            }
        }
        routing
            .lock()
            .unwrap()
            .route(&root, parent, TuiEvent::Delivery(report.clone()));
        assert!(displayed.is_empty());
        assert!(!state.delivery_already_visible(&report.id));

        let snapshot = super::snapshot_for_return(&routing, &root, parent, || {
            routing
                .lock()
                .unwrap()
                .route(&root, parent, TuiEvent::Delivery(report.clone()));
            let mut snapshot = super::read_parent_snapshot(&fixture.parent)?;
            let turn_id = SurfaceTurnId::new();
            let earlier = SurfaceItemId::new();
            let later = SurfaceItemId::new();
            snapshot.items = [(&earlier, "earlier reply"), (&later, "later reply")]
                .into_iter()
                .map(|(id, text)| SurfaceItem::AssistantMessage {
                    id: id.clone(),
                    turn_id: turn_id.clone(),
                    text: DisplayText::new(text),
                    cut_short: None,
                    pinned: false,
                })
                .collect();
            snapshot.transcript_positions = [(&earlier, 9), (&later, 11)]
                .into_iter()
                .map(|(id, seq)| (format!("item:{}", id.as_str()), SequenceNumber::new(seq)))
                .collect::<std::collections::BTreeMap<_, _>>()
                .into();
            Ok(snapshot)
        })
        .unwrap();
        super::project_returned_main(
            &fixture.parent,
            &snapshot,
            parent,
            &root,
            &fixture.control,
            &routing,
        )
        .unwrap();
        AttachmentRouting::release_deferred_parent_events(&routing, &root);
        let later = delivery("r2", "Report after returning", None);
        routing
            .lock()
            .unwrap()
            .route(&root, parent, TuiEvent::Delivery(later));
        for event in displayed.try_iter() {
            if let Some(event) = accept_attached_tui_event(&mut state, event).unwrap() {
                state.update(event);
            }
        }
        let rows = state.transcript.messages.as_slice();
        assert!(
            matches!(rows, [ChatMessage::Assistant(earlier), ChatMessage::Delivery(report), ChatMessage::Assistant(later), ChatMessage::Delivery(after)]
            if earlier == "earlier reply" && report.id == "r1" && later == "later reply" && after.id == "r2"),
            "{rows:?}"
        );
        fixture.shutdown();
    }

    #[test]
    fn queued_tool_committed_during_a_visit_is_rebuilt_in_order() {
        let fixture = ViewOnChild::start();
        let marker = fixture._home.path().join("release-read");
        std::fs::write(fixture._home.path().join("witness.txt"), "before").unwrap();
        let events = fixture.enqueue(format!(
            "mock_stream_tool_release_marker {}",
            serde_json::json!({"marker":marker,"toolPrompt":"read witness.txt","retainText":true})
        ));
        std::fs::write(marker, "").unwrap();
        while !matches!(events.recv_timeout(std::time::Duration::from_secs(10)).unwrap(), TuiEvent::SurfaceDelivery(item) if matches!(item.1, TuiEvent::SessionCompleted { .. }))
        {
        }
        let frame = crate::test_support::frame_string(&mut returned_state(&fixture), 120, 40);
        let (_, after) = frame
            .split_once("Mock slow tool stream started.")
            .expect(&frame);
        let (between, _) = after
            .split_once("Mock completed after tool execution.")
            .expect(&frame);
        assert!(
            between
                .lines()
                .any(|row| row.contains("✓ read") && row.contains("witness.txt")),
            "{frame}"
        );
        assert_eq!(frame.matches("✓ read").count(), 1, "{frame}");
        fixture.shutdown();
    }

    #[test]
    fn a_gap_on_a_running_follow_cancels_its_request_and_ends_the_row() {
        use orca_runtime::{
            history::SessionStore,
            prompt_queue::{PromptQueueAction, PromptQueueInput},
            runtime_host::RuntimeHost,
            surface::{self, InteractionPatch, OperationPatch, SurfaceEvent},
        };
        use std::{
            sync::{Arc, mpsc},
            time::{Duration, Instant},
        };
        let timeout = Duration::from_secs(10);
        let home = crate::test_support::isolate_orca_home();
        let witness = home.path().join("witness.txt");
        std::fs::write(&witness, "before").unwrap();
        let host = RuntimeHost::start_with_subscriber_limit_for_test(32).unwrap();
        let mut config = crate::test_support::test_run_config();
        config.cwd = Some(home.path().to_owned());
        config.history_mode = orca_core::config::HistoryMode::Record;
        config.approval_mode = orca_core::approval_types::ApprovalMode::Suggest;
        let thread = host.start_thread(config, "gap during approval").unwrap();
        let (send, follows) = mpsc::channel();
        thread.set_prompt_queue_surface_observer(
            Arc::new(|_: &orca_core::event_schema::EventEnvelope| Ok(())),
            send,
        );
        thread
            .prompt_queue(PromptQueueAction::Add {
                input: PromptQueueInput::text("edit witness.txt :: before => after"),
            })
            .unwrap();
        let follow = follows.recv_timeout(timeout).unwrap();
        let operation = follow.operation.clone();
        let deadline = Instant::now() + timeout;
        let request = loop {
            let snapshot = super::read_parent_snapshot(&thread).unwrap();
            if let Some(request) = snapshot
                .interactions
                .iter()
                .find(|request| request.fence.operation_id == operation)
            {
                break request.interaction_id.clone();
            }
            assert!(Instant::now() < deadline, "no committed approval");
            std::thread::sleep(Duration::from_millis(10));
        };
        let path = SessionStore::new()
            .load_session(thread.thread_id())
            .unwrap()
            .path;
        let baseline = follow.baseline.cursor.clone();
        overflow_delayed_reader(&thread, 32);
        let owner = thread.clone();
        let control = TuiSurfaceTaskControl::isolated_for_test();
        let (sender, events) = crossbeam_channel::unbounded();
        let reader = std::thread::spawn(move || {
            crate::surface_client::follow_queue_operation(follow, &owner, &control, &sender)
        });
        let mut state = fresh_state();
        let mut saw_running = false;
        let mut terminals = Vec::new();
        let limit = Instant::now() + timeout;
        loop {
            let event = match events.recv_deadline(limit) {
                Ok(event) => event,
                Err(crossbeam_channel::RecvTimeoutError::Disconnected) => break,
                Err(crossbeam_channel::RecvTimeoutError::Timeout) => {
                    panic!("gapped reader did not end")
                }
            };
            if let TuiEvent::SessionCompleted { status } = &event {
                terminals.push(status.clone());
            }
            state.update(event);
            saw_running |= state.status == crate::types::AppStatus::Running;
        }
        reader.join().unwrap().unwrap();
        let frame = crate::test_support::frame_string(&mut state, 120, 40);
        assert!(saw_running);
        assert_eq!(state.status, crate::types::AppStatus::Idle, "{frame}");
        assert_eq!(
            frame
                .matches("typed TUI subscription gap requires SlowSubscriber")
                .count(),
            1,
            "{frame}"
        );
        assert_eq!(terminals, ["cancelled"]);
        let mut requests = Vec::new();
        let mut cancelled = None;
        let mut terminal = None;
        let ledger = surface::JsonlSurfaceCommitLedger::new(path, baseline);
        for batch in ledger.recover_batches().unwrap().committed {
            for envelope in batch.events.as_slice() {
                match &envelope.event {
                    SurfaceEvent::Interaction(InteractionPatch::Requested { interaction })
                        if interaction.fence.operation_id == operation =>
                    {
                        requests.push(interaction.interaction_id.clone())
                    }
                    SurfaceEvent::Interaction(InteractionPatch::Cancelled {
                        interaction_id,
                        reason:
                            surface::InteractionCancelReason::OperationCancelled {
                                reason: surface::CancelReason::User,
                            },
                        ..
                    }) if *interaction_id == request => {
                        cancelled = Some(batch.cursor_after.next_seq)
                    }
                    SurfaceEvent::Interaction(InteractionPatch::RouteChanged {
                        interaction_id,
                        ..
                    }) if *interaction_id == request => {
                        panic!("a gapped follow cannot transfer its request")
                    }
                    SurfaceEvent::Operation(OperationPatch::Terminal { record })
                        if record.operation_id == operation =>
                    {
                        assert!(matches!(
                            record.terminal,
                            surface::OperationTerminal::Cancelled {
                                reason: surface::CancelReason::User
                            }
                        ));
                        terminal = Some(batch.cursor_after.next_seq);
                    }
                    _ => {}
                }
            }
        }
        assert_eq!(requests, [request]);
        assert!(
            cancelled.expect("committed User cancellation") < terminal.expect("committed terminal")
        );
        assert_eq!(std::fs::read_to_string(witness).unwrap(), "before");
        host.shutdown().unwrap();
    }

    #[test]
    fn fix4_shutdown_releases_a_gapped_reader_before_its_worker_finishes() {
        use orca_runtime::{
            prompt_queue::{PromptQueueAction, PromptQueueInput},
            runtime_host::RuntimeHost,
        };
        let timeout = std::time::Duration::from_secs(10);
        let home = crate::test_support::isolate_orca_home();
        let marker = home.path().join("held-after-interrupt");
        let host = RuntimeHost::start_with_subscriber_limit_for_test(32).unwrap();
        let mut config = crate::test_support::test_run_config();
        config.cwd = Some(home.path().to_owned());
        config.history_mode = orca_core::config::HistoryMode::Record;
        let thread = host.start_thread(config, "shutdown gap waiter").unwrap();
        let (send, follows) = std::sync::mpsc::channel();
        thread.set_prompt_queue_surface_observer(
            std::sync::Arc::new(|_: &orca_core::event_schema::EventEnvelope| Ok(())),
            send,
        );
        thread
            .prompt_queue(PromptQueueAction::Add {
                input: PromptQueueInput::text(format!(
                    "mock_stream_usage_after_cancel_marker {}",
                    marker.display()
                )),
            })
            .unwrap();
        let follow = follows.recv_timeout(timeout).unwrap();
        let deadline = std::time::Instant::now() + timeout;
        while !super::read_parent_snapshot(&thread)
            .unwrap()
            .assistant_streams
            .iter()
            .any(|stream| {
                stream
                    .text
                    .as_str()
                    .contains("Mock usage-after-cancel stream started.")
            })
        {
            assert!(std::time::Instant::now() < deadline, "worker not streaming");
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        overflow_delayed_reader(&thread, 32);
        let control = TuiSurfaceTaskControl::isolated_for_test();
        let observer = control.clone();
        let (sender, events) = crossbeam_channel::unbounded();
        let (finished, done) = crossbeam_channel::bounded(1);
        let worker = std::thread::spawn(move || {
            finished
                .send(crate::surface_client::follow_queue_operation(
                    follow, &thread, &observer, &sender,
                ))
                .unwrap()
        });
        while !matches!(events.recv_timeout(timeout).unwrap(), TuiEvent::Error(_)) {}
        control.shutdown();
        let before_release = done.recv_timeout(std::time::Duration::from_secs(1));
        std::fs::write(marker, "").unwrap();
        worker.join().unwrap();
        host.shutdown().unwrap();
        before_release
            .expect("gap waiter ignored shutdown")
            .unwrap();
    }

    #[test]
    fn fix4_refused_gap_interrupt_reports_one_error_and_ends_the_row() {
        refused_gap_interrupt(false);
    }

    #[test]
    fn fix5_refused_gap_delivers_one_owned_diagnostic_and_failed_close() {
        refused_gap_interrupt(true);
    }

    fn refused_gap_interrupt(routed: bool) {
        use orca_runtime::{
            history::SessionStore,
            prompt_queue::{PromptQueueAction, PromptQueueInput},
            runtime_host::RuntimeHost,
        };
        let timeout = std::time::Duration::from_secs(10);
        let home = crate::test_support::isolate_orca_home();
        let marker = home.path().join("release-refused-turn");
        let host = RuntimeHost::start_with_subscriber_limit_for_test(32).unwrap();
        let mut config = crate::test_support::test_run_config();
        config.cwd = Some(home.path().to_owned());
        config.history_mode = orca_core::config::HistoryMode::Record;
        let thread = host.start_thread(config, "refused gap interrupt").unwrap();
        let (send, follows) = std::sync::mpsc::channel();
        thread.set_prompt_queue_surface_observer(
            std::sync::Arc::new(|_: &orca_core::event_schema::EventEnvelope| Ok(())),
            send,
        );
        thread
            .prompt_queue(PromptQueueAction::Add {
                input: PromptQueueInput::text(format!(
                    "mock_stream_release_marker {}",
                    marker.display()
                )),
            })
            .unwrap();
        let follow = follows.recv_timeout(timeout).unwrap();
        let operation = follow.operation.clone();
        let path = SessionStore::new()
            .load_session(thread.thread_id())
            .unwrap()
            .path;
        let baseline = follow.baseline.cursor.clone();
        overflow_delayed_reader(&thread, 32);
        let deadline = std::time::Instant::now() + timeout;
        while !super::read_parent_snapshot(&thread)
            .unwrap()
            .assistant_streams
            .iter()
            .any(|stream| {
                stream.fence.operation_id == operation
                    && stream.text.as_str() == "Mock release-marker stream started."
            })
        {
            assert!(
                std::time::Instant::now() < deadline,
                "mock stream start never committed"
            );
            std::thread::yield_now();
        }
        let held = path.with_extension("held");
        std::fs::rename(&path, &held).unwrap();
        std::fs::create_dir(&path).unwrap();
        let control = TuiSurfaceTaskControl::isolated_for_test();
        let (display, events) = crossbeam_channel::unbounded();
        let main = SessionAttachmentId::new(1);
        if routed {
            control.bind_view(HostedView::new(
                host.handle(),
                display.clone(),
                std::sync::Arc::new(std::sync::Mutex::new(
                    crate::attachment_routing::AttachmentRouting::new(main),
                )),
                display.clone(),
                main,
            ));
        }
        let result =
            crate::surface_client::follow_queue_operation(follow, &thread, &control, &display);
        std::fs::remove_dir(&path).unwrap();
        std::fs::rename(held, &path).unwrap();
        std::fs::write(marker, "").unwrap();
        let deadline = std::time::Instant::now() + timeout;
        loop {
            if let Some(terminal) = super::read_parent_snapshot(&thread)
                .unwrap()
                .operation_history
                .into_iter()
                .find(|entry| entry.operation_id == operation)
                .and_then(|entry| entry.terminal)
            {
                assert!(
                    matches!(
                        terminal.terminal,
                        orca_runtime::surface::OperationTerminal::Succeeded { .. }
                    ),
                    "refused interrupt must not stop worker: {:?}",
                    terminal.terminal
                );
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "worker never completed"
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        host.shutdown().unwrap();
        result.expect("the reader must not report a second error to its dispatcher");
        let shown: Vec<_> = events.try_iter().collect();
        if routed {
            let mut gate = MainDisplay::new();
            let limit = baseline.next_seq.get() + 32;
            let overflow_head =
                orca_runtime::surface::JsonlSurfaceCommitLedger::new(path, baseline)
                    .recover_batches()
                    .unwrap()
                    .committed
                    .into_iter()
                    .find(|batch| batch.cursor_after.next_seq.get() > limit)
                    .unwrap()
                    .cursor_after
                    .clone();
            let mut diagnostic_cursor = None;
            let mut ended = false;
            for event in shown {
                let mut must_pass = false;
                if let TuiEvent::SurfaceDelivery(delivery) = &event {
                    match &delivery.1 {
                        TuiEvent::Diagnostic(diagnostic) => {
                            must_pass = true;
                            assert!(
                                diagnostic
                                    .detail()
                                    .contains("typed TUI subscription gap requires SlowSubscriber")
                            );
                            assert_eq!(delivery.2.as_ref(), Some(&operation));
                            assert_eq!(delivery.0, overflow_head);
                            assert!(diagnostic_cursor.replace(delivery.0.clone()).is_none());
                        }
                        TuiEvent::SessionCompleted { status } => {
                            must_pass = true;
                            assert_eq!(delivery.2.as_ref(), Some(&operation));
                            assert_eq!(Some(&delivery.0), diagnostic_cursor.as_ref());
                            assert_eq!(status, "failed");
                            assert!(!ended);
                            ended = true;
                        }
                        _ => {}
                    }
                }
                let accepted = gate.send(event);
                assert!(!must_pass || accepted);
            }
            assert!(ended);
            assert_eq!(gate.state.status, crate::types::AppStatus::Idle);
            assert_eq!(
                gate.state
                    .transcript
                    .messages
                    .iter()
                    .filter(|row| matches!(
                        row,
                        crate::transcript_state::ChatMessage::Diagnostic(_)
                    ))
                    .count(),
                1
            );
            return;
        }
        assert_eq!(
            shown
                .iter()
                .filter(|event| matches!(event, TuiEvent::Error(_)))
                .count(),
            1
        );
        assert!(
            matches!(shown.last(),Some(TuiEvent::SessionCompleted{status}) if status=="failed")
        );
        let mut state = fresh_state();
        for event in shown {
            state.update(event);
        }
        assert_eq!(state.status, crate::types::AppStatus::Idle);
        assert_eq!(
            state
                .transcript
                .messages
                .iter()
                .filter(|message| matches!(
                    message,
                    crate::transcript_state::ChatMessage::Diagnostic(_)
                ))
                .count(),
            1
        );
    }

    fn overflow_delayed_reader(
        thread: &orca_runtime::runtime_host::RuntimeThreadHandle,
        capacity: u64,
    ) {
        use orca_runtime::surface::{DisplayText, SessionMetadataPatch};
        let mut revision = super::read_parent_snapshot(thread)
            .unwrap()
            .thread
            .metadata_revision;
        for index in 0..=capacity {
            revision = crate::surface_client::update_session_metadata(
                &thread.typed_surface(),
                revision,
                SessionMetadataPatch::SetTitle {
                    title: DisplayText::new(format!("gap {index}")),
                },
            )
            .unwrap()
            .metadata_revision;
        }
    }

    #[test]
    fn fix5_foregrounded_p_finalizes_once_after_backgrounding_p_then_q() {
        let fixture = ViewOnChild::start();
        let mut shown = MainDisplay::new();
        let (first, release_p) = background_turn(&fixture, &mut shown, "p");
        let (_, release_q) = background_turn(&fixture, &mut shown, "q");
        assert_eq!(shown.state.status, crate::types::AppStatus::Idle);
        let owner = fixture.parent.typed_surface();
        let control = fixture.control.clone();
        let (sender, events) = crossbeam_channel::unbounded();
        let task = first.task_id.unwrap();
        let worker = std::thread::spawn(move || {
            crate::surface_client::foreground_task(&owner, task.as_str(), &control, &sender)
        });
        assert!(
            fixture
                .control
                .wait_for_surface_active(std::time::Duration::from_secs(10))
        );
        std::fs::write(release_p, "").unwrap();
        worker.join().unwrap().unwrap();
        let mut finalized = 0;
        for event in events.try_iter() {
            let payload = event.clone().into_test_payload();
            assert!(!matches!(
                payload,
                TuiEvent::TurnStarted { .. } | TuiEvent::RuntimeTurnStarted { .. }
            ));
            let terminal = matches!(&event,TuiEvent::SurfaceDelivery(item) if item.2.as_ref()==Some(&first.operation_id) && matches!(&item.1,TuiEvent::SessionCompleted {status} if status=="success"));
            let previous = shown.state.last_completed_at;
            let accepted = shown.send(event);
            if terminal && accepted {
                assert_ne!(shown.state.last_completed_at, previous);
                assert!(shown.state.transcript.assistant_stream_tail.is_none());
                finalized += 1;
            }
        }
        std::fs::write(release_q, "").unwrap();
        fixture.shutdown();
        assert_eq!(finalized, 1, "P must pass both lifecycle gates");
        assert_eq!(shown.state.status, crate::types::AppStatus::Idle);
    }

    struct MainDisplay {
        route: std::sync::Arc<std::sync::Mutex<crate::attachment_routing::AttachmentRouting>>,
        state: crate::types::AppState,
    }

    impl MainDisplay {
        fn new() -> Self {
            let main = SessionAttachmentId::new(1);
            let mut state = fresh_state();
            state.active_session_attachment = Some(main);
            Self {
                route: std::sync::Arc::new(std::sync::Mutex::new(
                    crate::attachment_routing::AttachmentRouting::new(main),
                )),
                state,
            }
        }

        fn send(&mut self, event: TuiEvent) -> bool {
            let (sender, events) = crossbeam_channel::unbounded();
            self.route
                .lock()
                .unwrap()
                .route(&sender, SessionAttachmentId::new(1), event);
            self.apply(events)
        }

        fn apply(&mut self, events: crossbeam_channel::Receiver<TuiEvent>) -> bool {
            let mut accepted = false;
            for event in events.try_iter() {
                if let Some(event) =
                    crate::attachment_routing::accept_attached_tui_event(&mut self.state, event)
                        .unwrap()
                {
                    self.state.update(event);
                    accepted = true;
                }
            }
            accepted
        }

        fn reproject(&mut self, fixture: &ViewOnChild, snapshot: &super::SurfaceSnapshot) {
            let (sender, events) = crossbeam_channel::unbounded();
            let main = SessionAttachmentId::new(1);
            crate::attachment_routing::AttachmentRouting::switch_attachment_deferred(
                &self.route,
                &sender,
                main,
                Some(main),
            );
            super::project_returned_main(
                &fixture.parent,
                snapshot,
                main,
                &sender,
                &fixture.control,
                &self.route,
            )
            .unwrap();
            crate::attachment_routing::AttachmentRouting::release_deferred_parent_events(
                &self.route,
                &sender,
            );
            self.apply(events);
        }
    }

    fn background_turn(
        fixture: &ViewOnChild,
        shown: &mut MainDisplay,
        label: &str,
    ) -> (
        orca_runtime::surface::SurfaceBackgroundOperation,
        std::path::PathBuf,
    ) {
        background_turn_after(fixture, shown, label, false)
    }

    fn background_turn_after(
        fixture: &ViewOnChild,
        shown: &mut MainDisplay,
        label: &str,
        reproject: bool,
    ) -> (
        orca_runtime::surface::SurfaceBackgroundOperation,
        std::path::PathBuf,
    ) {
        let release = fixture._home.path().join(label);
        let prompt = format!("mock_stream_release_marker {}", release.display());
        let mut config = crate::test_support::test_run_config();
        config.cwd = Some(fixture._home.path().to_owned());
        let owner = fixture.parent.typed_surface();
        let control = fixture.control.clone();
        let (sender, events) = crossbeam_channel::unbounded();
        let worker = std::thread::spawn(move || {
            crate::surface_client::run(
                &owner,
                orca_runtime::runtime_host::HostedTurnRequest::new(prompt),
                config,
                &control,
                &sender,
            )
        });
        let mut started_owner = None;
        let id = loop {
            let event = events
                .recv_timeout(std::time::Duration::from_secs(10))
                .unwrap();
            if let TuiEvent::SurfaceDelivery(delivery) = &event
                && matches!(delivery.1, TuiEvent::TurnStarted { .. })
            {
                started_owner = delivery.2.clone();
            }
            let streamed = matches!(event.clone().into_test_payload(), TuiEvent::MessageDelta(_));
            shown.send(event);
            if streamed && let Some(owner) = started_owner.take() {
                break owner;
            }
        };
        let baseline = reproject.then(|| {
            use orca_runtime::surface::{NonEmptyVec, RuntimeSettingsPatch};
            let effort = super::read_parent_snapshot(&fixture.parent)
                .unwrap()
                .settings
                .effective
                .reasoning_effort;
            crate::surface_client::update_settings(
                &fixture.parent.typed_surface(),
                NonEmptyVec::try_new(vec![RuntimeSettingsPatch::SetReasoning { effort }]).unwrap(),
            )
            .unwrap();
            let snapshot = super::read_parent_snapshot(&fixture.parent).unwrap();
            shown.reproject(fixture, &snapshot);
            assert!(shown.state.lifecycle_cursor.as_ref().unwrap().live);
            snapshot.cursor.next_seq
        });
        let (actions, received) = crossbeam_channel::unbounded();
        crate::running_actions::handle_running_shortcut(
            crate::shortcuts::RunningShortcut::BackgroundCurrentTurn,
            &mut shown.state,
            &actions,
        );
        assert!(matches!(
            received.recv().unwrap(),
            crate::protocol::UserAction::BackgroundCurrentTurn
        ));
        assert!(fixture.control.request_background_current());
        assert!(
            matches!(worker.join().unwrap().unwrap(),crate::hosted_runtime::TuiHostedOperationOutcome::Turn{status} if status=="backgrounded")
        );
        let mut released = None;
        for event in events.try_iter() {
            if let TuiEvent::SurfaceDelivery(delivery) = &event
                && matches!(delivery.1, TuiEvent::OperationReleased)
            {
                released = Some(delivery.0.next_seq);
            }
            shown.send(event);
        }
        if let Some(head) = baseline {
            assert!(released.unwrap() < head);
        }
        let background = super::read_parent_snapshot(&fixture.parent)
            .unwrap()
            .background_operations
            .into_iter()
            .find(|op| op.operation_id == id)
            .unwrap();
        (background, release)
    }

    #[test]
    fn fix5_typed_transferred_settles_the_foreground_request() {
        use orca_runtime::surface::*;
        let fixture = ViewOnChild::start();
        let (background, marker) =
            background_turn(&fixture, &mut MainDisplay::new(), "transfer-fence");
        let interaction_id =
            SurfaceInteractionId::try_from_bytes(*uuid::Uuid::now_v7().as_bytes()).unwrap();
        let key = format!("{interaction_id:?}");
        let patch = InteractionPatch::Transferred {
            interaction_id,
            expected_revision: InteractionRevision::try_new(1).unwrap(),
            next_revision: InteractionRevision::try_new(2).unwrap(),
            background_fence: background.fence.clone(),
            route: SurfaceInteractionRoute::Unassigned {
                epoch: ResponseRouteEpoch::try_new(2).unwrap(),
            },
        };
        let settlement = crate::surface_client::forwarded_transfer_for_test(
            &background,
            patch,
            &fixture.control,
        );
        std::fs::write(marker, "").unwrap();
        fixture.shutdown();
        crate::attachment_routing::tests::assert_settlement_releases(&key, settlement);
    }

    #[test]
    fn fix5_cancelled_compact_after_background_p_takes_typing() {
        compact_after_background(true, false);
    }

    #[test]
    fn fix6_cancelled_compact_after_reprojected_handoff_takes_typing() {
        compact_after_background(true, true);
    }

    #[test]
    fn fix6_successful_compact_after_reprojected_handoff_ends_idle() {
        compact_after_background(false, true);
    }

    fn compact_after_background(cancelled: bool, reproject: bool) {
        use orca_runtime::runtime_host::{RuntimeHost, ThreadOperationExecutor};
        struct HoldCompact;
        impl ThreadOperationExecutor for HoldCompact {
            fn run_turn(
                &self,
                thread: &mut orca_runtime::thread::RuntimeThread,
                request: &orca_runtime::runtime_host::HostedTurnRequest,
                generation: &orca_runtime::runtime_host::GenerationContext,
                events: &mut orca_core::event_schema::EventFactory,
                writer: &mut (dyn std::io::Write + Send),
                cancel: &orca_core::cancel::CancelToken,
            ) -> std::io::Result<orca_runtime::runtime_host::ThreadOperationOutcome> {
                if request.operation_kind()
                    == &orca_runtime::runtime_host::HostedOperationKind::ManualCompaction
                {
                    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
                    while !cancel.is_cancelled() {
                        assert!(std::time::Instant::now() < deadline);
                        std::thread::sleep(std::time::Duration::from_millis(5));
                    }
                }
                RuntimeHost::default_executor_for_test()
                    .run_turn(thread, request, generation, events, writer, cancel)
            }
        }
        let fixture = if cancelled {
            ViewOnChild::with_host(
                || RuntimeHost::start_with_executor(std::sync::Arc::new(HoldCompact)).unwrap(),
                |_| {},
            )
        } else {
            ViewOnChild::start()
        };
        let mut shown = MainDisplay::new();
        let (first, release) = background_turn_after(&fixture, &mut shown, "finish-p", reproject);
        std::fs::write(release, "").unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while !crate::surface_client::snapshot_operation_is_terminal(
            &super::read_parent_snapshot(&fixture.parent).unwrap(),
            &first.operation_id,
        ) {
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        let thread = fixture.parent.typed_surface();
        let control = fixture.control.clone();
        let (sender, events) = crossbeam_channel::unbounded();
        let worker = std::thread::spawn(move || {
            crate::surface_client::manual_compact(&thread, &control, &sender)
        });
        loop {
            let event = events
                .recv_timeout(std::time::Duration::from_secs(10))
                .unwrap();
            shown.send(event);
            if shown.state.status == crate::types::AppStatus::Compacting {
                break;
            }
        }
        if cancelled {
            assert!(fixture.control.interrupt_current().unwrap());
        }
        worker.join().unwrap().unwrap();
        let mut accepted = false;
        let mut compacted = false;
        for event in events.try_iter() {
            let terminal = matches!(&event,TuiEvent::SurfaceDelivery(item) if item.2.is_some() && matches!(&item.1,TuiEvent::SessionCompleted{status} if status== if cancelled {"cancelled"} else {"success"}));
            let completion = matches!(&event,TuiEvent::SurfaceDelivery(item) if item.2.is_some() && matches!(item.1,TuiEvent::Compacted{..}));
            let delivered = shown.send(event);
            compacted |= completion && delivered;
            accepted |= terminal && delivered;
        }
        fixture.shutdown();
        assert!(accepted, "the /compact terminal must pass both gates");
        if !cancelled {
            assert!(compacted, "owned Compacted was not accepted");
        }
        crate::status_key_actions::tests::assert_idle_takes_typing(&mut shown.state);
    }

    #[test]
    fn fix6_return_after_follow_projection_error_accepts_a_startless_terminal() {
        use orca_runtime::prompt_queue::{PromptQueueAction, PromptQueueInput};
        let fixture = ViewOnChild::start();
        let marker = fixture._home.path().join("orphan");
        let (sender, follows) = std::sync::mpsc::channel();
        fixture.parent.set_prompt_queue_surface_observer(
            std::sync::Arc::new(|_: &orca_core::event_schema::EventEnvelope| Ok(())),
            sender,
        );
        fixture
            .parent
            .prompt_queue(PromptQueueAction::Add {
                input: PromptQueueInput::text(format!(
                    "mock_stream_release_marker {}",
                    marker.display()
                )),
            })
            .unwrap();
        let mut follow = follows
            .recv_timeout(std::time::Duration::from_secs(10))
            .unwrap();
        std::sync::Arc::make_mut(&mut follow.baseline.snapshot)
            .cursor
            .next_seq = orca_runtime::surface::SequenceNumber::new(1000);
        let (output, _events) = crossbeam_channel::unbounded();
        let err = crate::surface_client::follow_queue_operation(
            follow,
            &fixture.parent,
            &fixture.control,
            &output,
        )
        .unwrap_err();
        assert!(err.to_string().contains("CursorGap"), "{err}");
        let snapshot = fixture.wait_for(|snapshot| {
            (!snapshot.assistant_streams.is_empty() && snapshot.foreground_operation.is_some())
                .then_some(snapshot)
        });
        let mut shown = MainDisplay::new();
        shown.reproject(&fixture, &snapshot);
        std::fs::write(marker, "").unwrap();
        fixture.shutdown();
        let mut cursor = snapshot.cursor;
        cursor.next_seq = orca_runtime::surface::SequenceNumber::new(cursor.next_seq.get() + 1);
        let other = orca_runtime::surface::SurfaceOperationId::try_from_bytes(
            *uuid::Uuid::now_v7().as_bytes(),
        )
        .unwrap();
        assert!(
            !shown.state.lifecycle_cursor.as_ref().unwrap().live,
            "reprojection revived the absent reader"
        );
        assert!(
            shown.send(
                TuiEvent::SessionCompleted {
                    status: "success".into()
                }
                .at_operation_cursor(true, &cursor, &other)
            )
        );
    }

    #[test]
    fn fix6_closing_side_restores_mains_approval_turn_and_reply_once() {
        use crate::hosted_side::{HostedSideAction, handle_hosted_side_action};
        let fixture = ViewOnChild::start();
        let mut shown = MainDisplay::new();
        let main = SessionAttachmentId::new(1);
        let (root, displayed) = crossbeam_channel::unbounded();
        let mut attachment = main;
        let mut thread = Some(fixture.parent.clone());
        let mut sender = root.clone();
        let mut side = None;
        let mut config = crate::test_support::test_run_config();
        config.cwd = Some(fixture._home.path().to_owned());
        let config = std::sync::Arc::new(std::sync::Mutex::new(config));
        let routing = shown.route.clone();
        let mut action = |action| {
            handle_hosted_side_action(
                action,
                &mut thread,
                &mut side,
                &fixture.host.handle(),
                &config,
                &Default::default(),
                &root,
                &mut sender,
                &mut attachment,
                &routing,
                &fixture.control,
                &Default::default(),
            )
        };
        action(HostedSideAction::Start { prompt: None });
        shown.apply(displayed.clone());
        let witness = fixture._home.path().join("witness.txt");
        std::fs::write(&witness, "before").unwrap();
        let marker = fixture._home.path().join("side-approval");
        let events = fixture.enqueue(format!("mock_stream_tool_release_marker {}",serde_json::json!({"marker":marker,"toolPrompt":"edit witness.txt :: before => after","retainText":true})));
        std::fs::write(marker, "").unwrap();
        let request = loop {
            let event = events
                .recv_timeout(std::time::Duration::from_secs(10))
                .unwrap();
            routing.lock().unwrap().route(&root, main, event.clone());
            if matches!(&event,TuiEvent::SurfaceDelivery(item) if matches!(item.1,TuiEvent::ApprovalNeeded{..}))
            {
                break event;
            }
        };
        shown.apply(displayed.clone());
        let snapshot = super::read_parent_snapshot(&fixture.parent).unwrap();
        let turn = snapshot
            .foreground_operation
            .unwrap()
            .generations
            .last()
            .unwrap()
            .logical_turn_id
            .to_string();
        action(HostedSideAction::Close);
        routing.lock().unwrap().route(&root, main, request);
        let mut approvals = 0;
        for event in displayed.try_iter() {
            if let Some(event) =
                crate::attachment_routing::accept_attached_tui_event(&mut shown.state, event)
                    .unwrap()
            {
                approvals += usize::from(matches!(event, TuiEvent::ApprovalNeeded { .. }));
                shown.state.update(event);
            }
        }
        assert_eq!(approvals, 1);
        assert_eq!(shown.state.status, crate::types::AppStatus::WaitingApproval);
        assert_eq!(shown.state.runtime_turn_id.as_deref(), Some(turn.as_str()));
        let key = shown
            .state
            .approval_dialog
            .as_ref()
            .unwrap()
            .interaction
            .clone()
            .unwrap();
        let prefix = "Mock slow tool stream started.";
        assert_eq!(
            format!("{:?}", shown.state.transcript.messages)
                .matches(prefix)
                .count(),
            1
        );
        assert!(
            fixture
                .control
                .respond_surface_interaction(
                    &key,
                    &crate::protocol::TuiInteractionResponse::Approval(false)
                )
                .unwrap()
        );
        fixture.wait_for(|snapshot| {
            snapshot
                .operation_history
                .iter()
                .any(|op| op.terminal.is_some())
                .then_some(())
        });
        assert_eq!(std::fs::read_to_string(witness).unwrap(), "before");
        fixture.shutdown();
    }

    #[test]
    fn fix5_drain_error_releases_its_owner_for_a_startless_terminal() {
        let fixture = ViewOnChild::start();
        let marker = fixture._home.path().join("fail-drain");
        let path = orca_runtime::history::SessionStore::new()
            .load_session(fixture.parent.thread_id())
            .unwrap()
            .path;
        let mut config = crate::test_support::test_run_config();
        config.cwd = Some(fixture._home.path().to_owned());
        let owner = fixture.parent.typed_surface();
        let control = fixture.control.clone();
        let (sender, events) = crossbeam_channel::unbounded();
        let prompt = format!("mock_stream_release_marker {}", marker.display());
        let worker = std::thread::spawn(move || {
            crate::surface_client::run(
                &owner,
                orca_runtime::runtime_host::HostedTurnRequest::new(prompt),
                config,
                &control,
                &sender,
            )
        });
        let mut shown = MainDisplay::new();
        loop {
            let event = events
                .recv_timeout(std::time::Duration::from_secs(10))
                .unwrap();
            let prefix = matches!(event.clone().into_test_payload(), TuiEvent::MessageDelta(_));
            shown.send(event);
            if prefix {
                break;
            }
        }
        assert_eq!(shown.state.status, crate::types::AppStatus::Running);
        orca_runtime::surface::JsonlSurfaceCommitLedger::inject_terminal_append_failure_once(path);
        std::fs::write(marker, "").unwrap();
        assert!(
            worker
                .join()
                .unwrap()
                .err()
                .expect("failed drain")
                .to_string()
                .contains("requires recovery")
        );
        for event in events.try_iter() {
            shown.send(event);
        }
        assert!(shown.state.last_completed_at.is_none());
        let cursor = super::read_parent_snapshot(&fixture.parent).unwrap().cursor;
        let other = orca_runtime::surface::SurfaceOperationId::try_from_bytes(
            *uuid::Uuid::now_v7().as_bytes(),
        )
        .unwrap();
        fixture.control.unbind_view();
        drop(fixture.view.close());
        fixture.child.shutdown().unwrap();
        assert!(fixture.parent.shutdown().is_err());
        assert!(fixture.host.shutdown().is_err());
        assert!(
            shown.send(
                TuiEvent::SessionCompleted {
                    status: "success".into()
                }
                .at_operation_cursor(true, &cursor, &other)
            )
        );
        assert!(shown.state.last_completed_at.is_some());
    }

    #[test]
    fn fix4_foregrounded_live_turn_ends_without_another_start() {
        use crate::surface_client::{foreground_task, run};
        use orca_runtime::runtime_host::HostedTurnRequest;
        use orca_runtime::surface::SurfaceOperationId;
        use std::time::Duration;
        let fixture = ViewOnChild::start();
        let marker = fixture._home.path().join("foreground-release");
        let mut config = crate::test_support::test_run_config();
        config.cwd = Some(fixture._home.path().to_owned());
        let owner = fixture.parent.typed_surface();
        let control = fixture.control.clone();
        let (sender, visible) = crossbeam_channel::unbounded();
        let prompt = format!("mock_stream_release_marker {}", marker.display());
        let worker = std::thread::spawn(move || {
            run(
                &owner,
                HostedTurnRequest::new(prompt),
                config,
                &control,
                &sender,
            )
        });
        let timeout = Duration::from_secs(10);
        while !matches!(
            visible.recv_timeout(timeout).unwrap().into_test_payload(),
            TuiEvent::MessageDelta(_)
        ) {}
        assert!(fixture.control.request_background_current());
        assert!(
            matches!(worker.join().unwrap().unwrap(), crate::hosted_runtime::TuiHostedOperationOutcome::Turn {status} if status=="backgrounded")
        );
        let snapshot = super::read_parent_snapshot(&fixture.parent).unwrap();
        let task = snapshot.background_operations[0]
            .task_id
            .as_ref()
            .unwrap()
            .as_str()
            .to_owned();
        let previous =
            SurfaceOperationId::try_from_bytes(*uuid::Uuid::now_v7().as_bytes()).unwrap();
        let mut state = fresh_state();
        state.update(
            TuiEvent::TurnStarted {
                turn: 1,
                task: None,
                started_at_ms: None,
            }
            .at_operation_cursor(true, &snapshot.cursor, &previous),
        );
        state.update(
            TuiEvent::SessionCompleted {
                status: "success".into(),
            }
            .at_operation_cursor(true, &snapshot.cursor, &previous),
        );
        state.set_status(crate::types::AppStatus::Running);
        let owner = fixture.parent.typed_surface();
        let control = fixture.control.clone();
        let (sender, events) = crossbeam_channel::unbounded();
        let foreground =
            std::thread::spawn(move || foreground_task(&owner, &task, &control, &sender));
        assert!(fixture.control.wait_for_surface_active(timeout));
        std::fs::write(marker, "").unwrap();
        foreground.join().unwrap().unwrap();
        let mut ended = false;
        for event in events.try_iter() {
            if let TuiEvent::SurfaceDelivery(item) = &event {
                assert!(!matches!(
                    item.1,
                    TuiEvent::TurnStarted { .. } | TuiEvent::RuntimeTurnStarted { .. }
                ));
                ended |= item.2.is_some()
                    && matches!(&item.1,TuiEvent::SessionCompleted{status} if status=="success");
            }
            state.update(event);
        }
        fixture.shutdown();
        assert!(ended);
        assert_eq!(state.status, crate::types::AppStatus::Idle);
    }

    #[test]
    fn a_delayed_gapped_queue_reader_does_not_block_the_next_follow() {
        delayed_reader_does_not_block_the_next_follow(true, false);
    }

    #[test]
    fn fix4_delayed_healthy_reader_delivers_everything_after_the_second_finishes() {
        delayed_reader_does_not_block_the_next_follow(false, false);
    }

    #[test]
    fn fix5_gap_read_failure_keeps_the_successful_receipt() {
        delayed_reader_does_not_block_the_next_follow(true, true);
    }

    fn delayed_reader_does_not_block_the_next_follow(gap: bool, fail_read: bool) {
        use orca_runtime::{
            prompt_queue::{PromptQueueAction, PromptQueueInput},
            runtime_host::RuntimeHost,
        };
        use std::{
            sync::{Arc, mpsc},
            time::Duration,
        };
        let timeout = Duration::from_secs(10);
        let home = crate::test_support::isolate_orca_home();
        let host = RuntimeHost::start_with_subscriber_limit_for_test(64).unwrap();
        let mut config = crate::test_support::test_run_config();
        config.history_mode = orca_core::config::HistoryMode::Record;
        config.cwd = Some(home.path().to_owned());
        let thread = host.start_thread(config, "two follows").unwrap();
        let (send, follows) = mpsc::channel();
        thread.set_prompt_queue_surface_observer(
            Arc::new(|_: &orca_core::event_schema::EventEnvelope| Ok(())),
            send,
        );
        let (start, started) = mpsc::channel();
        let (release, gate) = crossbeam_channel::bounded(1);
        let (finish, finished) = mpsc::channel();
        let (display, events) = crossbeam_channel::unbounded();
        let ordinal = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let owner = thread.clone();
        let control = TuiSurfaceTaskControl::isolated_for_test();
        let dispatcher = std::thread::spawn(move || {
            crate::hosted_session::dispatch_queue_follows(
                follows,
                move |follow| {
                    let index = ordinal.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    if index == 0 {
                        start.send(follow.operation.clone()).unwrap();
                        gate.recv_timeout(timeout).expect("release first reader");
                    }
                    crate::surface_client::follow_queue_operation_with_read(
                        follow,
                        &owner,
                        &control,
                        &display,
                        |thread| {
                            if fail_read && index == 0 {
                                Err(std::io::Error::other("final snapshot unavailable"))
                            } else {
                                crate::surface_client::read_snapshot(thread)
                            }
                        },
                    )
                    .unwrap();
                    finish.send(index).unwrap();
                },
                &crossbeam_channel::unbounded().0,
            );
        });
        let add = |prompt: &str| {
            thread
                .prompt_queue(PromptQueueAction::Add {
                    input: PromptQueueInput::text(prompt),
                })
                .unwrap()
        };
        let marker = home.path().join("finish-first");
        add(&format!("mock_stream_release_marker {}", marker.display()));
        let first = started.recv_timeout(timeout).unwrap();
        if gap {
            overflow_delayed_reader(&thread, 64);
        }
        std::fs::write(marker, "").unwrap();
        let deadline = std::time::Instant::now() + timeout;
        while !crate::surface_client::snapshot_operation_is_terminal(
            &super::read_parent_snapshot(&thread).unwrap(),
            &first,
        ) {
            assert!(
                std::time::Instant::now() < deadline,
                "first operation did not end"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        add("mock_stream_delay_ms 1");
        let shown = || {
            let batch = events.try_iter().collect::<Vec<_>>();
            let terminals = batch
                .iter()
                .filter(
                    |event| matches!(event,TuiEvent::SessionCompleted{status} if status=="success"),
                )
                .count();
            let text: String = batch
                .iter()
                .filter_map(|event| match event {
                    TuiEvent::MessageDelta(text) => Some(text.as_str()),
                    _ => None,
                })
                .collect();
            let gaps = batch.iter().filter(|event| matches!(event, TuiEvent::Error(message) if message == "typed TUI subscription gap requires SlowSubscriber")).count();
            if fail_read && gaps == 1 {
                assert_eq!(batch.iter().filter(|event|matches!(event,TuiEvent::Error(message) if message.contains("final snapshot unavailable"))).count(),1);
                assert!(!batch.iter().any(
                    |event| matches!(event,TuiEvent::SessionCompleted {status} if status=="failed")
                ));
            }
            (terminals, text, gaps)
        };
        let index = finished
            .recv_timeout(timeout)
            .expect("second terminal while first reader held");
        let (terminals, second_text, gaps) = shown();
        assert_eq!((index, terminals, gaps), (1, 1, 0));
        assert_eq!(
            second_text,
            "Mock slow stream started.Mock slow stream completed."
        );
        release.send(()).unwrap();
        let index = finished
            .recv_timeout(timeout)
            .expect("first reader finishes after release");
        let (terminals, text, gaps) = shown();
        assert_eq!((index, terminals, gaps), (0, 1, usize::from(gap)));
        if !gap {
            assert_eq!(
                text,
                "Mock release-marker stream started.Mock release-marker stream completed."
            );
        }
        assert_eq!(
            text.matches("Mock release-marker stream completed.")
                .count(),
            usize::from(!fail_read),
            "{text}"
        );
        host.shutdown().unwrap();
        dispatcher.join().unwrap();
    }

    #[test]
    fn queued_terminal_append_failure_ends_the_live_and_returned_row_until_cold_resume() {
        use orca_runtime::{
            history::SessionStore,
            prompt_queue::{PromptQueueAction, PromptQueueInput},
            runtime_host::RuntimeHost,
            surface::{JsonlSurfaceCommitLedger, OperationPhase},
        };
        let fixture = ViewOnChild::start();
        let id = fixture.parent.thread_id().to_owned();
        let path = SessionStore::new().load_session(&id).unwrap().path;
        let marker = fixture._home.path().join("fail-terminal");
        let events = fixture.enqueue(format!("mock_stream_release_marker {}", marker.display()));
        let mut state = fresh_state();
        loop {
            let event = events
                .recv_timeout(std::time::Duration::from_secs(10))
                .unwrap();
            let opened = matches!(&event, TuiEvent::SurfaceDelivery(item) if matches!(item.1,TuiEvent::MessageDelta(_)));
            state.update(event);
            if opened {
                break;
            }
        }
        assert_eq!(state.status, crate::types::AppStatus::Running);
        JsonlSurfaceCommitLedger::inject_terminal_append_failure_once(path);
        let second = "held behind recovery";
        fixture
            .parent
            .prompt_queue(PromptQueueAction::Add {
                input: PromptQueueInput::text(second),
            })
            .unwrap();
        std::fs::write(marker, "").unwrap();
        loop {
            let event = events
                .recv_timeout(std::time::Duration::from_secs(10))
                .unwrap();
            assert!(
                !matches!(&event,TuiEvent::SurfaceDelivery(item) if matches!(item.1, TuiEvent::SessionCompleted{ .. }))
            );
            let failed = matches!(&event, TuiEvent::SurfaceDelivery(item) if matches!(&item.1,TuiEvent::TerminalRecoveryNeeded(message) if message=="typed TUI terminal commit requires recovery"));
            state.update(event);
            if failed {
                break;
            }
        }
        for mut shown in [state, returned_state(&fixture)] {
            let frame = crate::test_support::frame_string(&mut shown, 120, 40);
            assert_eq!(shown.status, crate::types::AppStatus::Idle, "{frame}");
            assert_eq!(frame.matches("requires recovery").count(), 1, "{frame}");
        }
        let snapshot = super::read_parent_snapshot(&fixture.parent).unwrap();
        let failed = snapshot.foreground_operation.unwrap();
        assert!(
            matches!(failed.phase, OperationPhase::Finalizing { .. }) && failed.terminal.is_none()
        );
        let queue = fixture
            .parent
            .prompt_queue(PromptQueueAction::List)
            .unwrap();
        assert!(queue.items.iter().any(|item| item.input.text == second));
        assert!(
            !queue
                .running_item()
                .is_some_and(|item| item.input.text == second)
        );
        fixture.control.unbind_view();
        drop(fixture.view.close());
        fixture.child.shutdown().unwrap();
        assert!(fixture.parent.shutdown().is_err());
        assert!(fixture.host.shutdown().is_err());
        drop((fixture.parent, fixture.child, fixture.view, fixture.control));
        let host = RuntimeHost::start().unwrap();
        let mut config = crate::test_support::test_run_config();
        config.cwd = Some(fixture._home.path().to_owned());
        config.history_mode = orca_core::config::HistoryMode::Resume(id);
        let resumed = host.start_thread(config, "cold resume").unwrap();
        assert!(
            super::read_parent_snapshot(&resumed)
                .unwrap()
                .operation_history
                .iter()
                .any(|op| op.operation_id == failed.operation_id && op.terminal.is_some())
        );
        let control = TuiSurfaceTaskControl::isolated_for_test();
        let (sender, visible) = crossbeam_channel::unbounded();
        crate::hosted_session::announce_runtime_ready(&resumed, &sender, &control);
        let fresh = "fresh queued message after recovery";
        let queue = resumed
            .prompt_queue(PromptQueueAction::Add {
                input: PromptQueueInput::text(fresh),
            })
            .unwrap();
        let fresh_turn = queue
            .items
            .iter()
            .find(|item| item.input.text == fresh)
            .unwrap()
            .client_user_message_id
            .turn_id();
        if queue.paused {
            resumed
                .prompt_queue(PromptQueueAction::Start {
                    expected_revision: queue.revision,
                })
                .unwrap();
        }
        while !matches!(visible.recv_timeout(std::time::Duration::from_secs(10)).unwrap(), TuiEvent::RuntimeTurnStarted {turn_id, ..} if turn_id == fresh_turn.as_str())
        {
        }
        while !matches!(visible.recv_timeout(std::time::Duration::from_secs(10)).unwrap(), TuiEvent::SessionCompleted {status} if status=="success")
        {
        }
        host.shutdown().unwrap();
    }

    #[test]
    fn another_attachment_cannot_background_a_live_followed_turn() {
        use orca_runtime::surface::{
            AttachResult, BackgroundTarget, FreshAttachRequest, SurfaceAttachmentRole,
            SurfaceCapability, SurfaceClientCommandError, SurfaceRequestId,
        };
        let fixture = ViewOnChild::start();
        let marker = fixture._home.path().join("finish-provider");
        let events = fixture.enqueue(format!("mock_stream_release_marker {}", marker.display()));
        let next = || {
            events
                .recv_timeout(std::time::Duration::from_secs(10))
                .unwrap()
        };
        while !matches!(next(),TuiEvent::SurfaceDelivery(item) if matches!(&item.1,TuiEvent::MessageDelta(text) if text.contains("started")))
        {
        }
        let surface = fixture.parent.surface();
        let AttachResult::FreshAttached { attachment } = surface.attach_fresh(FreshAttachRequest {
            request_id: SurfaceRequestId::new(),
            role: SurfaceAttachmentRole::Tui,
            requested_capabilities: [
                SurfaceCapability::ReadSnapshot,
                SurfaceCapability::ControlBoundOperation,
            ]
            .into(),
            interaction_capabilities: Default::default(),
        }) else {
            panic!("control attachment")
        };
        let fence = attachment
            .baseline
            .snapshot
            .foreground_operation
            .as_ref()
            .unwrap()
            .generations
            .last()
            .unwrap()
            .fence
            .clone();
        assert!(matches!(
            attachment.client.transfer_background(
                SurfaceRequestId::new(),
                BackgroundTarget::ActiveGeneration {
                    fence: fence.clone()
                }
            ),
            Err(SurfaceClientCommandError::RuntimeUnavailable)
        ));
        let snapshot = super::read_parent_snapshot(&fixture.parent).unwrap();
        assert_eq!(
            snapshot.foreground_operation.unwrap().operation_id,
            fence.operation_id
        );
        assert!(snapshot.background_operations.is_empty());
        super::detach_child_surface(&surface, &attachment.client);
        std::fs::write(marker, "").unwrap();
        while !matches!(next(), TuiEvent::SurfaceDelivery(item) if matches!(&item.1,TuiEvent::SessionCompleted{status} if status=="success"))
        {
        }
        fixture.shutdown();
    }

    #[test]
    fn failed_queued_turn_is_shown_once_after_return() {
        use crate::attachment_routing::{AttachmentRouting, accept_attached_tui_event};
        let fixture = ViewOnChild::start();
        let parent = SessionAttachmentId::new(1);
        let routing = std::sync::Arc::new(std::sync::Mutex::new(AttachmentRouting::new(parent)));
        let (root, displayed) = crossbeam_channel::unbounded();
        AttachmentRouting::switch_attachment(&routing, &root, parent.next(), Some(parent), false);
        let events = fixture.enqueue("mock_stream_closed_always queued-failure");
        let mut diagnostic = None;
        let mut start = None;
        loop {
            let event = events
                .recv_timeout(std::time::Duration::from_secs(10))
                .unwrap();
            let terminal = matches!(&event,TuiEvent::SurfaceDelivery(item) if matches!(&item.1,TuiEvent::SessionCompleted{..}));
            if matches!(&event,TuiEvent::SurfaceDelivery(item) if matches!(item.1,TuiEvent::RuntimeTurnStarted{..}))
            {
                start = Some(event.clone());
            }
            if matches!(&event,TuiEvent::SurfaceDelivery(item) if matches!(item.1,TuiEvent::Diagnostic(_)))
            {
                diagnostic = Some(event.clone());
            }
            routing.lock().unwrap().route(&root, parent, event);
            if terminal {
                break;
            }
        }
        let diagnostic = diagnostic.expect("committed terminal diagnostic");
        let title = match &diagnostic {
            TuiEvent::SurfaceDelivery(item) => match &item.1 {
                TuiEvent::Diagnostic(diagnostic) => diagnostic.title(),
                _ => unreachable!(),
            },
            _ => unreachable!(),
        };
        let snapshot = super::snapshot_for_return(&routing, &root, parent, || {
            super::read_parent_snapshot(&fixture.parent)
        })
        .unwrap();
        super::project_returned_main(
            &fixture.parent,
            &snapshot,
            parent,
            &root,
            &fixture.control,
            &routing,
        )
        .unwrap();
        AttachmentRouting::release_deferred_parent_events(&routing, &root);
        routing.lock().unwrap().route(&root, parent, diagnostic);
        routing
            .lock()
            .unwrap()
            .route(&root, parent, start.expect("committed logical start"));
        let (actions, _) = crossbeam_channel::unbounded();
        let mut state =
            crate::types::AppState::new(actions, "test".into(), "mock".into(), "/tmp".into());
        for event in displayed.try_iter() {
            if let Ok(Some(event)) = accept_attached_tui_event(&mut state, event) {
                state.update(event);
            }
        }
        let frame = crate::test_support::frame_string(&mut state, 120, 40);
        assert_eq!(frame.matches(title).count(), 1, "{frame}");
        assert_eq!(state.status, crate::types::AppStatus::Idle);
        fixture.shutdown();
    }

    fn self_started_main(shutdown: bool) {
        use orca_runtime::surface::{CancelReason, OperationTerminal};
        let fixture = ViewOnChild::start();
        let events = fixture.enqueue("mock_stream_delay_ms 30000");
        let running = fixture.wait_for(|snapshot| {
            (!snapshot.assistant_streams.is_empty())
                .then_some(snapshot.foreground_operation)?
                .filter(|op| op.terminal.is_none())
        });
        fixture.bind_main_controller();
        assert!(!fixture.child.is_busy());
        if shutdown {
            fixture.control.shutdown();
        } else {
            let (send, actions) = crossbeam_channel::unbounded();
            let mut state = crate::types::AppState::new(
                send.clone(),
                "test".into(),
                "mock".into(),
                "/tmp".into(),
            );
            state.update(TuiEvent::ChildFocusChanged {
                task_id: Some("child".into()),
            });
            let main = SessionAttachmentId::new(1);
            let routing = std::sync::Arc::new(std::sync::Mutex::new(
                crate::attachment_routing::AttachmentRouting::new(main),
            ));
            let (root, display) = crossbeam_channel::unbounded();
            crate::attachment_routing::AttachmentRouting::switch_attachment(
                &routing,
                &root,
                SessionAttachmentId::new(2),
                Some(main),
                false,
            );
            while state.main_behind_child != Some(crate::types::SideParentStatus::Running) {
                let event = events
                    .recv_timeout(std::time::Duration::from_secs(5))
                    .unwrap();
                routing.lock().unwrap().route(&root, main, event);
                for event in display.try_iter() {
                    if let TuiEvent::SideParentStatusChanged(_) = event {
                        state.update(event);
                    }
                }
            }
            assert!(
                crate::test_support::frame_string(&mut state, 120, 40).contains("Main is running")
            );
            crate::global_actions::handle_global_shortcut(
                crate::shortcuts::GlobalShortcut::Cancel,
                &mut state,
                &send,
                || Ok(()),
            )
            .unwrap();
            assert!(matches!(
                actions.try_recv(),
                Ok(crate::protocol::UserAction::Interrupt)
            ));
            assert!(state.last_ctrl_c.is_none());
            assert!(fixture.control.interrupt_current().unwrap());
        }
        let terminal_for_turn = |snapshot: super::SurfaceSnapshot| {
            snapshot
                .operation_history
                .into_iter()
                .chain(snapshot.foreground_operation)
                .find(|op| op.operation_id == running.operation_id)?
                .terminal
        };
        let terminal = if shutdown {
            terminal_for_turn(super::read_parent_snapshot(&fixture.parent).unwrap())
                .expect("shutdown returns after the queued turn ends")
        } else {
            fixture.wait_for(terminal_for_turn)
        };
        assert_eq!(
            terminal.terminal,
            OperationTerminal::Cancelled {
                reason: CancelReason::User
            }
        );
        assert!(fixture.parent.is_available());
        fixture.shutdown();
    }

    #[test]
    fn ctrl_c_in_an_agents_view_interrupts_a_running_main() {
        self_started_main(false);
    }

    #[test]
    fn shutdown_ends_a_turn_main_started_by_itself() {
        self_started_main(true);
    }

    #[test]
    fn a_transcript_read_from_an_agents_view_asks_mains_thread() {
        use crate::protocol::{TaskTranscriptRequest, TaskTranscriptResult};
        let fixture = ViewOnChild::configured(|config| {
            config.approval_mode = orca_core::approval_types::ApprovalMode::FullAuto
        });
        let _events = fixture.enqueue("subagent async say hello");
        let request = fixture.wait_for(|snapshot| {
            let task = snapshot.tasks.iter().find(|task| {
                task.task_type == orca_runtime::surface::SurfaceTaskType::Subagent
                    && task.status == orca_runtime::surface::SurfaceTaskStatus::Completed
            })?;
            Some(TaskTranscriptRequest {
                task_id: task.task_id.as_str().to_string(),
                expected_revision: task.revision.get(),
            })
        });
        assert!(
            matches!(crate::surface_client::read_task_transcript(&fixture.parent.typed_surface(), &request), TaskTranscriptResult::Found(record) if !record.items.is_empty())
        );
        fixture.bind_main_controller();
        let result = fixture.control.read_task_transcript(&request);
        fixture.shutdown();
        assert!(
            matches!(&result, Some(TaskTranscriptResult::Found(record)) if record.task_id.as_str() == request.task_id && !record.items.is_empty()),
            "{result:?}"
        );
    }

    #[test]
    fn main_lookup_stays_on_main_during_a_visit_and_after_return() {
        let fixture = ViewOnChild::start();
        fixture.bind_main_controller();
        assert_eq!(
            fixture.control.main_runtime().unwrap().thread_id(),
            fixture.parent.thread_id()
        );
        fixture
            .view
            .handle(super::HostedChildAction::Return, &fixture.control);
        assert_eq!(
            fixture.control.runtime_thread().unwrap().thread_id(),
            fixture.parent.thread_id()
        );
        let owner = fixture.control.main_runtime().unwrap();
        assert_eq!(owner.thread_id(), fixture.parent.thread_id());
        fixture.shutdown();
    }

    #[test]
    fn a_stop_from_an_agents_view_reaches_mains_task() {
        use orca_runtime::surface::{SurfaceTaskStatus, SurfaceTaskType};
        let fixture = ViewOnChild::configured(|config| {
            config.approval_mode = orca_core::approval_types::ApprovalMode::FullAuto
        });
        let _events = fixture.enqueue("subagent async mock_stream_delay_ms 30000");
        let task = fixture.wait_for(|snapshot| {
            snapshot.tasks.into_iter().find(|task| {
                task.task_type == SurfaceTaskType::Subagent
                    && task.status == SurfaceTaskStatus::Running
            })
        });
        fixture.bind_main_controller();
        let (sender, screen) = crossbeam_channel::unbounded();
        let (actions, source) = crossbeam_channel::unbounded();
        let (_dispatcher, _backlog) = crate::action_dispatcher::TuiActionDispatcher::spawn(
            source,
            sender,
            fixture.control.clone(),
            4,
            4,
        )
        .unwrap();
        actions
            .send(crate::protocol::UserAction::stop_task(
                task.task_id.as_str().into(),
            ))
            .unwrap();
        let projection = loop {
            match fixture
                .events
                .recv_timeout(std::time::Duration::from_secs(5))
                .unwrap()
            {
                TuiEvent::SurfaceProjectionSynced(projection)
                    if projection
                        .workflow_tasks
                        .iter()
                        .any(|row| row.id == task.task_id.as_str()) =>
                {
                    break projection;
                }
                TuiEvent::Notice(text) => panic!("stop notice went to main: {text}"),
                _ => (),
            }
        };
        let label = crate::background_tasks::task_notice_label(
            &projection.workflow_tasks,
            task.task_id.as_str(),
        );
        assert!(
            matches!(screen.recv_timeout(std::time::Duration::from_secs(5)).unwrap(), TuiEvent::Notice(text) if text==format!("Stopping {label}."))
        );
        assert!(
            !screen
                .try_iter()
                .any(|event| matches!(event, TuiEvent::SurfaceProjectionSynced(_)))
        );
        fixture.wait_for(|snapshot| {
            snapshot.tasks.into_iter().find(|row| {
                row.task_id == task.task_id
                    && matches!(
                        row.status,
                        SurfaceTaskStatus::Stopped | SurfaceTaskStatus::Cancelled
                    )
            })
        });
        actions
            .send(crate::protocol::UserAction::stop_task(
                task.task_id.as_str().into(),
            ))
            .unwrap();
        let notice = screen
            .recv_timeout(std::time::Duration::from_secs(5))
            .unwrap();
        assert!(
            matches!(notice,TuiEvent::Notice(ref text) if text==&format!("{label} had already finished.")),
            "{notice:?}"
        );
        fixture.shutdown();
    }

    #[test]
    fn mcp_from_an_agents_view_lists_mains_servers() {
        let fixture = ViewOnChild::configured(|config| {
            config
                .mcp_servers
                .push(orca_core::mcp_types::McpServerConfig {
                    name: "archive".into(),
                    command: Some("never-launched".into()),
                    disabled: true,
                    ..Default::default()
                })
        });
        fixture.bind_main_controller();
        let Some(crate::prestart_mcp::McpServers::Thread(thread)) = fixture.control.mcp_servers()
        else {
            panic!("no thread")
        };
        let names: Vec<_> = super::read_parent_snapshot(&thread)
            .unwrap()
            .mcp_catalog
            .servers
            .iter()
            .map(|server| server.name.as_str().to_owned())
            .collect();
        fixture.shutdown();
        assert_eq!(names, ["archive"]);
    }

    #[test]
    fn failed_return_keeps_the_child_panel_and_scroll() {
        let fixture = ViewOnChild::start();
        let mut state = fresh_state();
        state.update(TuiEvent::ChildFocusChanged {
            task_id: Some("child".into()),
        });
        state.update(TuiEvent::ConversationReprojected {
            agent_lines: Default::default(),
            messages: (0..40)
                .map(|row| {
                    crate::transcript_state::ChatMessage::Assistant(format!("Child row {row}"))
                })
                .collect(),
            plan: None,
        });
        crate::test_support::frame_string(&mut state, 100, 30);
        assert!(state.viewport.scroll_offset > 3);
        state.scroll_up(3);
        let offset = state.viewport.scroll_offset;
        state.show_agents();

        fixture.parent.shutdown().unwrap();
        fixture
            .view
            .handle(super::HostedChildAction::Return, &fixture.control);

        let events: Vec<_> = fixture
            .events
            .try_iter()
            .map(TuiEvent::into_test_payload)
            .collect();
        assert!(events.iter().any(|event| matches!(event, TuiEvent::OperationRejected(message) if message.starts_with("failed to return to parent conversation:"))));
        assert!(!events.iter().any(|event| matches!(
            event,
            TuiEvent::ReturnedMainProjection(..) | TuiEvent::ChildFocusChanged { .. }
        )));
        for event in events {
            state.update(event);
        }
        let (child, _, attachment) = fixture.view.visible_binding(
            Some(fixture.parent.clone()),
            &fixture.view.main_sender(),
            SessionAttachmentId::new(1),
        );
        assert_eq!(attachment, SessionAttachmentId::new(2));
        assert_eq!(child.unwrap().thread_id(), fixture.child.thread_id());
        assert_eq!(state.conversation_target().task_id(), Some("child"));
        assert_eq!(state.panel_mode, crate::types::PanelMode::Agents);
        assert_eq!(state.viewport.scroll_offset, offset);
        assert!(!state.viewport.auto_scroll);

        fixture.control.unbind_view();
        drop(fixture.view.close());
        fixture.host.shutdown().unwrap();
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use orca_core::conversation::ConversationTarget;
    use orca_core::cost_types::UsageTotals;
    use orca_core::task_types::{BackgroundTaskSummary, TaskStatus, TaskType};

    use orca_runtime::surface::{
        CanonicalPath, CompactionState, ContextRevision, CursorSourceRevision, DisplayText,
        DurableRevision, McpCatalogRevision, NonEmptyText, PinnedContextRevision, PlanRevision,
        PolicyEpoch, ProviderReplayHealth, SequenceNumber, SessionHealthRevision,
        SessionMetadataRevision, SettingsRevision, Sha256Digest, SubagentRevision,
        SurfaceApprovalMode, SurfaceCommitId, SurfaceContextSnapshot, SurfaceCursor,
        SurfaceGenerationId, SurfaceIncarnation, SurfaceMcpCatalogSnapshot,
        SurfaceNetworkPermissions, SurfaceOperationFence, SurfaceOperationId,
        SurfacePermissionRuleSet, SurfacePinnedContextSnapshot, SurfacePlanSnapshot,
        SurfaceReasoningEffort, SurfaceRuntimeSettings, SurfaceSessionHealth,
        SurfaceSettingsSnapshot, SurfaceSnapshot, SurfaceSubagent, SurfaceSubagentId,
        SurfaceSubagentOwner, SurfaceSubagentSource, SurfaceSubagentStatus, SurfaceTask,
        SurfaceTaskAttemptId, SurfaceTaskId, SurfaceTaskStatus, SurfaceTaskType, SurfaceThreadId,
        SurfaceThreadSnapshot, SurfaceTurnId, SurfaceUsageSnapshot, TaskRevision, ThreadOwnerEpoch,
        ThreadPersistence, UnixMillis, UsageRevision, UsageTotals as SurfaceUsageTotals,
    };

    use super::{ChildBinding, project_hosted_child_attached};
    use crate::attachment_routing::accept_attached_tui_event;
    use crate::protocol::SessionAttachmentId;
    use crate::surface_projection::SurfaceProjectionState;
    use crate::types::AppState;

    fn task(id: &str, task_type: TaskType) -> BackgroundTaskSummary {
        BackgroundTaskSummary {
            id: id.to_string(),
            parent_task_id: None,
            task_type,
            status: TaskStatus::Running,
            is_backgrounded: false,
            lifetime: orca_core::task_types::TaskLifetime::Task,
            description: id.to_string(),
            created_at_ms: 1,
            sequence: 0,
            started_at_ms: Some(1),
            completed_at_ms: None,
            command: None,
            agent_type: None,
            server: None,
            tool: None,
            pending_tool_call: None,
            name: Some(id.to_string()),
            workflow_run_id: None,
            phase_count: None,
            workflow_progress: None,
            workflow_phases: Vec::new(),
            workflow_agents: Vec::new(),
            workflow_script_path: None,
            workflow_launch_input: None,
            workflow_final_summary: None,
            workflow_failure_count: 0,
            usage: None,
            subagent_current_activity: None,
            subagent_activity_history: Vec::new(),
            subagent_child_thread_id: None,
            subagent_batch_id: None,
            subagent_batch_size: None,
            subagent_turn: None,
            last_activity_at_ms: None,
            continuation: None,
            result: None,
            error: None,
            retry_count: 0,
            output_truncated: false,
            publication_revision: Some(1),
        }
    }

    fn uuid_v7_bytes(seed: u8) -> [u8; 16] {
        let mut bytes = [seed; 16];
        bytes[6] = (bytes[6] & 0x0f) | 0x70;
        bytes[8] = (bytes[8] & 0x3f) | 0x80;
        bytes
    }

    /// A parent snapshot holding one running subagent task, `child`, at
    /// `revision`, bound to the hosted thread `child_thread_seed`.
    pub(crate) fn snapshot_with_child(revision: u64, child_thread_seed: u8) -> SurfaceSnapshot {
        let path = CanonicalPath::try_new(std::env::temp_dir().join("orca-tui-child-binding"))
            .expect("canonical test path");
        let task_id = SurfaceTaskId::try_new("child").unwrap();
        let subagent_id = SurfaceSubagentId::try_new("agent-child").unwrap();
        let thread_id = SurfaceThreadId::try_from_bytes(uuid_v7_bytes(1)).unwrap();
        SurfaceSnapshot {
            cursor: SurfaceCursor {
                thread_id: thread_id.clone(),
                incarnation: SurfaceIncarnation::try_from_bytes(uuid_v7_bytes(2)).unwrap(),
                next_seq: SequenceNumber::new(0),
                source_revision: CursorSourceRevision::Recorded {
                    durable_revision: DurableRevision::try_new(1).unwrap(),
                },
            },
            thread: SurfaceThreadSnapshot {
                thread_id,
                owner_epoch: ThreadOwnerEpoch::new(1),
                persistence: ThreadPersistence::RecordedCatalogued,
                title: DisplayText::new("Parent"),
                metadata_revision: SessionMetadataRevision::try_new(1).unwrap(),
                created_at: UnixMillis::new(1),
                updated_at: UnixMillis::new(1),
                cwd: path.clone(),
                workspace_roots: vec![path.clone()],
                closed: false,
            },
            foreground_operation: None,
            queued_operations: Vec::new(),
            background_operations: Vec::new(),
            operation_history: Vec::new(),
            items: Vec::new(),
            transcript_positions: Default::default(),
            assistant_streams: Vec::new(),
            tools: Vec::new(),
            plan: SurfacePlanSnapshot {
                revision: PlanRevision::try_new(1).unwrap(),
                explanation: None,
                items: Vec::new(),
                causative_generation: None,
            },
            usage: SurfaceUsageSnapshot {
                revision: UsageRevision::try_new(1).unwrap(),
                thread_total: SurfaceUsageTotals::default(),
                active_operation: None,
                goal: None,
                workflow: Vec::new(),
            },
            context: SurfaceContextSnapshot {
                revision: ContextRevision::try_new(1).unwrap(),
                window_id: orca_runtime::surface::ContextWindowId::new(),
                used_tokens: 0,
                limit_tokens: 128_000,
                compaction: CompactionState::Idle,
                fragments: Vec::new(),
                provider_replay: ProviderReplayHealth::None,
            },
            interactions: Vec::new(),
            tasks: vec![SurfaceTask {
                task_id: task_id.clone(),
                revision: TaskRevision::try_new(revision).unwrap(),
                task_type: SurfaceTaskType::Subagent,
                status: SurfaceTaskStatus::Running,
                backgrounded: false,
                description: DisplayText::new("child"),
                created_at: UnixMillis::new(1),
                started_at: Some(UnixMillis::new(1)),
                completed_at: None,
                parent_operation: None,
                parent_task_id: None,
                background_fence: None,
                workflow_run_id: None,
                subagent_id: Some(subagent_id.clone()),
                pending_interaction_id: None,
                usage: None,
                result: None,
                error: None,
                retry_count: 0,
                output_truncated: false,
            }],
            workflows: Vec::new(),
            subagents: vec![SurfaceSubagent {
                subagent_id,
                task_id,
                revision: SubagentRevision::try_new(1).unwrap(),
                description: DisplayText::new("child"),
                child_thread_id: Some(
                    SurfaceThreadId::try_from_bytes(uuid_v7_bytes(child_thread_seed)).unwrap(),
                ),
                batch_id: NonEmptyText::try_new("batch-child").unwrap(),
                batch_size: 1,
                status: SurfaceSubagentStatus::Running,
                activity: None,
                subagent_activity_history: Vec::new(),
                turn: Some(1),
                usage: None,
                output: None,
                error: None,
                continuation: None,
                owner: SurfaceSubagentOwner::Generation {
                    fence: SurfaceOperationFence {
                        thread_id: SurfaceThreadId::try_from_bytes(uuid_v7_bytes(1)).unwrap(),
                        thread_owner_epoch: ThreadOwnerEpoch::new(1),
                        operation_id: SurfaceOperationId::try_from_bytes(uuid_v7_bytes(3)).unwrap(),
                        generation_id: SurfaceGenerationId::new(3),
                    },
                },
                source: SurfaceSubagentSource::new(
                    SurfaceTaskAttemptId::try_new("attempt-child").unwrap(),
                    SurfaceTurnId::new(),
                    1,
                    UnixMillis::new(1),
                    SurfaceCommitId::try_from_bytes(uuid_v7_bytes(4)).unwrap(),
                    Sha256Digest::new([4; 32]),
                ),
            }],
            goal: None,
            settings: SurfaceSettingsSnapshot {
                host_revision: SettingsRevision::try_new(1).unwrap(),
                thread_revision: SettingsRevision::try_new(1).unwrap(),
                effective: SurfaceRuntimeSettings {
                    model: NonEmptyText::try_new("deepseek-v4").unwrap(),
                    reasoning_effort: SurfaceReasoningEffort::High,
                    approval_mode: SurfaceApprovalMode::AutoEdit,
                    cwd: path.clone(),
                    workspace_roots: vec![path],
                    active_permission_profile: None,
                    permission_rules: SurfacePermissionRuleSet {
                        ordered_rules: Vec::new(),
                        digest: Sha256Digest::new([1; 32]),
                    },
                    additional_working_directories: Vec::new(),
                    network_permissions: SurfaceNetworkPermissions {
                        enabled: Some(true),
                        domains: Vec::new(),
                    },
                    policy_epoch: PolicyEpoch::try_new(1).unwrap(),
                },
                pending: None,
                frozen_generation_revision: None,
            },
            mcp_catalog: SurfaceMcpCatalogSnapshot {
                revision: McpCatalogRevision::try_new(1).unwrap(),
                servers: Vec::new(),
                tools: Vec::new(),
                prompts: Vec::new(),
                resources: Vec::new(),
                resource_templates: Vec::new(),
                diagnostics: Vec::new(),
            },
            pinned_context: SurfacePinnedContextSnapshot {
                revision: PinnedContextRevision::try_new(1).unwrap(),
                entries: Vec::new(),
            },
            session_health: SurfaceSessionHealth {
                revision: SessionHealthRevision::try_new(1).unwrap(),
                accepting_admission: true,
                issues: Vec::new(),
                closing: false,
                closed: false,
            },
        }
    }

    #[test]
    fn a_child_whose_revision_moved_on_is_still_the_one_selected() {
        let snapshot = snapshot_with_child(7, 9);
        let binding =
            super::child_binding(&snapshot, "child", 3).expect("a newer revision is the same task");
        assert_eq!(
            binding.child_thread_id,
            uuid::Uuid::from_bytes(uuid_v7_bytes(9)).to_string()
        );
    }

    #[test]
    fn a_snapshot_older_than_what_was_seen_is_refused() {
        let snapshot = snapshot_with_child(2, 9);
        let error =
            super::child_binding(&snapshot, "child", 3).expect_err("older than what was seen");
        assert_eq!(
            error,
            "the selected child task is stale (expected revision 3)"
        );
    }

    #[test]
    fn child_open_uses_the_ended_tasks_current_revision() {
        let mut snapshot = snapshot_with_child(7, 9);
        snapshot.tasks[0].status = SurfaceTaskStatus::Completed;
        snapshot.subagents[0].status = SurfaceSubagentStatus::Completed;
        let (binding, open) = super::resolve_child_open(&snapshot, "child", 3).unwrap();
        assert_eq!(
            binding,
            super::child_binding(&snapshot, "child", 3).unwrap()
        );
        assert_eq!(open, super::ChildOpen::Finished { revision: 7 });
    }

    #[test]
    fn child_open_is_interactive_for_a_running_agent() {
        let snapshot = snapshot_with_child(7, 9);
        let (binding, open) = super::resolve_child_open(&snapshot, "child", 3).unwrap();
        assert_eq!(
            binding,
            super::child_binding(&snapshot, "child", 3).unwrap()
        );
        assert_eq!(open, super::ChildOpen::Interactive);
    }

    fn assert_child_open_refused(status: SurfaceSubagentStatus) {
        let mut snapshot = snapshot_with_child(7, 9);
        snapshot.subagents[0].status = status;
        assert_eq!(
            super::resolve_child_open(&snapshot, "child", 3).unwrap_err(),
            "the selected child is no longer running"
        );
    }

    #[test]
    fn child_open_refuses_a_completed_agent_before_its_task_ends() {
        assert_child_open_refused(SurfaceSubagentStatus::Completed);
    }

    #[test]
    fn child_open_refuses_a_failed_agent_before_its_task_ends() {
        assert_child_open_refused(SurfaceSubagentStatus::Failed);
    }

    #[test]
    fn child_open_refuses_a_cancelled_agent_before_its_task_ends() {
        assert_child_open_refused(SurfaceSubagentStatus::Cancelled);
    }

    #[test]
    fn child_open_refuses_a_blocked_agent_before_its_task_ends() {
        assert_child_open_refused(SurfaceSubagentStatus::Blocked);
    }

    #[test]
    fn binding_identity_is_only_the_runtime_resolved_child_id() {
        let left = ChildBinding {
            child_thread_id: "child-a".to_string(),
        };
        let right = ChildBinding {
            child_thread_id: "child-a".to_string(),
        };
        assert_eq!(left, right);
    }

    #[test]
    fn hosted_child_projection_sets_target_before_merging_child_tasks() {
        let (action_tx, _action_rx) = crossbeam_channel::unbounded();
        let mut state = AppState::new(
            action_tx,
            "test".to_string(),
            "mock".to_string(),
            "/tmp".to_string(),
        );
        let parent_task = task("parent-task", TaskType::Workflow);
        let child_task = task("child-task", TaskType::Subagent);
        state.apply_workflow_tasks_for_test(vec![parent_task.clone()]);

        let attachment = SessionAttachmentId::new(2);
        state.active_session_attachment = Some(attachment);
        let projection = SurfaceProjectionState {
            cursor: crate::surface_projection::test_surface_cursor(2),
            session_id: Some("child-session".to_string()),
            title: "Child".to_string(),
            usage_revision: 1,
            usage: UsageTotals::default(),
            context_revision: 1,
            context_used_tokens: 0,
            context_limit_tokens: 128_000,
            workflow_tasks: vec![child_task.clone()],
            current_goal: None,
            foreground_operation_id: None,
            recoverable_operation_id: None,
            goal_presentation: None,
            session_presentation: None,
            mcp_catalog: Default::default(),
        };
        let (root_tx, root_rx) = crossbeam_channel::unbounded();

        project_hosted_child_attached(
            child_task.id.clone(),
            &snapshot_with_child(1, 5),
            projection,
            super::HostedConversation {
                agent_lines: Default::default(),
                messages: Vec::new(),
                plan: None,
            },
            attachment,
            &root_tx,
            None,
        )
        .expect("project child");
        for index in 0..2 {
            let event = root_rx.recv().expect("hosted child event");
            if let Some(event) =
                accept_attached_tui_event(&mut state, event).expect("active attachment")
            {
                if index == 1 {
                    assert!(matches!(
                        event,
                        super::TuiEvent::ConversationReprojected { .. }
                    ));
                }
                state.update(event);
            }
        }

        assert_eq!(
            state.conversation_target(),
            &ConversationTarget::subagent(child_task.id.clone())
        );
        assert_eq!(
            state
                .background_workflow_tasks
                .iter()
                .map(|task| task.id.as_str())
                .collect::<Vec<_>>(),
            vec![parent_task.id.as_str()]
        );
        assert!(
            state
                .workflow_tasks()
                .iter()
                .any(|task| task.id == parent_task.id)
        );
        assert!(
            state
                .workflow_tasks()
                .iter()
                .any(|task| task.id == child_task.id)
        );
    }

    /// A thread of a runtime host standing in for a child kept in the
    /// process: the bridge reads nothing but the thread's surface, and a turn
    /// run here is an operation of that surface, as a delegated turn is.
    struct ChildThread {
        config: orca_core::config::RunConfig,
        thread: orca_runtime::runtime_host::RuntimeThreadHandle,
        host: orca_runtime::runtime_host::RuntimeHost,
        home: crate::test_support::OrcaHomeGuard,
    }

    impl ChildThread {
        fn start() -> Self {
            Self::configured(|_| {})
        }

        fn configured(configure: impl FnOnce(&mut orca_core::config::RunConfig)) -> Self {
            Self::with_host(
                || orca_runtime::runtime_host::RuntimeHost::start().expect("runtime host"),
                configure,
            )
        }

        fn with_host(
            start_host: impl FnOnce() -> orca_runtime::runtime_host::RuntimeHost,
            configure: impl FnOnce(&mut orca_core::config::RunConfig),
        ) -> Self {
            let home = crate::test_support::isolate_orca_home();
            let mut config = crate::test_support::test_run_config();
            config.cwd = Some(home.path().to_path_buf());
            config.history_mode = orca_core::config::HistoryMode::Record;
            configure(&mut config);
            let host = start_host();
            let thread = host
                .start_thread(config.clone(), "child")
                .expect("child thread");
            Self {
                config,
                thread,
                host,
                home,
            }
        }

        /// Attaches a bridge the way a focus does and lets it read.
        fn open_view(
            &self,
            control: &crate::operation_controller::TuiSurfaceTaskControl,
        ) -> (
            super::HostedChildEventBridge,
            SurfaceProjectionState,
            crossbeam_channel::Receiver<crate::protocol::TuiEvent>,
        ) {
            let (event_tx, events) = crossbeam_channel::unbounded();
            let (bridge, projection, _messages, _interactions) =
                super::HostedChildEventBridge::prepare(
                    &self.thread,
                    super::FocusedAgent {
                        task_id: "child".to_string(),
                        started_at_ms: None,
                    },
                    SessionAttachmentId::new(2),
                    event_tx,
                    control,
                )
                .expect("attach the child's view");
            bridge.start();
            (bridge, projection, events)
        }

        fn shutdown(self) {
            self.thread.shutdown().expect("child thread shutdown");
            self.host.shutdown().expect("host shutdown");
            drop(self.home);
        }
    }

    /// Runs one turn on `thread`'s surface through a client of its own: it is
    /// reserved and then admitted there, as a delegated turn is. Returns once
    /// the turn has ended.
    fn run_child_turn(
        thread: &orca_runtime::runtime_host::RuntimeThreadHandle,
        config: orca_core::config::RunConfig,
        prompt: &str,
        event_tx: &crossbeam_channel::Sender<crate::protocol::TuiEvent>,
    ) {
        let status = child_turn_status(thread, config, prompt, event_tx);
        assert_eq!(
            status,
            "success",
            "child turn: {prompt}; terminal: {:?}",
            super::read_parent_snapshot(thread)
                .unwrap()
                .operation_history
                .last()
                .and_then(|op| op.terminal.as_ref())
        );
    }

    fn child_turn_status(
        thread: &orca_runtime::runtime_host::RuntimeThreadHandle,
        config: orca_core::config::RunConfig,
        prompt: &str,
        event_tx: &crossbeam_channel::Sender<crate::protocol::TuiEvent>,
    ) -> String {
        let request = orca_runtime::runtime_host::HostedTurnRequest::new(prompt);
        let control = crate::operation_controller::TuiSurfaceTaskControl::isolated_for_test();
        let outcome = crate::surface_actions::TuiSurfaceActions::new(thread.typed_surface())
            .run_turn(request, config, &control, event_tx)
            .expect("the child's turn");
        let crate::hosted_runtime::TuiHostedOperationOutcome::Turn { status } = outcome else {
            panic!("expected a turn")
        };
        status
    }

    pub(crate) fn with_streaming_main<T>(
        read: impl FnOnce(&super::RuntimeThreadHandle, SurfaceSnapshot) -> T,
    ) -> T {
        let main = ChildThread::start();
        let marker = main.home.path().join("release-streaming-main");
        let (sender, events) = crossbeam_channel::unbounded();
        let turn = {
            let thread = main.thread.clone();
            let config = main.config.clone();
            let prompt = format!("mock_stream_release_marker {}", marker.display());
            std::thread::spawn(move || run_child_turn(&thread, config, &prompt, &sender))
        };
        while !matches!(
            events
                .recv_timeout(std::time::Duration::from_secs(10))
                .unwrap(),
            crate::protocol::TuiEvent::MessageDelta(_)
        ) {}
        let snapshot = super::read_parent_snapshot(&main.thread).unwrap();
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            read(&main.thread, snapshot)
        }));
        std::fs::write(&marker, b"").unwrap();
        turn.join().unwrap();
        main.shutdown();
        result.unwrap_or_else(|panic| std::panic::resume_unwind(panic))
    }

    struct AgentVisit {
        view: crate::hosted_view::HostedView,
        control: super::TuiSurfaceTaskControl,
        events: crossbeam_channel::Receiver<super::TuiEvent>,
        state: AppState,
    }

    impl AgentVisit {
        fn new(parent: &ChildThread) -> Self {
            let (root, events) = crossbeam_channel::unbounded();
            let attachment = SessionAttachmentId::new(1);
            let view = crate::hosted_view::HostedView::new(
                parent.host.handle(),
                root.clone(),
                super::Arc::new(super::Mutex::new(super::AttachmentRouting::new(attachment))),
                root,
                attachment,
            );
            view.note_main_thread(&parent.thread);
            let control = super::TuiSurfaceTaskControl::isolated_for_test();
            control.bind_view(view.clone());
            let mut state = AppState::new(
                crossbeam_channel::unbounded().0,
                "test".into(),
                "mock".into(),
                "/tmp".into(),
            );
            state.active_session_attachment = Some(attachment);
            Self {
                view,
                control,
                events,
                state,
            }
        }

        fn apply(&mut self) {
            for event in self.events.try_iter() {
                if let Ok(Some(payload)) = accept_attached_tui_event(&mut self.state, event) {
                    self.state.update(payload);
                }
            }
        }

        fn open(&mut self, row: &BackgroundTaskSummary) {
            self.view.handle(
                super::HostedChildAction::Focus {
                    task_id: row.id.clone(),
                    expected_revision: row.publication_revision.unwrap(),
                },
                &self.control,
            );
            self.apply();
            assert_eq!(
                self.state.conversation_target().task_id(),
                Some(row.id.as_str())
            );
        }

        fn assert_reopen_stays_in_conversation(&mut self, task_id: &str) {
            let (actions, sent) = crossbeam_channel::unbounded();
            assert!(crate::agent_workspace_actions::open_agent_task(
                &mut self.state,
                &actions,
                task_id,
            ));
            assert!(sent.is_empty());
            assert_eq!(self.state.conversation_target().task_id(), Some(task_id));
        }

        fn assert_finished(&mut self, main: &str) {
            use crate::transcript_state::ChatMessage;
            assert!(self.state.finished_child);
            assert!(
                matches!(self.state.transcript.messages.last(),Some(ChatMessage::System{text,..}) if text==super::READ_ONLY)
            );
            let frame = crate::test_support::frame_string(&mut self.state, 120, 40);
            assert_eq!(frame.matches(super::READ_ONLY).count(), 1, "{frame}");
            assert!(
                frame.contains(main) && !frame.contains("Esc interrupt"),
                "{frame}"
            );
        }
    }

    fn parent_with_kept_agents() -> ChildThread {
        let parent = ChildThread::configured(|config| {
            config.approval_mode = orca_core::approval_types::ApprovalMode::FullAuto;
            config.subagents.max_depth = 3;
        });
        parent.host.handle().keep_subagents_in_process();
        parent
    }

    struct HeldAgent {
        child_marker: ReleaseOnDrop,
        other_marker: ReleaseOnDrop,
        parent_marker: ReleaseOnDrop,
        parent: ChildThread,
        worker: Option<std::thread::JoinHandle<String>>,
    }

    impl HeldAgent {
        fn start(case: &str, batch: bool, idle: bool) -> Self {
            let parent = parent_with_kept_agents();
            let child_marker = parent.home.path().join("release-child");
            let other_marker = parent.home.path().join("release-sibling");
            let parent_marker = parent.home.path().join("release-main");
            let prompt = if batch {
                format!(
                    "subagent batch async mock_stage3 {case} {}\nmock_second_child mock_stage3 {case} {}",
                    child_marker.display(),
                    other_marker.display()
                )
            } else if idle {
                format!(
                    "mock_stage3_textless_parent {} mock_stage3 {case} {}",
                    parent_marker.display(),
                    child_marker.display()
                )
            } else {
                format!(
                    "subagent async mock_stage3 {case} {}",
                    child_marker.display()
                )
            };
            let mut test = Self {
                parent,
                child_marker: ReleaseOnDrop(child_marker),
                other_marker: ReleaseOnDrop(other_marker),
                parent_marker: ReleaseOnDrop(parent_marker),
                worker: None,
            };
            test.start_main(prompt);
            test.agents(if batch { 2 } else { 1 });
            test
        }

        fn start_main(&mut self, prompt: String) {
            let main = self.parent.thread.clone();
            let config = self.parent.config.clone();
            self.worker = Some(std::thread::spawn(move || {
                let (send, _events) = crossbeam_channel::unbounded();
                child_turn_status(&main, config, &prompt, &send)
            }));
        }

        fn agents(&self, count: usize) -> Vec<BackgroundTaskSummary> {
            wait_for_surface(&self.parent.thread, |snapshot| {
                let rows: Vec<_> = SurfaceProjectionState::from_surface_snapshot(snapshot)
                    .workflow_tasks
                    .into_iter()
                    .filter(|row| {
                        row.status == TaskStatus::Running && row.subagent_child_thread_id.is_some()
                    })
                    .collect();
                (rows.len() == count).then_some(rows)
            })
        }

        fn child(&self, row: &BackgroundTaskSummary) -> super::RuntimeThreadHandle {
            self.parent
                .host
                .handle()
                .resolve_live_thread(row.subagent_child_thread_id.as_deref().unwrap())
                .unwrap()
        }

        fn finish_main(&mut self) {
            std::fs::write(&*self.parent_marker, b"").unwrap();
            if let Some(worker) = self.worker.take() {
                worker.join().unwrap();
            }
        }
    }

    struct ReleaseOnDrop(std::path::PathBuf);

    impl std::ops::Deref for ReleaseOnDrop {
        type Target = std::path::Path;

        fn deref(&self) -> &Self::Target {
            &self.0
        }
    }

    impl Drop for ReleaseOnDrop {
        fn drop(&mut self) {
            let _ = std::fs::write(&self.0, b"");
        }
    }

    pub(crate) fn with_bound_agent(
        exercise: impl FnOnce(
            super::TuiSurfaceTaskControl,
            crate::protocol::SubmissionTarget,
            super::RuntimeThreadHandle,
        ),
    ) {
        let mut test = HeldAgent::start("hold", false, false);
        let row = test.agents(1).pop().unwrap();
        let child = test.child(&row);
        let mut visit = AgentVisit::new(&test.parent);
        visit.open(&row);
        let target = visit.state.submission_target(false);
        assert!(matches!(
            target.destination,
            crate::protocol::MessageTarget::Agent { .. }
        ));
        exercise(visit.control.clone(), target, child);
        std::fs::write(&*test.child_marker, b"").unwrap();
        test.finish_main();
        drop(visit);
        test.parent.shutdown();
    }

    pub(crate) fn with_progressing_agent_view(
        exercise: impl FnOnce(&mut AppState, &BackgroundTaskSummary),
    ) {
        let mut test = HeldAgent::start("hold", false, false);
        let row = test.agents(1).pop().unwrap();
        let child = test.child(&row);
        let mut operation = wait_for_surface(&child, |snapshot| {
            (!snapshot.assistant_streams.is_empty()).then(|| {
                snapshot
                    .foreground_operation
                    .as_ref()
                    .unwrap()
                    .operation_id
                    .clone()
            })
        });
        let mut visit = AgentVisit::new(&test.parent);
        visit.open(&row);
        let mut revision = agent_row(&test.parent).publication_revision.unwrap();
        let mut release = ReleaseOnDrop(test.child_marker.to_path_buf());
        for turn in 2..=3 {
            let next = ReleaseOnDrop(test.parent.home.path().join(format!("hold-{turn}")));
            let prompt = format!("mock_stage3 second {}", next.display());
            add_to_queue(&child, &prompt);
            std::fs::write(&*release, b"").unwrap();
            operation = wait_for_surface(&child, |snapshot| {
                let current = &snapshot.foreground_operation.as_ref()?.operation_id;
                (current != &operation
                    && snapshot
                        .assistant_streams
                        .iter()
                        .any(|stream| stream.text.as_str().contains("stage3 started second")))
                .then(|| current.clone())
            });
            let tasks = wait_for_surface(&test.parent.thread, |snapshot| {
                let tasks = crate::surface_projection::workflow_task_summaries(snapshot);
                tasks
                    .iter()
                    .any(|task| {
                        task.id == row.id
                            && task.status.is_active()
                            && task.subagent_child_thread_id == row.subagent_child_thread_id
                            && task.publication_revision > Some(revision)
                    })
                    .then_some(tasks)
            });
            revision = tasks
                .iter()
                .find(|task| task.id == row.id)
                .unwrap()
                .publication_revision
                .unwrap();
            visit
                .state
                .update(super::TuiEvent::BackgroundTasksUpdated(tasks));
            release = next;
        }
        let current = visit
            .state
            .workflow_tasks()
            .iter()
            .find(|task| task.id == row.id)
            .unwrap()
            .clone();
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            exercise(&mut visit.state, &current);
        }));
        drop(release);
        test.finish_main();
        drop(visit);
        test.parent.shutdown();
        result.unwrap_or_else(|panic| std::panic::resume_unwind(panic));
    }

    fn wait_for_surface<T>(
        thread: &super::RuntimeThreadHandle,
        mut check: impl FnMut(&super::SurfaceSnapshot) -> Option<T>,
    ) -> T {
        use orca_runtime::surface::{
            AttachResult, FreshAttachRequest, SurfaceAttachmentRole, SurfaceCapability,
        };
        let surface = thread.surface();
        let AttachResult::FreshAttached { attachment } = surface.attach_fresh(FreshAttachRequest {
            request_id: super::SurfaceRequestId::new(),
            role: SurfaceAttachmentRole::Tui,
            requested_capabilities: [SurfaceCapability::ReadSnapshot].into(),
            interaction_capabilities: Default::default(),
        }) else {
            panic!("attach surface witness")
        };
        let mut subscription = surface
            .claim_subscription(&attachment.subscription)
            .unwrap();
        let deadline = std::time::Instant::now() + super::Duration::from_secs(10);
        let result = loop {
            if let Some(value) = check(&super::read_parent_snapshot(thread).unwrap()) {
                break value;
            }
            assert!(
                subscription
                    .recv_timeout(deadline.saturating_duration_since(std::time::Instant::now()))
                    .is_some(),
                "missing surface effect on {}: {:?}",
                thread.thread_id(),
                thread
                    .task_registry()
                    .list()
                    .iter()
                    .map(|task| (&task.description, &task.status, &task.error))
                    .collect::<Vec<_>>()
            );
        };
        super::detach_child_surface(&surface, &attachment.client);
        result
    }

    fn wait_for_queue(
        thread: &super::RuntimeThreadHandle,
        predicate: impl Fn(&orca_runtime::prompt_queue::PromptQueueSnapshot) -> bool,
    ) -> orca_runtime::prompt_queue::PromptQueueSnapshot {
        let mut watch = thread.subscribe_prompt_queue();
        tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap()
            .block_on(async {
                tokio::time::timeout(super::Duration::from_secs(5), watch.wait_for(predicate))
                    .await
                    .expect("missing queue revision")
                    .expect("queue watch closed")
                    .clone()
            })
    }

    fn queue(
        thread: &super::RuntimeThreadHandle,
    ) -> orca_runtime::prompt_queue::PromptQueueSnapshot {
        thread
            .prompt_queue(orca_runtime::prompt_queue::PromptQueueAction::List)
            .unwrap()
    }

    fn enter(
        visit: &mut AgentVisit,
        actions: &crossbeam_channel::Sender<crate::protocol::UserAction>,
        prompt: &str,
        idle: bool,
        now: bool,
    ) {
        use crate::{composer_textarea::make_textarea_with_text, theme::Theme, vim::VimState};
        let theme = Theme::named(orca_core::config::ThemeName::Dark);
        let mut vim = VimState::new(false);
        let mut textarea = make_textarea_with_text(prompt, &vim, &theme);
        if idle {
            let mut config = crate::test_support::test_run_config();
            let shared = super::Arc::new(super::Mutex::new(config.clone()));
            assert!(crate::idle_submit_actions::handle_idle_submit(
                &mut textarea,
                &mut vim,
                &theme,
                &mut visit.state,
                &mut config,
                &shared,
                actions,
                None
            ));
        } else if now {
            assert!(crate::queued_input_actions::submit_composer_follow_up_now(
                &mut visit.state,
                actions,
                &mut textarea,
                &mut vim,
                &theme
            ));
        } else {
            assert!(
                crate::queued_input_actions::enqueue_composer_follow_up_to_runtime(
                    &mut visit.state,
                    actions,
                    &mut textarea,
                    &mut vim,
                    &theme
                )
            );
        }
    }

    fn count_user(state: &AppState, prompt: &str) -> usize {
        state.transcript.messages.iter().filter(|row| matches!(row, crate::transcript_state::ChatMessage::User(text) if text == prompt)).count()
    }

    fn apply_until_child_queue(
        visit: &mut AgentVisit,
        expected: &orca_runtime::prompt_queue::PromptQueueSnapshot,
    ) {
        let deadline = std::time::Instant::now() + super::Duration::from_secs(5);
        while visit.state.child_queue.snapshot() != expected {
            let event = visit
                .events
                .recv_deadline(deadline)
                .expect("child queue observation");
            if let Ok(Some(payload)) = accept_attached_tui_event(&mut visit.state, event) {
                visit.state.update(payload);
            }
        }
    }

    fn add_to_queue(thread: &super::RuntimeThreadHandle, text: &str) {
        thread
            .prompt_queue(orca_runtime::prompt_queue::PromptQueueAction::Add { input: text.into() })
            .unwrap();
    }

    const CONVERSATION_STOP: &str = "the person using Orca stopped this subagent from its conversation; it was not stopped by you and it did not fail. Do not start it again unless they ask.";

    fn type_stop(
        visit: &mut AgentVisit,
        actions: &crossbeam_channel::Sender<crate::protocol::UserAction>,
    ) {
        use crate::{composer_textarea::make_textarea_with_text, theme::Theme, vim::VimState};
        use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};
        let theme = Theme::named(orca_core::config::ThemeName::Dark);
        let mut vim = VimState::new(false);
        let mut textarea = make_textarea_with_text("/stop", &vim, &theme);
        let mut config = crate::test_support::test_run_config();
        let shared = super::Arc::new(super::Mutex::new(config.clone()));
        if visit.state.status == crate::types::AppStatus::Running {
            let key = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);
            assert!(crate::queued_input_actions::handle_running_key(
                &Event::Key(key),
                &key,
                &mut visit.state,
                &mut config,
                &shared,
                actions,
                &mut textarea,
                &mut vim,
                &theme,
            ));
        } else {
            assert!(crate::idle_submit_actions::handle_idle_submit(
                &mut textarea,
                &mut vim,
                &theme,
                &mut visit.state,
                &mut config,
                &shared,
                actions,
                None,
            ));
        }
    }

    fn check_conversation_stop(main_idle: bool) {
        use crate::protocol::{TuiEvent, UserAction};
        use orca_core::conversation::Message;
        use orca_runtime::prompt_queue::QueueCloseReason;

        let mut test = HeldAgent::start("hold", !main_idle, main_idle);
        let rows = test.agents(if main_idle { 1 } else { 2 });
        let a = rows
            .iter()
            .find(|row| row.description.contains("release-child"))
            .unwrap();
        let sibling = rows.iter().find(|row| row.id != a.id);
        let child = test.child(a);
        wait_for_surface(&child, |snapshot| {
            (!snapshot.assistant_streams.is_empty()).then_some(())
        });
        let second = ReleaseOnDrop(test.parent.home.path().join("release-second"));
        if main_idle {
            add_to_queue(&child, &format!("mock_stage3 second {}", second.display()));
            test.finish_main();
            assert!(!test.parent.thread.is_busy());
            std::fs::write(&*test.child_marker, b"").unwrap();
            wait_for_surface(&child, |snapshot| {
                snapshot
                    .assistant_streams
                    .iter()
                    .any(|stream| stream.text.as_str().contains("stage3 started second"))
                    .then_some(())
            });
        }
        let before = queue(&test.parent.thread);
        let mut visit = AgentVisit::new(&test.parent);
        visit.open(a);
        let target = visit.state.submission_target(false);
        visit
            .view
            .send_to_agent(
                &target,
                UserAction::QueuePrompt {
                    target: target.clone(),
                    prompt: "unsent child draft".into(),
                    bindings: Default::default(),
                    images: Vec::new(),
                },
            )
            .unwrap_or_else(|refused| panic!("{}", refused.message));
        visit.state.agent_dock_selected_task_id = sibling.map(|row| row.id.clone());
        let (accepted, source) = crossbeam_channel::unbounded();
        let (send, events) = crossbeam_channel::unbounded();
        let (mut dispatcher, commands) = crate::action_dispatcher::TuiActionDispatcher::spawn(
            source,
            send,
            visit.control.clone(),
            8,
            8,
        )
        .unwrap();
        let (key_tx, key_rx) = crossbeam_channel::unbounded();
        type_stop(&mut visit, &key_tx);
        let stop = key_rx
            .try_recv()
            .expect("Enter must emit the accepted stop intent");
        assert!(matches!(&stop, UserAction::StopTask { .. }), "{stop:?}");
        assert!(key_rx.try_recv().is_err());
        accepted.send(stop).unwrap();
        accepted
            .send(UserAction::OpenToolImages {
                call_id: "barrier".into(),
            })
            .unwrap();
        assert!(matches!(
            commands
                .recv_timeout(super::Duration::from_secs(5))
                .unwrap(),
            UserAction::OpenToolImages { .. }
        ));
        assert!(
            events.try_iter().any(
                |event| matches!(event, TuiEvent::Notice(line) if line.starts_with("Stopping "))
            )
        );

        let closed = wait_for_queue(&child, |snapshot| snapshot.closed.is_some());
        assert_eq!(
            closed.closed.as_ref().unwrap().reason,
            QueueCloseReason::Stopped
        );
        assert_eq!(
            closed
                .items
                .iter()
                .map(|item| item.input.text.as_str())
                .collect::<Vec<_>>(),
            ["unsent child draft"]
        );
        assert_eq!(queue(&test.parent.thread), before);
        if let Some(sibling) = sibling {
            assert!(test.parent.thread.is_busy());
            let record = test.parent.thread.task_registry().get(&sibling.id).unwrap();
            assert_eq!(record.status, TaskStatus::Running);
            assert!(!record.stop_requested);
        }
        let finished = wait_for_surface(&test.parent.thread, |snapshot| {
            SurfaceProjectionState::from_surface_snapshot(snapshot)
                .workflow_tasks
                .into_iter()
                .find(|task| task.id == a.id && task.status == TaskStatus::Stopped)
        });
        assert_eq!(
            test.parent
                .thread
                .task_registry()
                .get(&a.id)
                .unwrap()
                .result
                .as_deref(),
            Some(CONVERSATION_STOP)
        );
        let saved_child =
            orca_runtime::thread_store::load_session(child.session_id().unwrap()).unwrap();
        assert!(
            !saved_child.messages.iter().any(
                |message| matches!(message, Message::User { content, .. } if content == "/stop")
            )
        );

        let theme = crate::theme::Theme::named(orca_core::config::ThemeName::Dark);
        let mut vim = crate::vim::VimState::new(false);
        let mut textarea =
            crate::composer_textarea::make_textarea_with_text("new draft", &vim, &theme);
        let pending = crate::bridge::PendingWorkflowNotifications::new();
        let mut presentation = crate::terminal_presentation::TerminalPresentation::new(
            false,
            crate::terminal_presentation::TerminalPresentationProfile {
                osc9_supported: false,
                tmux_passthrough: false,
            },
        );
        let deadline = std::time::Instant::now() + super::Duration::from_secs(5);
        let delivery = loop {
            let event = visit
                .events
                .recv_deadline(deadline)
                .expect("unsent messages returned");
            if matches!(&event, TuiEvent::QueuedMessagesReturned { task_id, .. } if task_id == &a.id)
            {
                break event;
            }
            if let Ok(Some(event)) = accept_attached_tui_event(&mut visit.state, event) {
                visit.state.update(event);
            }
        };
        for event in [delivery.clone(), delivery] {
            crate::runtime_event_actions::handle_runtime_event(
                event,
                &mut visit.state,
                &key_tx,
                &pending,
                &mut textarea,
                &mut vim,
                &theme,
                &mut presentation,
            );
        }
        assert_eq!(
            crate::composer_textarea::textarea_text(&textarea),
            "new draft\n\nunsent child draft"
        );
        assert_eq!(visit.state.transcript.messages.iter().filter(|message| matches!(message,
            crate::transcript_state::ChatMessage::System { text, .. } if text.ends_with("came back to the composer.")
        )).count(), 1);
        visit
            .view
            .handle(super::HostedChildAction::Return, &visit.control);
        visit.apply();
        visit.open(&finished);
        let frame = crate::test_support::frame_string(&mut visit.state, 120, 40);
        assert!(
            frame.contains(super::READ_ONLY) && !frame.contains(" · /stop"),
            "{frame}"
        );
        if sibling.is_some() {
            std::fs::write(&*test.other_marker, b"").unwrap();
        }
        test.finish_main();
        if main_idle {
            test.start_main("show me the delegated result".into());
            test.finish_main();
        }
        let saved_main =
            orca_runtime::thread_store::load_session(test.parent.thread.session_id().unwrap())
                .unwrap();
        assert!(
            !saved_main.messages.iter().any(
                |message| matches!(message, Message::User { content, .. } if content == "/stop")
            )
        );
        let notices: Vec<_> = saved_main
            .messages
            .iter()
            .filter_map(|message| match message {
                Message::System { content, .. }
                    if content.starts_with("<task-notification>") && content.contains(&a.id) =>
                {
                    Some(content)
                }
                _ => None,
            })
            .collect();
        assert_eq!(notices.len(), 1, "{notices:?}");
        assert!(
            notices[0].contains(CONVERSATION_STOP)
                && !notices[0].contains("child agent's own report"),
            "{notices:?}"
        );
        dispatcher.shutdown().unwrap();
        drop(visit);
        test.parent.shutdown();
    }

    #[test]
    fn stop_in_a_running_agents_view_stops_that_agent() {
        check_conversation_stop(false);
    }

    #[test]
    fn stop_in_an_agents_view_stops_a_draining_child_while_main_is_idle() {
        check_conversation_stop(true);
    }

    #[test]
    fn a_conversation_stop_rereads_the_task_when_its_record_ends_before_the_surface() {
        use crate::surface_client::{TaskStopError, stop_task};
        use orca_runtime::surface::{StopOrigin, SurfaceTaskStatus};

        let mut test = HeldAgent::start("hold", false, false);
        let row = test.agents(1).pop().unwrap();
        let parent = &test.parent.thread;
        wait_for_surface(parent, |snapshot| {
            snapshot
                .subagents
                .iter()
                .any(|agent| agent.task_id.as_str() == row.id && agent.revision.get() >= 4)
                .then_some(())
        });
        // Settle the record while the held provider stream keeps the parent's row running.
        parent
            .task_registry()
            .stop(&row.id, "record settled".into())
            .unwrap();
        let snapshot = super::read_parent_snapshot(parent).unwrap();
        assert!(snapshot.tasks.iter().any(|task| {
            task.task_id.as_str() == row.id && task.status == SurfaceTaskStatus::Running
        }));
        let label = crate::background_tasks::task_notice_label(
            &SurfaceProjectionState::from_surface_snapshot(&snapshot).workflow_tasks,
            &row.id,
        );
        let (send, _events) = crossbeam_channel::unbounded();
        let result = stop_task(
            &parent.typed_surface(),
            &row.id,
            StopOrigin::AgentConversation,
            &super::TuiSurfaceTaskControl::isolated_for_test(),
            &send,
        );
        std::fs::write(&*test.child_marker, b"").unwrap();
        test.finish_main();
        test.parent.shutdown();

        assert_eq!(
            result.err(),
            Some(TaskStopError::RowKeptChanging(format!(
                "Could not stop {label}. Run /stop again."
            )))
        );
    }

    #[test]
    fn a_stale_conversation_stop_stops_nothing() {
        use crate::protocol::{TuiEvent, UserAction};
        let mut test = HeldAgent::start("hold", true, false);
        let rows = test.agents(2);
        let mut visit = AgentVisit::new(&test.parent);
        visit.open(&rows[0]);
        let (held_tx, held_rx) = crossbeam_channel::unbounded();
        type_stop(&mut visit, &held_tx);
        let held = held_rx.try_recv().expect("the stamped stop");
        visit.open(&rows[1]);
        let (actions, source) = crossbeam_channel::unbounded();
        let (send, events) = crossbeam_channel::unbounded();
        let (mut dispatcher, commands) = crate::action_dispatcher::TuiActionDispatcher::spawn(
            source,
            send,
            visit.control.clone(),
            8,
            8,
        )
        .unwrap();
        actions.send(held.clone()).unwrap();
        actions
            .send(UserAction::OpenToolImages {
                call_id: "barrier".into(),
            })
            .unwrap();
        commands
            .recv_timeout(super::Duration::from_secs(5))
            .unwrap();
        assert!(
            matches!(events.try_recv().unwrap(), TuiEvent::CommandRefused { text, .. } if text == "the conversation is unavailable")
        );
        let registry = test.parent.thread.task_registry();
        for row in &rows {
            let record = registry.get(&row.id).unwrap();
            assert_eq!(record.status, TaskStatus::Running);
            assert!(!record.stop_requested);
        }
        for marker in [&test.child_marker, &test.other_marker] {
            std::fs::write(&**marker, b"").unwrap();
        }
        test.finish_main();
        actions.send(held).unwrap();
        assert!(
            matches!(events.recv_timeout(super::Duration::from_secs(5)).unwrap(), TuiEvent::CommandRefused { text, .. } if text == "the conversation is unavailable")
        );
        assert!(
            rows.iter()
                .all(|row| registry.get(&row.id).unwrap().status == TaskStatus::Completed)
        );
        dispatcher.shutdown().unwrap();
        drop(visit);
        test.parent.shutdown();
    }

    #[test]
    fn stop_is_offered_only_in_a_running_agents_view() {
        let mut test = HeldAgent::start("hold", false, false);
        let row = test.agents(1).pop().unwrap();
        let mut visit = AgentVisit::new(&test.parent);
        let (actions, accepted) = crossbeam_channel::unbounded();
        let theme = crate::theme::Theme::named(orca_core::config::ThemeName::Dark);
        let vim = crate::vim::VimState::new(false);
        let textarea = crate::composer_textarea::make_textarea_with_text("/st", &vim, &theme);
        let expect_offer = |state: &mut AppState, expected| {
            crate::slash_menu_actions::update_slash_menu(&textarea, state, &test.parent.config);
            let offered = state
                .slash_menu
                .as_ref()
                .into_iter()
                .flat_map(|menu| &menu.items)
                .any(|item| item.command == "/stop" && item.description == "Stop this agent");
            assert_eq!(offered, expected);
        };
        expect_offer(&mut visit.state, false);
        type_stop(&mut visit, &actions);
        assert!(
            matches!(visit.state.transcript.messages.last(), Some(crate::transcript_state::ChatMessage::Diagnostic(line)) if line.detail() == "unknown slash command `/stop`. Type / to view available commands.")
        );
        assert!(accepted.try_recv().is_err());
        visit.state.side_conversation_visible = true;
        expect_offer(&mut visit.state, false);
        visit.state.side_conversation_visible = false;
        visit.open(&row);
        expect_offer(&mut visit.state, true);
        visit.state.finished_child = true;
        expect_offer(&mut visit.state, false);
        let before = visit.state.transcript.messages.len();
        type_stop(&mut visit, &actions);
        assert!(visit.state.transcript.messages[before..].iter().any(|message| matches!(message,
            crate::transcript_state::ChatMessage::System { text, .. } if text == super::READ_ONLY
        )));
        assert!(accepted.try_recv().is_err());
        std::fs::write(&*test.child_marker, b"").unwrap();
        test.finish_main();
        drop(visit);
        test.parent.shutdown();
    }

    #[test]
    fn a_stopped_agents_unsent_messages_come_back_once() {
        use crate::composer_images::ComposerImageState;
        use crate::composer_textarea::{make_textarea_with_text, textarea_text};
        use crate::protocol::{TuiEvent, UserAction};
        use crate::terminal_presentation::{TerminalPresentation, TerminalPresentationProfile};
        use crate::theme::Theme;
        use crate::transcript_state::ChatMessage;
        use crate::vim::VimState;
        use orca_core::conversation::{ImageDetail, ImageInput, ImageSource};
        use orca_runtime::mentions::{
            MentionBinding, MentionBindings, MentionFileKind, MentionTarget,
        };
        use orca_runtime::prompt_queue::QueueCloseReason;

        for (off_screen, reason) in [
            (false, QueueCloseReason::Stopped),
            (true, QueueCloseReason::Stopped),
            (true, QueueCloseReason::Failed),
            (true, QueueCloseReason::Finished),
        ] {
            let mut test = HeldAgent::start("hold", false, false);
            let row = test.agents(1).pop().unwrap();
            let child = test.child(&row);
            let mut visit = AgentVisit::new(&test.parent);
            visit.open(&row);
            let target = visit.state.submission_target(false);
            let label = row.name.as_deref().unwrap_or(&row.description);
            let notice = format!("Messages queued for {label} came back to the composer.");
            let returned = if reason == QueueCloseReason::Finished {
                Vec::new()
            } else {
                vec!["@missing.txt", "@second.txt"]
            };
            let mut expected_images = Vec::new();
            for text in &returned {
                let image = ImageInput {
                    source: ImageSource::Url {
                        url: format!("https://example.com/{text}.png"),
                    },
                    detail: ImageDetail::High,
                };
                let (_, images) = ComposerImageState::attach_inputs(text, vec![image.clone()]);
                expected_images.push(image);
                let bindings = MentionBindings::from_bindings(
                    text,
                    vec![MentionBinding {
                        start: 0,
                        end: text.len(),
                        visible: (*text).into(),
                        target: MentionTarget::File {
                            root: test.parent.home.path().to_path_buf(),
                            path: text[1..].into(),
                            kind: MentionFileKind::File,
                        },
                    }],
                );
                visit
                    .view
                    .send_to_agent(
                        &target,
                        UserAction::QueuePrompt {
                            target: target.clone(),
                            prompt: (*text).into(),
                            bindings,
                            images,
                        },
                    )
                    .unwrap_or_else(|refused| panic!("{}", refused.message));
            }
            if reason == QueueCloseReason::Finished {
                visit
                    .view
                    .send_to_agent(
                        &target,
                        UserAction::QueuePrompt {
                            target: target.clone(),
                            prompt: "mock_stage3 final".into(),
                            bindings: Default::default(),
                            images: Vec::new(),
                        },
                    )
                    .unwrap_or_else(|refused| panic!("{}", refused.message));
            }
            if off_screen {
                visit
                    .view
                    .handle(super::HostedChildAction::Return, &visit.control);
                visit.apply();
                assert!(visit.state.conversation_target().task_id().is_none());
            }
            let (actions, sent) = crossbeam_channel::unbounded();
            let theme = Theme::named(orca_core::config::ThemeName::Dark);
            let mut vim = VimState::new(false);
            let draft = if off_screen { "newer draft" } else { "" };
            let mut textarea = make_textarea_with_text(draft, &vim, &theme);
            let mut presentation = TerminalPresentation::new(
                false,
                TerminalPresentationProfile {
                    osc9_supported: false,
                    tmux_passthrough: false,
                },
            );
            let pending = crate::bridge::PendingWorkflowNotifications::new();

            if reason == QueueCloseReason::Stopped {
                visit
                    .control
                    .stop_background_task(
                        &row.id,
                        orca_runtime::surface::StopOrigin::AgentsPanel,
                        None,
                        &visit.view.main_sender(),
                    )
                    .unwrap()
                    .unwrap();
            } else {
                std::fs::write(&*test.child_marker, b"").unwrap();
            }
            let snapshot = wait_for_queue(&child, |snapshot| snapshot.closed.is_some());
            assert_eq!(snapshot.closed.as_ref().unwrap().reason, reason);
            assert_eq!(
                snapshot
                    .items
                    .iter()
                    .map(|item| item.input.text.as_str())
                    .collect::<Vec<_>>(),
                returned
            );
            test.finish_main();
            let final_row = wait_for_surface(&test.parent.thread, |snapshot| {
                crate::surface_projection::workflow_task_summaries(snapshot)
                    .into_iter()
                    .find(|task| task.id == row.id && !task.status.is_active())
            });
            let apply = |event,
                         state: &mut AppState,
                         textarea: &mut ratatui_textarea::TextArea,
                         vim: &mut VimState,
                         presentation: &mut TerminalPresentation| {
                if let Ok(Some(event)) = accept_attached_tui_event(state, event) {
                    crate::runtime_event_actions::handle_runtime_event(
                        event,
                        state,
                        &actions,
                        &pending,
                        textarea,
                        vim,
                        &theme,
                        presentation,
                    );
                }
            };
            if reason == QueueCloseReason::Finished {
                for event in visit.events.try_iter() {
                    apply(
                        event,
                        &mut visit.state,
                        &mut textarea,
                        &mut vim,
                        &mut presentation,
                    );
                }
                assert_eq!(textarea_text(&textarea), draft);
                assert!(visit.state.transcript.messages.iter().all(
                    |row| !matches!(row, ChatMessage::System { text, .. } if text == &notice)
                ));
            } else {
                let deadline = std::time::Instant::now() + super::Duration::from_secs(5);
                let is_notice = |row: &ChatMessage| matches!(row, ChatMessage::System { text, .. } if text == &notice);
                let mut delivery = None;
                while !visit.state.transcript.messages.iter().any(is_notice) {
                    let event = visit.events.recv_deadline(deadline).unwrap_or_else(|_| panic!("closed {reason:?} queue did not return its entries (off screen: {off_screen})"));
                    if matches!(event, TuiEvent::QueuedMessagesReturned { ref task_id, .. } if task_id == &row.id)
                    {
                        delivery = Some(event.clone());
                    }
                    apply(
                        event,
                        &mut visit.state,
                        &mut textarea,
                        &mut vim,
                        &mut presentation,
                    );
                }
                let delivery = delivery.expect("live close delivery for this task");
                let rebuilt = TuiEvent::ConversationReprojected {
                    agent_lines: Default::default(),
                    messages: Vec::new(),
                    plan: None,
                };
                for event in [rebuilt, delivery.clone()] {
                    apply(
                        event,
                        &mut visit.state,
                        &mut textarea,
                        &mut vim,
                        &mut presentation,
                    );
                }
                let expected = if off_screen {
                    "newer draft\n\n@missing.txt [Image #1] \n\n@second.txt [Image #2] "
                } else {
                    "@missing.txt [Image #1] \n\n@second.txt [Image #2] "
                };
                assert_eq!(textarea_text(&textarea), expected);
                assert_eq!(
                    ComposerImageState::image_inputs(
                        &visit.state.composer_images.attachments_for_text(expected)
                    ),
                    expected_images
                );
                assert_eq!(
                    visit
                        .state
                        .mention_bindings
                        .bindings()
                        .iter()
                        .map(|binding| binding.start)
                        .collect::<Vec<_>>(),
                    vec![
                        expected.find("@missing").unwrap(),
                        expected.find("@second").unwrap()
                    ]
                );
                assert_eq!(
                    visit
                        .state
                        .transcript
                        .messages
                        .iter()
                        .filter(|row| is_notice(row))
                        .count(),
                    1
                );
                assert_eq!(
                    visit.state.conversation_target().task_id().is_none(),
                    off_screen
                );
                visit.open(&final_row);
                apply(
                    delivery,
                    &mut visit.state,
                    &mut textarea,
                    &mut vim,
                    &mut presentation,
                );
                assert_eq!(textarea_text(&textarea), expected);
            }
            let before_reopen = textarea_text(&textarea);
            visit.open(&final_row);
            assert!(visit.state.finished_child);
            apply(
                TuiEvent::FinishedChildProjection {
                    task_id: final_row.id,
                    main_status: super::SideParentStatus::Idle,
                    projection: None,
                    closed_queue: Some(snapshot),
                },
                &mut visit.state,
                &mut textarea,
                &mut vim,
                &mut presentation,
            );
            assert_eq!(textarea_text(&textarea), before_reopen);
            assert!(sent.is_empty());
            drop(visit);
            test.parent.shutdown();
        }
    }

    #[test]
    fn an_agents_queued_messages_are_listed_in_its_view() {
        let mut test = HeldAgent::start("hold", false, false);
        let row = test.agents(1).pop().unwrap();
        let child = test.child(&row);
        let mut visit = AgentVisit::new(&test.parent);
        crate::hosted_session::announce_runtime_ready(
            &test.parent.thread,
            &visit.view.main_sender(),
            &visit.control,
        );
        add_to_queue(&test.parent.thread, "main only");
        visit.open(&row);
        let (actions, source) = crossbeam_channel::unbounded();
        for text in ["mock_stage3 first for A", "mock_stage3 latest for A"] {
            enter(&mut visit, &actions, text, false, false);
            visit
                .view
                .send_to_agent(
                    &visit.state.submission_target(false),
                    source.try_recv().unwrap(),
                )
                .unwrap_or_else(|refused| panic!("{}", refused.message));
        }
        let expected = queue(&child);
        apply_until_child_queue(&mut visit, &expected);
        let check_child = |state: &mut AppState| {
            let frame = crate::test_support::frame_string(state, 120, 40);
            let first = frame
                .find("↳ mock_stage3 first for A")
                .unwrap_or_else(|| panic!("missing first queue row:\n{frame}"));
            let latest = frame
                .find("↳ mock_stage3 latest for A")
                .unwrap_or_else(|| panic!("missing latest queue row:\n{frame}"));
            assert!(frame.contains("Queued 2") && first < latest, "{frame}");
            assert!(!frame.contains("main only"), "{frame}");
            assert!(
                frame
                    .lines()
                    .position(|line| line.contains("↳ mock_stage3 latest for A"))
                    .unwrap()
                    < usize::from(state.viewport.input_area.unwrap().y)
            );
        };
        check_child(&mut visit.state);

        add_to_queue(&test.parent.thread, "main while hidden");
        visit
            .view
            .handle(super::HostedChildAction::Return, &visit.control);
        visit.apply();
        let main = crate::test_support::frame_string(&mut visit.state, 120, 40);
        assert!(
            main.contains("↳ main only") && main.contains("↳ main while hidden"),
            "{main}"
        );
        assert!(!main.contains("for A"), "{main}");

        visit.open(&row);
        apply_until_child_queue(&mut visit, &expected);
        check_child(&mut visit.state);
        std::fs::write(&*test.child_marker, b"").unwrap();
        test.finish_main();
        drop(visit);
        test.parent.shutdown();
    }

    #[test]
    fn editing_an_agents_queued_message_edits_its_queue() {
        use crate::composer_textarea::{make_textarea, textarea_text};
        use crate::terminal_presentation::{TerminalPresentation, TerminalPresentationProfile};
        use orca_runtime::prompt_queue::PromptQueueAction;

        let mut test = HeldAgent::start("hold", false, false);
        let row = test.agents(1).pop().unwrap();
        let child = test.child(&row);
        add_to_queue(&test.parent.thread, "main only");
        for text in ["mock_stage3 first for A", "mock_stage3 latest for A"] {
            add_to_queue(&child, text);
        }
        let main = queue(&test.parent.thread);
        let mut visit = AgentVisit::new(&test.parent);
        visit.open(&row);
        let (actions, source) = crossbeam_channel::unbounded();
        let theme = crate::theme::Theme::named(orca_core::config::ThemeName::Dark);
        let mut vim = crate::vim::VimState::new(false);
        let mut textarea = make_textarea(&vim, &theme);
        let mut config = crate::test_support::test_run_config();
        let shared = super::Arc::new(super::Mutex::new(config.clone()));
        let mut presentation =
            TerminalPresentation::new(false, TerminalPresentationProfile::from_env());
        let pending = crate::bridge::PendingWorkflowNotifications::new();
        let (mut dispatcher, commands) = crate::action_dispatcher::TuiActionDispatcher::spawn(
            source,
            visit.view.main_sender(),
            visit.control.clone(),
            1,
            1,
        )
        .unwrap();
        let (edit_tx, edits) = crossbeam_channel::unbounded();
        for conflict in [false, true] {
            let before = queue(&child);
            apply_until_child_queue(&mut visit, &before);
            use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};
            let key = KeyEvent::new(KeyCode::Up, KeyModifiers::ALT);
            assert!(crate::queued_input_actions::handle_running_key(
                &Event::Key(key),
                &key,
                &mut visit.state,
                &mut config,
                &shared,
                &edit_tx,
                &mut textarea,
                &mut vim,
                &theme,
            ));
            let action = edits
                .try_recv()
                .expect("Alt+Up should delete from the child queue");
            let latest = before.items.last().unwrap();
            assert!(matches!(&action,
                crate::protocol::UserAction::PromptQueueControl(
                    PromptQueueAction::Delete { expected_revision, id }, target
                ) if *expected_revision == before.revision && id == &latest.id
                    && target == &visit.state.submission_target(false)
            ));
            let conflict_message = if conflict {
                add_to_queue(&child, "mock_stage3 arrived during edit");
                Some(format!(
                    "prompt queue revision conflict; current revision is {}",
                    queue(&child).revision.get()
                ))
            } else {
                None
            };
            actions.send(action).unwrap();
            let deadline = std::time::Instant::now() + super::Duration::from_secs(5);
            while textarea_text(&textarea) != latest.input.text {
                let event = visit
                    .events
                    .recv_deadline(deadline)
                    .expect("child queue edit receipt");
                if let Ok(Some(payload)) = accept_attached_tui_event(&mut visit.state, event) {
                    crate::runtime_event_actions::handle_runtime_event(
                        payload,
                        &mut visit.state,
                        &actions,
                        &pending,
                        &mut textarea,
                        &mut vim,
                        &theme,
                        &mut presentation,
                    );
                }
            }
            let frame = crate::test_support::frame_string(&mut visit.state, 120, 40);
            assert!(frame.contains("↳ mock_stage3 first for A"), "{frame}");
            assert_eq!(
                queue(&child).items.iter().any(|item| item.id == latest.id),
                conflict
            );
            if let Some(message) = conflict_message {
                assert!(frame.contains(&message), "{frame}");
                assert!(
                    frame.contains("↳ mock_stage3 arrived during edit"),
                    "{frame}"
                );
            } else {
                assert!(!frame.contains("↳ mock_stage3 latest for A"), "{frame}");
            }
            assert_eq!(visit.state.status, crate::types::AppStatus::Running);
            assert_eq!(queue(&test.parent.thread), main);
            assert!(commands.is_empty());
        }
        std::fs::write(&*test.child_marker, b"").unwrap();
        test.finish_main();
        dispatcher.shutdown().unwrap();
        drop(visit);
        test.parent.shutdown();
    }

    #[test]
    fn the_queue_rows_follow_the_conversation_on_screen_after_a_rebuild() {
        let mut test = HeldAgent::start("hold", true, false);
        let rows = test.agents(2);
        let (a, b) = (&rows[0], &rows[1]);
        let (child_a, child_b) = (test.child(a), test.child(b));
        add_to_queue(&child_a, "mock_stage3 only A");
        add_to_queue(&child_a, "mock_stage3 late A");
        add_to_queue(&child_b, "mock_stage3 only B");
        let mut visit = AgentVisit::new(&test.parent);
        let open = |row: &BackgroundTaskSummary| super::HostedChildAction::Focus {
            task_id: row.id.clone(),
            expected_revision: row.publication_revision.unwrap(),
        };
        visit.view.handle(open(a), &visit.control);
        let deadline = std::time::Instant::now() + super::Duration::from_secs(5);
        let mut reset_seen = false;
        let a_update = loop {
            let event = visit
                .events
                .recv_deadline(deadline)
                .expect("child reset and queue");
            if let Ok(Some(payload)) = accept_attached_tui_event(&mut visit.state, event) {
                if matches!(&payload, super::TuiEvent::ChildProjectionReset { task_id, .. } if task_id == &a.id)
                {
                    reset_seen = true;
                }
                if matches!(&payload, super::TuiEvent::ChildQueueUpdated { .. }) {
                    assert!(reset_seen, "queue arrived before the projection reset");
                    visit.state.update(payload.clone());
                    break payload;
                }
                visit.state.update(payload);
            }
        };
        let frame = crate::test_support::frame_string(&mut visit.state, 120, 40);
        assert!(
            frame.contains("↳ mock_stage3 only A") && frame.contains("↳ mock_stage3 late A"),
            "{frame}"
        );
        let super::TuiEvent::ChildQueueUpdated {
            thread_id,
            attachment,
            snapshot,
            ..
        } = &a_update
        else {
            unreachable!("captured the first queue update");
        };
        let newer = {
            add_to_queue(&child_a, "mock_stage3 newest A");
            let snapshot = queue(&child_a);
            apply_until_child_queue(&mut visit, &snapshot);
            snapshot
        };
        let projection = SurfaceProjectionState::from_surface_snapshot(
            &super::read_parent_snapshot(&child_a).unwrap(),
        );
        // Simulate the reset from the gap recovery path, followed by an old
        // observation and then the reader's current snapshot.
        visit.state.update(super::TuiEvent::ChildProjectionReset {
            task_id: a.id.clone(),
            main_status: None,
            projection: Box::new(projection),
            input_context: None,
        });
        assert_eq!(
            visit.state.child_input.as_ref().unwrap().thread_id,
            child_a.thread_id()
        );
        visit
            .state
            .update(super::TuiEvent::BackgroundTasksUpdated(vec![
                a.clone(),
                b.clone(),
            ]));
        visit.assert_reopen_stays_in_conversation(&a.id);
        visit.state.update(a_update.clone());
        assert_eq!(visit.state.child_queue.snapshot(), &newer);
        visit.state.update(super::TuiEvent::ChildQueueUpdated {
            thread_id: thread_id.clone(),
            attachment: *attachment,
            snapshot: newer,
            edit: None,
        });
        let frame = crate::test_support::frame_string(&mut visit.state, 120, 40);
        assert!(
            frame.contains("Queued 3") && frame.contains("latest: mock_stage3 newest A"),
            "{frame}"
        );

        visit.open(b);
        let snapshot_b = queue(&child_b);
        apply_until_child_queue(&mut visit, &snapshot_b);
        for (thread_id, attachment) in [
            (thread_id.clone(), *attachment),
            (
                thread_id.clone(),
                visit.state.active_session_attachment.unwrap(),
            ),
            (child_b.thread_id().to_owned(), *attachment),
        ] {
            visit.state.update(super::TuiEvent::ChildQueueUpdated {
                thread_id,
                attachment,
                snapshot: snapshot.clone(),
                edit: None,
            });
        }
        assert_eq!(
            visit.state.child_queue.snapshot(),
            &snapshot_b,
            "a retired child overwrote the focused queue"
        );
        let frame = crate::test_support::frame_string(&mut visit.state, 120, 40);
        assert!(frame.contains("↳ mock_stage3 only B"), "{frame}");
        assert!(
            !frame.contains("only A") && !frame.contains("late A"),
            "{frame}"
        );
        std::fs::write(&*test.child_marker, b"").unwrap();
        std::fs::write(&*test.other_marker, b"").unwrap();
        test.finish_main();
        drop(visit);
        test.parent.shutdown();
    }

    fn check_pending_child_edit(next_view: Option<&str>) {
        use crate::protocol::{ChildInputContext, ChildQueueEdit, TuiEvent, UserAction};
        use orca_runtime::prompt_queue::{PromptQueueAction, PromptQueueState};

        let child = ChildThread::start();
        let mut state = AgentVisit::new(&child).state;
        let snapshot = super::read_parent_snapshot(&child.thread).unwrap();
        let thread_id = child.thread.thread_id().to_owned();
        let context = ChildInputContext {
            scheduled_label: None,
            owner: "main".into(),
            thread_id: thread_id.clone(),
            surface: child.thread.typed_surface(),
            roots: Vec::new(),
        };
        let projection = || Box::new(SurfaceProjectionState::from_surface_snapshot(&snapshot));
        let attachment = state.active_session_attachment.unwrap();
        let (actions, _) = crossbeam_channel::unbounded::<UserAction>();
        let pending = crate::bridge::PendingWorkflowNotifications::new();
        let theme = crate::theme::Theme::named(orca_core::config::ThemeName::Dark);
        let mut vim = crate::vim::VimState::new(false);
        let mut textarea =
            crate::composer_textarea::make_textarea_with_text("newer draft", &vim, &theme);
        let mut presentation = crate::terminal_presentation::TerminalPresentation::new(
            false,
            crate::terminal_presentation::TerminalPresentationProfile::from_env(),
        );
        let mut handle =
            |event, state: &mut AppState, textarea: &mut ratatui_textarea::TextArea| {
                crate::runtime_event_actions::handle_runtime_event(
                    event,
                    state,
                    &actions,
                    &pending,
                    textarea,
                    &mut vim,
                    &theme,
                    &mut presentation,
                );
            };
        handle(
            TuiEvent::ChildProjectionReset {
                task_id: "first".into(),
                main_status: None,
                projection: projection(),
                input_context: Some(context),
            },
            &mut state,
            &mut textarea,
        );
        let mut queue = PromptQueueState::from_snapshot(Default::default());
        let waiting = queue
            .apply(
                PromptQueueAction::Add {
                    input: "waiting message".into(),
                },
                1,
            )
            .unwrap();
        handle(
            TuiEvent::ChildQueueUpdated {
                thread_id: thread_id.clone(),
                attachment,
                snapshot: waiting.clone(),
                edit: None,
            },
            &mut state,
            &mut textarea,
        );
        let delete = state
            .begin_latest_queued_edit()
            .expect("waiting message can be edited");
        let id = waiting.items[0].id.clone();

        let reset = match next_view {
            None => TuiEvent::ReturnedMainProjection(projection(), None),
            Some(task_id) => TuiEvent::ChildProjectionReset {
                task_id: task_id.into(),
                main_status: None,
                projection: projection(),
                input_context: None,
            },
        };
        handle(reset, &mut state, &mut textarea);
        let text_before_receipt = crate::composer_textarea::textarea_text(&textarea);
        let target = state.conversation_target().task_id().map(str::to_owned);
        handle(
            TuiEvent::ChildQueueUpdated {
                thread_id,
                attachment,
                snapshot: queue.apply(delete, 2).unwrap(),
                edit: Some(ChildQueueEdit::Deleted(id)),
            },
            &mut state,
            &mut textarea,
        );
        child.shutdown();

        assert_eq!(target.as_deref(), next_view);
        if next_view == Some("first") {
            assert_eq!(text_before_receipt, "newer draft");
            assert_eq!(
                crate::composer_textarea::textarea_text(&textarea),
                "waiting message"
            );
        } else {
            assert_eq!(text_before_receipt, "newer draft\n\nwaiting message");
            assert_eq!(
                crate::composer_textarea::textarea_text(&textarea),
                text_before_receipt
            );
        }
    }

    #[test]
    fn pending_child_edit_returns_to_the_draft_on_main() {
        check_pending_child_edit(None);
    }

    #[test]
    fn pending_child_edit_returns_to_the_draft_on_opening_another_agent() {
        check_pending_child_edit(Some("second"));
    }

    #[test]
    fn pending_child_edit_waits_for_its_receipt_across_a_same_child_gap() {
        check_pending_child_edit(Some("first"));
    }

    fn check_enter_in_agents_view(main_idle: bool) {
        let mut test = HeldAgent::start("hold", false, main_idle);
        let row = test.agents(1).pop().unwrap();
        let child = test.child(&row);
        wait_for_surface(&child, |snapshot| {
            snapshot
                .assistant_streams
                .iter()
                .any(|stream| stream.text.as_str().contains("stage3 started hold"))
                .then_some(())
        });
        if main_idle {
            test.finish_main();
            assert!(!test.parent.thread.is_busy());
        } else {
            assert!(test.parent.thread.is_busy());
        }
        let mut visit = AgentVisit::new(&test.parent);
        let (events_tx, receipts) = crossbeam_channel::unbounded();
        crate::hosted_session::announce_runtime_ready(
            &test.parent.thread,
            &visit.view.main_sender(),
            &visit.control,
        );
        visit.open(&row);
        let (actions, source) = crossbeam_channel::unbounded();
        let (mut dispatcher, commands) = crate::action_dispatcher::TuiActionDispatcher::spawn(
            source,
            events_tx,
            visit.control.clone(),
            1,
            1,
        )
        .unwrap();
        let before = queue(&test.parent.thread);
        let main_operations = super::read_parent_snapshot(&test.parent.thread)
            .unwrap()
            .operation_history
            .len();
        let prompt = "mock_stage3 last for A";
        enter(&mut visit, &actions, prompt, main_idle, false);
        actions
            .send(crate::protocol::UserAction::OpenToolImages {
                call_id: "barrier".into(),
            })
            .unwrap();
        let deadline = std::time::Instant::now() + super::Duration::from_secs(5);
        assert!(
            commands.recv_deadline(deadline).is_ok(),
            "dispatcher did not reach the barrier"
        );
        let received: Vec<_> = receipts.try_iter().collect();
        assert!(
            !received.iter().any(|event| matches!(
                event,
                super::TuiEvent::RefusedElsewhere { .. }
                    | super::TuiEvent::SubmissionRejected { .. }
            )),
            "{received:?}"
        );
        wait_for_queue(&child, |snapshot| {
            snapshot.items.iter().any(|item| item.input.text == prompt)
        });
        assert_eq!(queue(&test.parent.thread), before);
        if main_idle {
            assert!(!test.parent.thread.is_busy());
            let snapshot = super::read_parent_snapshot(&test.parent.thread).unwrap();
            assert_eq!(snapshot.operation_history.len(), main_operations);
            assert!(snapshot.foreground_operation.is_none());
            assert!(
                matches!(&snapshot.operation_history.last().unwrap().terminal.as_ref().unwrap().terminal,
                orca_runtime::surface::OperationTerminal::Failed { message, .. }
                    if message.as_str() == "assistant response did not contain content or tool calls")
            );
        }
        std::fs::write(&*test.child_marker, b"").unwrap();
        if main_idle {
            let closed = wait_for_queue(&child, |snapshot| snapshot.closed.is_some());
            let surface = super::read_parent_snapshot(&child).unwrap();
            let terminals: Vec<_> = surface
                .operation_history
                .iter()
                .map(|op| (&op.operation_id, &op.terminal))
                .collect();
            assert_eq!(
                closed.closed.as_ref().unwrap().reason,
                orca_runtime::prompt_queue::QueueCloseReason::Finished,
                "child queue: {closed:?}; child terminals: {terminals:?}"
            );
        }
        let deadline = std::time::Instant::now() + super::Duration::from_secs(5);
        while count_user(&visit.state, prompt) == 0 {
            let event = visit.events.recv_deadline(deadline).expect("live user row");
            if let Ok(Some(payload)) = accept_attached_tui_event(&mut visit.state, event) {
                visit.state.update(payload);
            }
        }
        visit.apply();
        assert_eq!(count_user(&visit.state, prompt), 1);
        let finished = wait_for_surface(&test.parent.thread, |snapshot| {
            SurfaceProjectionState::from_surface_snapshot(snapshot)
                .workflow_tasks
                .into_iter()
                .find(|task| task.id == row.id && task.status == TaskStatus::Completed)
        });
        visit
            .view
            .handle(super::HostedChildAction::Return, &visit.control);
        visit.apply();
        assert_eq!(count_user(&visit.state, prompt), 0);
        visit.open(&finished);
        test.finish_main();
        assert_eq!(count_user(&visit.state, prompt), 1);
        dispatcher.shutdown().unwrap();
        drop(visit);
        let ChildThread {
            thread,
            host,
            mut config,
            home,
        } = test.parent;
        let main_id = thread.thread_id().to_owned();
        thread.shutdown().unwrap();
        host.shutdown().unwrap();
        config.history_mode = orca_core::config::HistoryMode::Resume("latest".into());
        let host = orca_runtime::runtime_host::RuntimeHost::start().unwrap();
        let thread = host.start_thread(config.clone(), "latest").unwrap();
        assert_eq!(thread.thread_id(), main_id);
        let cold_parent = ChildThread {
            config,
            thread,
            host,
            home,
        };
        let mut visit = AgentVisit::new(&cold_parent);
        visit.open(&agent_row(&cold_parent));
        assert_eq!(count_user(&visit.state, prompt), 1);
        visit
            .view
            .handle(super::HostedChildAction::Return, &visit.control);
        visit.apply();
        assert_eq!(count_user(&visit.state, prompt), 0);
        cold_parent.shutdown();
    }

    #[test]
    fn enter_in_a_running_agents_view_queues_for_that_agent() {
        check_enter_in_agents_view(false);
    }

    #[test]
    fn enter_in_a_running_agents_view_queues_for_the_agent_while_main_is_idle() {
        check_enter_in_agents_view(true);
    }

    #[test]
    fn an_agent_steer_stamp_uses_the_displayed_operation_after_the_runtime_shuts_down() {
        use crate::protocol::{ChildInputContext, MessageTarget};

        let child = ChildThread::start();
        let mut state = AgentVisit::new(&child).state;
        let projection = SurfaceProjectionState::from_surface_snapshot(
            &super::read_parent_snapshot(&child.thread).unwrap(),
        );
        let thread = child.thread.thread_id().to_owned();
        let task_id = "child".to_owned();
        state.update(super::TuiEvent::ChildProjectionReset {
            task_id: task_id.clone(),
            main_status: None,
            projection: Box::new(projection),
            input_context: Some(ChildInputContext {
                scheduled_label: None,
                owner: "main".into(),
                thread_id: thread.clone(),
                surface: child.thread.typed_surface(),
                roots: Vec::new(),
            }),
        });
        child.shutdown();
        let displayed = orca_runtime::surface::SurfaceOperationId::try_from_bytes([
            0x01, 0x8f, 0, 0, 0, 0, 0x70, 0, 0x80, 0, 0, 0, 0, 0, 0, 5,
        ])
        .unwrap();
        state.replace_surface_operation_for_test(Some(displayed.clone()), None);

        let target = state.submission_target(true);
        assert_eq!(
            target.destination,
            MessageTarget::Agent {
                owner: "main".into(),
                task_id,
                thread,
            }
        );
        assert_eq!(target.operation, Some(displayed));
        assert_eq!(state.submission_target(false).operation, None);
    }

    #[test]
    fn a_delayed_agent_steer_queues_first_when_the_child_runs_a_later_operation() {
        use orca_runtime::prompt_queue::PromptQueueAction;

        let mut test = HeldAgent::start("hold", false, false);
        let row = test.agents(1).pop().unwrap();
        let child = test.child(&row);
        let first = wait_for_surface(&child, |snapshot| {
            let operation = snapshot.foreground_operation.as_ref()?;
            snapshot
                .assistant_streams
                .iter()
                .any(|stream| stream.text.as_str().contains("stage3 started hold"))
                .then(|| operation.operation_id.clone())
        });
        let mut visit = AgentVisit::new(&test.parent);
        visit.open(&row);
        assert_eq!(visit.state.foreground_operation_id(), Some(&first));
        let (hold, held) = crossbeam_channel::bounded(1);
        let urgent = "delayed steer for the first operation";
        enter(&mut visit, &hold, urgent, false, true);
        let action = held.try_recv().unwrap();
        assert_eq!(
            action.submission_target().unwrap().operation.as_ref(),
            Some(&first)
        );

        let second_marker = ReleaseOnDrop(test.parent.home.path().join("release-second"));
        child
            .prompt_queue(PromptQueueAction::Add {
                input: format!("mock_stage3 second {}", second_marker.display()).into(),
            })
            .unwrap();
        std::fs::write(&*test.child_marker, b"").unwrap();
        wait_for_surface(&child, |snapshot| {
            let operation = snapshot.foreground_operation.as_ref()?;
            (operation.operation_id != first
                && operation.terminal.is_none()
                && snapshot
                    .assistant_streams
                    .iter()
                    .any(|stream| stream.text.as_str().contains("stage3 started second")))
            .then_some(())
        });
        let (actions, source) = crossbeam_channel::unbounded();
        let (send, _events) = crossbeam_channel::unbounded();
        let (mut dispatcher, commands) = crate::action_dispatcher::TuiActionDispatcher::spawn(
            source,
            send,
            visit.control.clone(),
            1,
            1,
        )
        .unwrap();
        let ordinary = "ordinary queued follow-up";
        enter(&mut visit, &actions, ordinary, false, false);
        wait_for_queue(&child, |snapshot| {
            snapshot
                .items
                .iter()
                .any(|item| item.input.text == ordinary)
        });
        actions.send(action).unwrap();
        actions
            .send(crate::protocol::UserAction::OpenToolImages {
                call_id: "delayed steer barrier".into(),
            })
            .unwrap();
        commands
            .recv_timeout(super::Duration::from_secs(5))
            .unwrap();
        let queued = queue(&child);
        let pending: Vec<_> = queued.items[usize::from(queued.running_item().is_some())..]
            .iter()
            .map(|item| item.input.text.as_str())
            .collect();
        assert_eq!(pending, [urgent, ordinary]);

        std::fs::write(&*second_marker, b"").unwrap();
        dispatcher.shutdown().unwrap();
        test.finish_main();
        drop(visit);
        test.parent.shutdown();
    }

    #[test]
    fn ctrl_enter_in_a_running_agents_view_steers_its_operation() {
        let mut test = HeldAgent::start("steer", false, false);
        let row = test.agents(1).pop().unwrap();
        let child = test.child(&row);
        wait_for_surface(&child, |snapshot| {
            snapshot
                .assistant_streams
                .iter()
                .any(|stream| stream.text.as_str().contains("stage3 started steer"))
                .then_some(())
        });
        let mut visit = AgentVisit::new(&test.parent);
        visit.open(&row);
        let (actions, source) = crossbeam_channel::unbounded();
        let (send, events) = crossbeam_channel::unbounded();
        let (mut dispatcher, commands) = crate::action_dispatcher::TuiActionDispatcher::spawn(
            source,
            send,
            visit.control.clone(),
            1,
            1,
        )
        .unwrap();
        let before = queue(&test.parent.thread);
        let prompt = "steer for A only\nmock_history_echo";
        enter(&mut visit, &actions, prompt, false, true);
        actions
            .send(crate::protocol::UserAction::OpenToolImages {
                call_id: "barrier".into(),
            })
            .unwrap();
        commands
            .recv_timeout(super::Duration::from_secs(5))
            .unwrap();
        let receipts: Vec<_> = events.try_iter().collect();
        assert!(
            !receipts.iter().any(|event| matches!(
                event,
                super::TuiEvent::RefusedElsewhere { .. }
                    | super::TuiEvent::SubmissionRejected { .. }
            )),
            "{receipts:?}"
        );
        assert!(queue(&child).items.is_empty());
        let normal = "regular follow-up";
        enter(&mut visit, &actions, normal, false, false);
        wait_for_queue(&child, |snapshot| {
            snapshot.items.iter().any(|item| item.input.text == normal)
        });
        let text = "Read @child.txt";
        let bindings = orca_runtime::mentions::MentionBindings::from_bindings(
            text,
            vec![orca_runtime::mentions::MentionBinding {
                start: "Read ".len(),
                end: text.len(),
                visible: "@child.txt".into(),
                target: orca_runtime::mentions::MentionTarget::File {
                    root: test.parent.home.path().to_path_buf(),
                    path: "child.txt".into(),
                    kind: orca_runtime::mentions::MentionFileKind::File,
                },
            }],
        );
        std::fs::write(
            test.parent.home.path().join("child.txt"),
            "child workspace contents",
        )
        .unwrap();
        visit.state.mention_bindings = bindings;
        let (insertion, expected_images) = crate::action_dispatcher::tests::paste_test_image(
            &mut visit.state.composer_images,
            text,
        );
        let with_image = format!("{text}{insertion}");
        enter(&mut visit, &actions, &with_image, false, true);
        actions
            .send(crate::protocol::UserAction::OpenToolImages {
                call_id: "image barrier".into(),
            })
            .unwrap();
        commands
            .recv_timeout(super::Duration::from_secs(5))
            .unwrap();
        let queued = wait_for_queue(&child, |snapshot| {
            snapshot
                .items
                .first()
                .is_some_and(|item| !item.input.images.is_empty())
        });
        assert_eq!(queued.items.len(), 2);
        assert_eq!(queued.items[0].input.text, text);
        assert_eq!(
            queued.items[0].input.images,
            crate::composer_images::ComposerImageState::image_inputs(&expected_images)
        );
        assert!(!queued.items[0].input.mention_bindings.is_empty());
        assert_eq!(queued.items[1].input.text, normal);
        std::fs::write(&*test.child_marker, b"").unwrap();
        let finished = wait_for_surface(&test.parent.thread, |snapshot| {
            SurfaceProjectionState::from_surface_snapshot(snapshot)
                .workflow_tasks
                .into_iter()
                .find(|task| task.id == row.id && task.status == TaskStatus::Completed)
        });
        visit
            .view
            .handle(super::HostedChildAction::Return, &visit.control);
        visit.apply();
        visit.open(&finished);
        assert!(visit.state.transcript.messages.iter().any(|row| matches!(row, crate::transcript_state::ChatMessage::Assistant(text) if text.starts_with("Mock history users:") && text.ends_with(prompt))), "{:?}", visit.state.transcript.messages);
        let saved = orca_runtime::thread_store::load_session(child.session_id().unwrap()).unwrap();
        assert!(saved.messages.iter().any(|message| matches!(message, orca_core::conversation::Message::User { content, .. } if content.contains("child workspace contents"))));
        assert_eq!(queue(&test.parent.thread), before);
        dispatcher.shutdown().unwrap();
        test.finish_main();
        let main =
            orca_runtime::thread_store::load_session(test.parent.thread.session_id().unwrap())
                .unwrap();
        assert!(!main.messages.iter().any(|message| matches!(message, orca_core::conversation::Message::User { content, .. } if content.contains(prompt))));
    }

    #[test]
    fn a_held_message_keeps_its_target_across_a_return() {
        let mut test = HeldAgent::start("hold", true, false);
        let rows = test.agents(2);
        let a = rows
            .iter()
            .find(|row| row.description.contains("release-child"))
            .unwrap();
        let b = rows
            .iter()
            .find(|row| row.description.contains("release-sibling"))
            .unwrap();
        let child = test.child(a);
        let other = test.child(b);
        for runtime in [&child, &other] {
            wait_for_surface(runtime, |snapshot| {
                (!snapshot.assistant_streams.is_empty()).then_some(())
            });
        }
        let mut visit = AgentVisit::new(&test.parent);
        crate::hosted_session::announce_runtime_ready(
            &test.parent.thread,
            &visit.view.main_sender(),
            &visit.control,
        );
        visit.apply();
        let (actions, source) = crossbeam_channel::unbounded();
        let (send, events) = crossbeam_channel::unbounded();
        let (mut dispatcher, commands) = crate::action_dispatcher::TuiActionDispatcher::spawn(
            source,
            send,
            visit.control.clone(),
            1,
            1,
        )
        .unwrap();
        let config = super::Arc::new(super::Mutex::new(test.parent.config.clone()));
        let preloaded = super::Arc::new(super::Mutex::new(None));
        let host = test.parent.host.handle();
        let mut main = Some(test.parent.thread.clone());
        for (from, to, prompt) in [
            (Some(a), None, "child to main"),
            (None, Some(a), "main to child"),
            (Some(a), Some(b), "agent to sibling"),
            (Some(a), Some(a), "agent ended"),
        ] {
            visit
                .view
                .handle(super::HostedChildAction::Return, &visit.control);
            visit.apply();
            if let Some(from) = from {
                visit.open(from);
            }
            actions
                .send(crate::protocol::UserAction::OpenToolImages {
                    call_id: "barrier".into(),
                })
                .unwrap();
            let token = visit.state.new_submit_token();
            visit.state.awaited_turn = Some(token);
            enter(&mut visit, &actions, prompt, false, false);
            assert_eq!(visit.state.held_submissions.len(), 1);
            if prompt == "agent ended" {
                std::fs::write(&*test.child_marker, b"").unwrap();
                wait_for_queue(&child, |snapshot| snapshot.closed.is_some());
            } else if let Some(to) = to {
                visit.open(to);
            } else {
                visit
                    .view
                    .handle(super::HostedChildAction::Return, &visit.control);
                visit.apply();
            }
            let deadline = std::time::Instant::now() + super::Duration::from_secs(5);
            while commands.is_empty() {
                assert!(
                    std::time::Instant::now() < deadline,
                    "dispatcher never filled controller mailbox"
                );
                std::thread::yield_now();
            }
            assert!(
                commands.is_full(),
                "controller command must still occupy its only mailbox slot"
            );
            crate::idle_submit_actions::release_held_submissions(
                &mut visit.state,
                &actions,
                Some(token),
            );
            assert!(matches!(
                commands.recv_timeout(super::Duration::from_secs(5)),
                Ok(crate::protocol::UserAction::OpenToolImages { .. })
            ));
            if prompt == "agent ended" {
                let event = events.recv_timeout(super::Duration::from_secs(5)).unwrap();
                assert!(
                    matches!(event, super::TuiEvent::RefusedElsewhere { prompt: Some(text), message, .. } if text == prompt && message == "this agent has finished: return to the main conversation to send a message")
                );
                assert!(
                    test.parent
                        .thread
                        .task_registry()
                        .list()
                        .iter()
                        .any(|record| record.id == b.id && record.status == TaskStatus::Running)
                );
                assert!(
                    super::read_parent_snapshot(&other)
                        .unwrap()
                        .foreground_operation
                        .is_some()
                );
            } else {
                if from.is_none() {
                    let crate::protocol::UserAction::QueuePrompt {
                        target,
                        prompt,
                        bindings,
                        images,
                    } = commands
                        .recv_timeout(super::Duration::from_secs(5))
                        .unwrap()
                    else {
                        panic!("main follow-up did not reach controller")
                    };
                    assert_eq!(
                        target.main_thread.as_deref(),
                        Some(test.parent.thread.thread_id())
                    );
                    assert!(crate::hosted_view::HostedView::controller_accepts(
                        &target,
                        main.as_ref(),
                        Some(SessionAttachmentId::new(1)),
                        false
                    ));
                    crate::hosted_submission::handle_hosted_queued_prompt(
                        prompt,
                        bindings,
                        images,
                        &config,
                        &preloaded,
                        &mut main,
                        &visit.view.main_sender(),
                        &visit.control,
                        &host,
                    );
                }
                let destination = if from.is_some() {
                    &child
                } else {
                    &test.parent.thread
                };
                wait_for_queue(destination, |snapshot| {
                    snapshot.items.iter().any(|item| item.input.text == prompt)
                });
                assert!(
                    !queue(&other)
                        .items
                        .iter()
                        .any(|item| item.input.text == prompt)
                );
                assert!(
                    !queue(if from.is_some() {
                        &test.parent.thread
                    } else {
                        &child
                    })
                    .items
                    .iter()
                    .any(|item| item.input.text == prompt)
                );
            }
        }
        dispatcher.shutdown().unwrap();
        std::fs::write(&*test.other_marker, b"").unwrap();
        test.finish_main();
    }

    #[test]
    fn the_controller_stays_on_main_while_an_agent_is_on_screen() {
        use crate::protocol::UserAction;
        use crate::test_support::hosted_tui::Tui;
        let home = crate::test_support::isolate_orca_home();
        let a = ReleaseOnDrop(home.path().join("release-first"));
        let b = ReleaseOnDrop(home.path().join("release-second"));
        let mut config = crate::test_support::test_run_config();
        config.cwd = Some(home.path().to_path_buf());
        config.history_mode = orca_core::config::HistoryMode::Record;
        config.approval_mode = orca_core::approval_types::ApprovalMode::FullAuto;
        config.subagents.max_depth = 3;
        let mut tui = Tui::start(config);
        tui.send(&format!(
            "subagent batch async mock_stage3 hold {}\nmock_second_child mock_stage3 hold {}",
            a.display(),
            b.display()
        ));
        tui.until("two bound agents", |state| {
            state
                .workflow_tasks()
                .iter()
                .filter(|row| {
                    row.status == TaskStatus::Running && row.subagent_child_thread_id.is_some()
                })
                .count()
                == 2
        });
        let control = tui.control();
        let main = control.runtime_thread().unwrap();
        let assert_main = || {
            assert_eq!(
                control.runtime_thread().unwrap().thread_id(),
                main.thread_id()
            )
        };
        assert!(tui.state.conversation_target().task_id().is_none());
        assert_main();
        let row = |marker: &str| {
            tui.state
                .workflow_tasks()
                .iter()
                .find(|row| row.description.contains(marker))
                .unwrap()
                .clone()
        };
        let first = row("release-first");
        let second = row("release-second");
        for row in [&first, &first, &second] {
            let before = tui.state.active_session_attachment;
            tui.state
                .event_tx
                .send(UserAction::FocusChildThread {
                    task_id: row.id.clone(),
                    expected_revision: row.publication_revision.unwrap(),
                })
                .unwrap();
            tui.until("focused agent attachment", |state| {
                state.conversation_target().task_id() == Some(row.id.as_str())
                    && state.active_session_attachment != before
            });
            assert_main();
        }
        tui.state
            .event_tx
            .send(UserAction::ReturnToParentThread)
            .unwrap();
        tui.until("return to main", |state| {
            state.conversation_target().task_id().is_none()
        });
        assert_main();
        std::fs::write(&*a, b"").unwrap();
        std::fs::write(&*b, b"").unwrap();
        tui.until("main turn ends", |state| {
            state.status == crate::types::AppStatus::Idle
        });
        let prompt = "mock_stage3 last after returning";
        tui.send(prompt);
        tui.until("main reply after returning", |state| state.transcript.messages.iter().any(|row| matches!(row, crate::transcript_state::ChatMessage::Assistant(text) if text == "stage3 reply last")) && state.status == crate::types::AppStatus::Idle);
        let saved = orca_runtime::thread_store::load_session(main.session_id().unwrap()).unwrap();
        assert_eq!(saved.messages.iter().filter(|message| matches!(message, orca_core::conversation::Message::User { content, .. } if content == prompt)).count(), 1);
        assert_main();
        tui.quit();
    }

    #[test]
    fn a_kept_child_retry_is_visible_only_until_its_read_only_view() {
        use super::live_child_for_test::StagedRetry;
        use orca_runtime::runtime_host::RuntimeHost;

        let child_prompt = "retry in a kept child";
        let (executor, retry) = StagedRetry::new(child_prompt);
        let parent = ChildThread::with_host(
            || RuntimeHost::start_with_executor(super::Arc::new(executor)).unwrap(),
            |config| config.approval_mode = orca_core::approval_types::ApprovalMode::FullAuto,
        );
        parent.host.handle().keep_subagents_in_process();
        let (sender, events) = crossbeam_channel::unbounded();
        let prompt = format!("subagent async {child_prompt}");
        let thread = parent.thread.clone();
        let config = parent.config.clone();
        let worker = std::thread::spawn(move || run_child_turn(&thread, config, &prompt, &sender));
        let timeout = super::Duration::from_secs(10);
        let deadline = std::time::Instant::now() + timeout;
        let row = loop {
            if let super::TuiEvent::SurfaceProjectionSynced(projection) =
                events.recv_deadline(deadline).unwrap().into_test_payload()
                && let Some(row) = projection.workflow_tasks.iter().find(|row| {
                    row.status == TaskStatus::Running && row.subagent_child_thread_id.is_some()
                })
            {
                break row.clone();
            }
        };
        retry.started.recv_deadline(deadline).unwrap();
        let mut visit = AgentVisit::new(&parent);
        visit.open(&row);
        retry.publish.send(()).unwrap();
        while visit.state.provider_retry.is_none() {
            let event = visit.events.recv_deadline(deadline).unwrap();
            if let Ok(Some(payload)) = accept_attached_tui_event(&mut visit.state, event) {
                visit.state.update(payload);
            }
        }
        let frame = crate::test_support::frame_string(&mut visit.state, 120, 40);
        assert!(
            frame.contains("Retrying in") && frame.contains("controlled test retry"),
            "{frame}"
        );
        let bound_thread_id = row.subagent_child_thread_id.clone().unwrap();
        let attachment = visit.state.active_session_attachment.unwrap();
        assert!(!visit.state.finished_child);
        retry.finish.send(()).unwrap();
        worker.join().unwrap();
        let deadline = std::time::Instant::now() + timeout;
        let ended = loop {
            let current = agent_row(&parent);
            if current.status == TaskStatus::Completed {
                break current;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "main did not publish the child's end"
            );
            std::thread::sleep(super::Duration::from_millis(10));
        };
        assert_eq!(
            (&ended.id, &ended.name, &ended.subagent_child_thread_id),
            (&row.id, &row.name, &row.subagent_child_thread_id)
        );
        let finished = |attachment| {
            super::HostedChildAction::Finished(super::FinishedTask {
                attachment,
                task_id: row.id.clone(),
                bound_thread_id: bound_thread_id.clone(),
            })
        };
        visit.view.handle(finished(attachment), &visit.control);
        visit.apply();
        assert!(visit.state.finished_child);
        assert_eq!(
            visit.state.conversation_target().task_id(),
            Some(row.id.as_str())
        );
        assert!(visit.state.provider_retry.is_none());
        let frame = crate::test_support::frame_string(&mut visit.state, 120, 40);
        assert!(!frame.contains("Retrying in"), "{frame}");
        let static_attachment = visit.state.active_session_attachment.unwrap();
        visit
            .view
            .handle(finished(static_attachment), &visit.control);
        visit.apply();
        assert_eq!(
            visit.state.active_session_attachment,
            Some(static_attachment)
        );
        assert!(visit.view.close().unwrap().interactive.is_none());
        parent.shutdown();
    }

    fn agent_row(parent: &ChildThread) -> BackgroundTaskSummary {
        let snapshot = super::read_parent_snapshot(&parent.thread).unwrap();
        SurfaceProjectionState::from_surface_snapshot(&snapshot)
            .workflow_tasks
            .into_iter()
            .find(|row| {
                row.task_type == TaskType::Subagent && row.subagent_child_thread_id.is_some()
            })
            .unwrap()
    }

    fn finished_nested() -> (ChildThread, BackgroundTaskSummary) {
        let parent = parent_with_kept_agents();
        let (sender, _events) = crossbeam_channel::unbounded();
        run_child_turn(
            &parent.thread,
            parent.config.clone(),
            "subagent sync subagent sync mock_usage",
            &sender,
        );
        let row = agent_row(&parent);
        assert_eq!(row.status, TaskStatus::Completed);
        (parent, row)
    }

    #[test]
    fn a_finished_kept_agents_thread_refuses_another_turn() {
        use orca_runtime::surface::OperationTerminal;

        let (parent, original) = finished_nested();
        let child_id = original.subagent_child_thread_id.as_deref().unwrap();
        let child = parent.host.handle().resolve_live_thread(child_id).unwrap();
        let prompt = "second task on the same kept thread";
        let (sender, _events) = crossbeam_channel::unbounded();
        assert_eq!(
            child_turn_status(&child, parent.config.clone(), prompt, &sender),
            "failed"
        );
        let snapshot = super::read_parent_snapshot(&child).unwrap();
        let terminal = &snapshot
            .operation_history
            .last()
            .unwrap()
            .terminal
            .as_ref()
            .unwrap()
            .terminal;
        assert!(
            matches!(terminal, OperationTerminal::Failed { message, .. }
                if message.as_str() == "the agent has finished"),
            "{terminal:?}"
        );
        let bound_tasks = parent
            .thread
            .task_registry()
            .list()
            .into_iter()
            .filter(|task| task.subagent_child_thread_id.as_deref() == Some(child_id))
            .map(|task| task.id)
            .collect::<Vec<_>>();
        assert_eq!(bound_tasks, [original.id.clone()]);

        let mut live = AgentVisit::new(&parent);
        live.open(&original);
        let resumed_parent = resume_parent(parent);
        let mut cold = AgentVisit::new(&resumed_parent);
        cold.open(&original);
        resumed_parent.shutdown();
        // The refused prompt currently appears in both read-only transcripts.
        assert!(live.state.finished_child && cold.state.finished_child);
    }

    fn resume_parent(parent: ChildThread) -> ChildThread {
        let ChildThread {
            thread,
            host,
            mut config,
            home,
        } = parent;
        config.history_mode = orca_core::config::HistoryMode::Resume(thread.thread_id().into());
        thread.shutdown().unwrap();
        host.shutdown().unwrap();
        let host = orca_runtime::runtime_host::RuntimeHost::start().unwrap();
        let thread = host.start_thread(config.clone(), "resumed main").unwrap();
        ChildThread {
            thread,
            host,
            config,
            home,
        }
    }

    #[test]
    fn finished_child_write_keeps_its_saved_diff_after_resume() {
        use orca_core::conversation::Message;

        let parent = parent_with_kept_agents();
        let (sender, _events) = crossbeam_channel::unbounded();
        let file = "stage3-patch.txt";
        let hunk = "stage3 distinct one-line patch 197";
        let args = serde_json::json!({ "path": file, "content": format!("{hunk}\n") });
        run_child_turn(
            &parent.thread,
            parent.config.clone(),
            &format!("subagent sync mock_stream_tool_delay_ms 0 mock_write_file {args}"),
            &sender,
        );
        let row = agent_row(&parent);
        let frame = |parent: &ChildThread| {
            let mut visit = AgentVisit::new(parent);
            visit.open(&row);
            assert!(visit.state.finished_child);
            crate::test_support::frame_string(&mut visit.state, 120, 40)
        };
        let live = frame(&parent);
        std::fs::remove_file(parent.home.path().join(file)).unwrap();
        let resumed = resume_parent(parent);
        let cold = frame(&resumed);
        let mut saved = crate::hosted_session::load_saved_history_fallback(
            row.subagent_child_thread_id.as_deref().unwrap(),
        )
        .unwrap();
        assert!(
            saved.messages.iter().any(|message| matches!(message,
                Message::Assistant { content: None, reasoning_content: None, tool_calls, .. }
                    if tool_calls.iter().any(|call| call.function_name == "write_file")
            )),
            "the saved fixture must include an assistant message containing only a write call"
        );
        let log = std::fs::read_to_string(&saved.path).unwrap();
        resumed.shutdown();
        for (label, frame) in [("live", live), ("resumed", cold)] {
            assert!(
                !frame.contains("Previous assistant requested tools"),
                "{label}\n{frame}"
            );
            assert!(
                frame.contains("✎ write  stage3-patch.txt  +1 −0"),
                "{label}\n{frame}"
            );
            assert!(
                frame
                    .lines()
                    .any(|line| line.contains(&format!("+ {hunk}"))),
                "{label}\n{frame}"
            );
        }
        let temp = tempfile::tempdir().unwrap();
        saved.path = temp.path().join("session.jsonl");
        std::fs::write(&saved.path, &log).unwrap();
        assert_eq!(saved.saved_tool_diffs().len(), 1);
        let mut uncommitted = String::new();
        let mut completion = None;
        for line in log.lines() {
            let record: serde_json::Value = serde_json::from_str(line).unwrap();
            if record["type"] == "runtime.surface_commit.prepared"
                && line.contains("\"UnifiedDiff\"")
            {
                completion = record["commit_id"].as_str().map(str::to_owned);
            }
            if record["type"] == "runtime.surface_commit.committed"
                && completion.as_deref() == record["commit_id"].as_str()
            {
                continue;
            }
            uncommitted.push_str(line);
            uncommitted.push('\n');
        }
        assert!(completion.is_some());
        std::fs::write(&saved.path, uncommitted).unwrap();
        assert!(saved.saved_tool_diffs().is_empty());
        for tail in ["\n".repeat(10_000), " ".repeat(8 * 1024 * 1024)] {
            std::fs::write(&saved.path, format!("{log}{tail}")).unwrap();
            assert!(saved.saved_tool_diffs().is_empty());
        }
    }

    #[test]
    fn a_real_continuation_vetoes_the_original_tasks_live_and_saved_thread() {
        let (parent, original) = finished_nested();
        let child_id = original.subagent_child_thread_id.as_deref().unwrap();
        let prompt = "second task on the same kept thread";
        let registry = parent.thread.task_registry();
        let later = registry.create_subagent(prompt.into(), None);
        registry
            .bind_subagent_thread_for_test(&later.id, child_id)
            .unwrap();

        let live = super::read_parent_snapshot(&parent.thread).unwrap();
        let live_binding =
            super::child_binding(&live, &later.id, 1).map(|binding| binding.child_thread_id);
        let mut visit = AgentVisit::new(&parent);
        visit.open(&original);
        let original_shows_later = visit.state.transcript.messages.iter().any(|message| matches!(message, crate::transcript_state::ChatMessage::User(text) if text == prompt));
        let resumed_parent = resume_parent(parent);
        let resumed = super::read_parent_snapshot(&resumed_parent.thread).unwrap();
        let cold_binding =
            super::child_binding(&resumed, &later.id, 1).map(|binding| binding.child_thread_id);
        let cold_registry = resumed_parent
            .thread
            .task_registry()
            .get(&later.id)
            .unwrap();
        assert_eq!(
            cold_registry.subagent_child_thread_id.as_deref(),
            Some(child_id)
        );
        let mut cold_visit = AgentVisit::new(&resumed_parent);
        cold_visit.open(&original);
        let cold_shows_later = cold_visit.state.transcript.messages.iter().any(|message| matches!(message, crate::transcript_state::ChatMessage::User(text) if text == prompt));
        resumed_parent.shutdown();
        // Follow-up: publish the continuation's own row, binding and lifecycle in main.
        assert!(live_binding.is_err() && cold_binding.is_err());
        for snapshot in [live, resumed] {
            assert!(
                !snapshot
                    .tasks
                    .iter()
                    .any(|row| row.task_id.as_str() == later.id)
            );
        }
        assert!(
            !original_shows_later && !cold_shows_later,
            "A showed B: live={original_shows_later}, saved={cold_shows_later}"
        );
        for state in [visit.state, cold_visit.state] {
            assert_only_checkpoint(&state);
        }
    }

    fn assert_only_checkpoint(state: &AppState) {
        use crate::transcript_state::ChatMessage;
        assert!(
            matches!(&state.transcript.messages[..], [ChatMessage::System{text:first,..}, ChatMessage::System{text:last,..}] if first==super::CHECKPOINT && last==super::READ_ONLY),
            "{:?}",
            state.transcript.messages
        );
    }

    #[test]
    fn nested_agent_enter_and_click_stay_in_the_childs_panel() {
        use crate::agent_workspace_actions::{handle_agent_workspace_key, open_agent_task};
        let (parent, row) = finished_nested();
        for status in [TaskStatus::Completed, TaskStatus::Running] {
            for by_click in [false, true] {
                let mut visit = AgentVisit::new(&parent);
                visit.open(&row);
                let mut child = visit.state.focused_workflow_tasks.clone();
                let nested = child
                    .iter_mut()
                    .find(|task| {
                        task.task_type == TaskType::Subagent
                            && task.subagent_child_thread_id.is_some()
                    })
                    .unwrap();
                nested.status = status;
                let id = nested.id.clone();
                let mut projection = SurfaceProjectionState::from_surface_snapshot(
                    &super::read_parent_snapshot(
                        &parent
                            .host
                            .handle()
                            .resolve_live_thread(row.subagent_child_thread_id.as_ref().unwrap())
                            .unwrap(),
                    )
                    .unwrap(),
                );
                projection.workflow_tasks = child;
                visit
                    .state
                    .update(super::TuiEvent::SurfaceProjectionSynced(Box::new(
                        projection,
                    )));
                visit.state.show_agents();
                visit.state.select_agent_workspace_task(&id);
                let frame = crate::test_support::frame_string(&mut visit.state, 120, 40);
                assert!(
                    frame.contains("Enter transcript")
                        && !frame.contains("Enter open conversation"),
                    "{frame}"
                );
                let (actions, source) = crossbeam_channel::unbounded();
                if by_click {
                    let hit = visit
                        .state
                        .agent_hit_areas
                        .iter()
                        .find(|hit| {
                            hit.target
                                == crate::agent_workspace::AgentHitTarget::WorkspaceRow(
                                    visit.state.agent_selected_index(),
                                )
                        })
                        .unwrap();
                    let event = crossterm::event::Event::Mouse(crossterm::event::MouseEvent {
                        kind: crossterm::event::MouseEventKind::Down(
                            crossterm::event::MouseButton::Left,
                        ),
                        column: hit.rect.x + 2,
                        row: hit.rect.y,
                        modifiers: crossterm::event::KeyModifiers::NONE,
                    });
                    let crate::input_event_actions::MouseFlow::OpenAgent(selected) =
                        crate::input_event_actions::handle_mouse_event(
                            &event,
                            &mut visit.state,
                            &mut Default::default(),
                            std::time::Instant::now(),
                        )
                    else {
                        panic!("click the nested row")
                    };
                    assert!(open_agent_task(&mut visit.state, &actions, &selected));
                } else {
                    assert!(handle_agent_workspace_key(
                        crossterm::event::KeyCode::Enter,
                        &mut visit.state,
                        &actions
                    ));
                }
                assert!(
                    matches!(source.try_recv(),Ok(crate::protocol::UserAction::ReadTaskTranscript(request)) if request.task_id==id)
                );
                assert!(source.is_empty());
                assert_eq!(visit.state.panel_mode, crate::types::PanelMode::Agents);
                assert_eq!(
                    visit.state.conversation_target().task_id(),
                    Some(row.id.as_str())
                );
                assert!(
                    !crate::test_support::frame_string(&mut visit.state, 120, 40)
                        .contains("no longer present")
                );
            }
        }
        parent.shutdown();
    }

    #[test]
    fn an_unreadable_registry_vetoes_even_a_cached_single_binding() {
        let (parent, row) = finished_nested();
        let path = parent
            .home
            .path()
            .join("task-sessions")
            .join(parent.thread.thread_id())
            .join("tasks.json");
        let original = std::fs::read(&path).unwrap();
        std::fs::write(&path, b"not a registry").unwrap();
        let mut visit = AgentVisit::new(&parent);
        visit.open(&row);
        std::fs::write(path, original).unwrap();
        parent.shutdown();
        assert_only_checkpoint(&visit.state);
    }

    #[test]
    fn a_revision_zero_session_surrogate_is_not_a_task_checkpoint() {
        use crate::transcript_state::ChatMessage;
        let (parent, row) = finished_nested();
        let revision = row.publication_revision.unwrap();
        let request = crate::protocol::TaskTranscriptRequest {
            task_id: row.id.clone(),
            expected_revision: revision,
        };
        let answer =
            crate::surface_client::read_task_transcript(&parent.thread.typed_surface(), &request);
        assert!(
            matches!(answer, crate::protocol::TaskTranscriptResult::Found(record) if record.checkpoint_revision == 0 && !record.items.is_empty())
        );
        let mut visit = AgentVisit::new(&parent);
        visit.open(&row);
        let mut focus = visit.view.close().unwrap();
        focus.bound_thread_id = uuid::Uuid::new_v4().to_string();
        let snapshot = super::read_parent_snapshot(&parent.thread).unwrap();
        for expected in [revision, revision + 1] {
            let candidate = super::saved_or_checkpoint(
                &parent.thread,
                &row.id,
                expected,
                &focus.bound_thread_id,
            );
            assert!(
                matches!(&candidate.messages[..],[ChatMessage::System{text,..}] if text==super::CHECKPOINT)
            );
            let (root, events) = crossbeam_channel::unbounded();
            let routing = super::Arc::new(super::Mutex::new(super::AttachmentRouting::new(
                focus.parent_attachment,
            )));
            super::show_finished_child(
                &mut focus,
                &snapshot,
                expected,
                None,
                &routing,
                &root,
                &visit.control,
            );
            visit.events = events;
            visit.apply();
            assert_only_checkpoint(&visit.state);
        }
        parent.shutdown();
    }

    #[test]
    fn finished_agent_uses_main_status_when_the_read_only_view_is_published() {
        let (parent, row) = finished_nested();
        let mut visit = AgentVisit::new(&parent);
        visit.open(&row);
        let mut focus = visit.view.close().unwrap();
        let marker = ReleaseOnDrop(parent.home.path().join("release-main-before-child-reset"));
        let prompt = format!("mock_stream_release_marker {}", marker.display());
        let thread = parent.thread.clone();
        let config = parent.config.clone();
        let worker = std::thread::spawn(move || {
            let (sender, _events) = crossbeam_channel::unbounded();
            child_turn_status(&thread, config, &prompt, &sender)
        });
        let stale = wait_for_surface(&parent.thread, |snapshot| {
            (super::main_status_for_child(snapshot) == super::SideParentStatus::Running)
                .then(|| snapshot.clone())
        });
        std::fs::write(&*marker, b"").unwrap();
        worker.join().unwrap();
        wait_for_surface(&parent.thread, |snapshot| {
            (super::main_status_for_child(snapshot) == super::SideParentStatus::Idle).then_some(())
        });
        let (root, events) = crossbeam_channel::unbounded();
        let routing = super::Arc::new(super::Mutex::new(super::AttachmentRouting::new(
            focus.parent_attachment,
        )));
        super::show_finished_child(
            &mut focus,
            &stale,
            row.publication_revision.unwrap(),
            None,
            &routing,
            &root,
            &visit.control,
        );
        visit.events = events;
        visit.apply();
        assert!(visit.state.main_can_take_action());
        parent.shutdown();
    }

    #[test]
    fn checkpoint_tool_rows_use_the_live_status_vocabulary() {
        use crate::transcript_state::ChatMessage;
        use orca_runtime::surface::{
            SurfaceHistoryId, TaskTranscriptItem, TaskTranscriptToolStatus,
        };
        let call = |id| TaskTranscriptItem::ToolCall {
            id: SurfaceHistoryId::try_new(id).unwrap(),
            name: NonEmptyText::try_new("read").unwrap(),
        };
        let messages = super::cold_conversation("parent", "child", None, || {
            vec![
                call("one"),
                TaskTranscriptItem::ToolResult {
                    id: SurfaceHistoryId::try_new("one").unwrap(),
                    content: DisplayText::new("unavailable"),
                    status: TaskTranscriptToolStatus::NotImplemented,
                },
                call("two"),
            ]
        })
        .messages;
        assert!(
            matches!(&messages[..],[_,ChatMessage::ToolCall{status:done,..},ChatMessage::ToolCall{status:pending,..}] if done==orca_core::tool_types::ToolStatus::NotImplemented.as_str() && pending=="running"),
            "{messages:?}"
        );
    }

    #[test]
    fn a_finished_agent_is_bound_read_only_from_its_snapshot() {
        use crate::transcript_state::ChatMessage;
        let (parent, row) = finished_nested();
        let mut visit = AgentVisit::new(&parent);
        let child_id = row.subagent_child_thread_id.as_deref().unwrap();
        let child = parent.host.handle().resolve_live_thread(child_id).unwrap();
        let reads = crate::surface_client::trace_snapshot_reads(|| visit.open(&row));
        visit.assert_finished("Main is idle · Esc return");
        let reads: Vec<_> = reads
            .iter()
            .filter(|read| {
                uuid::Uuid::from_bytes(*read.baseline.cursor.thread_id.as_bytes()).to_string()
                    == child_id
            })
            .collect();
        assert_eq!(reads.len(), 1);
        assert_eq!(
            reads[0].capabilities.grant.capabilities.as_set(),
            &super::BTreeSet::from([super::SurfaceCapability::ReadSnapshot])
        );
        assert!(reads[0].capabilities.interaction_kinds.is_empty());
        assert!(
            child
                .typed_surface()
                .surface()
                .claim_subscription(&reads[0].subscription)
                .is_none()
        );
        let notes: Vec<_> = visit
            .state
            .transcript
            .messages
            .iter()
            .filter_map(|message| match message {
                ChatMessage::System { text, .. }
                    if text.starts_with("Delegating") || text.starts_with("Agent completed:") =>
                {
                    Some(text.as_str())
                }
                _ => None,
            })
            .collect();
        assert_eq!(
            notes,
            ["Delegating to 1 agent", "Agent completed: mock_usage"]
        );
        assert_eq!(
            visit.control.main_runtime().unwrap().thread_id(),
            parent.thread.thread_id()
        );
        assert!(visit.view.close().unwrap().interactive.is_none());
        parent.shutdown();
    }

    #[test]
    fn a_finished_agent_after_a_resume_is_read_from_its_saved_session() {
        use crate::transcript_state::ChatMessage;
        let (parent, original) = finished_nested();
        let ChildThread {
            thread,
            host,
            mut config,
            home,
        } = parent;
        config.history_mode = orca_core::config::HistoryMode::Resume(thread.thread_id().to_owned());
        thread.shutdown().unwrap();
        host.shutdown().unwrap();
        let host = orca_runtime::runtime_host::RuntimeHost::start().unwrap();
        let thread = host.start_thread(config.clone(), "resumed parent").unwrap();
        let parent = ChildThread {
            thread,
            host,
            config,
            home,
        };
        let row = agent_row(&parent);
        assert_eq!(
            row.subagent_child_thread_id,
            original.subagent_child_thread_id
        );
        assert!(
            parent
                .host
                .handle()
                .resolve_live_thread(row.subagent_child_thread_id.as_ref().unwrap())
                .is_err()
        );
        let mut visit = AgentVisit::new(&parent);
        visit.open(&row);
        visit.assert_finished("Main is idle · Esc return");
        visit
            .state
            .update(super::TuiEvent::BackgroundTasksUpdated(vec![row.clone()]));
        visit.assert_reopen_stays_in_conversation(&row.id);
        let messages = &visit.state.transcript.messages;
        let user_messages: Vec<_> = messages
            .iter()
            .filter_map(|message| match message {
                ChatMessage::User(text) => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(user_messages, ["subagent sync mock_usage"]);
        assert!(
            messages.iter().any(
                |message| matches!(message, ChatMessage::ToolCall{name,..} if name=="subagent")
            ),
            "{messages:?}"
        );
        assert!(messages.iter().any(|message| matches!(message, ChatMessage::Assistant(text) | ChatMessage::AssistantChunk{text,..} if text.contains("Mock completed after tool execution."))));
        assert!(!messages.iter().any(|message| matches!(message, ChatMessage::System{text,..} if text.starts_with("Delegating") || text.starts_with("Agent completed:") || text==super::CHECKPOINT)));
        let frame = crate::test_support::frame_string(&mut visit.state, 120, 60);
        assert!(
            !frame.contains("You are a delegated child agent"),
            "{frame}"
        );
        parent.shutdown();
    }

    #[test]
    fn a_finished_agent_whose_session_cannot_be_loaded_shows_its_checkpoint() {
        use crate::transcript_state::ChatMessage;
        use orca_runtime::surface::{
            SurfaceHistoryId, TaskTranscriptItem, TaskTranscriptToolStatus,
        };
        let (parent, row) = finished_nested();
        let id = row.subagent_child_thread_id.as_deref().unwrap();
        let load = || crate::hosted_session::load_saved_history_fallback(id).unwrap();
        for (parent_id, child_id, saved) in [
            (parent.thread.thread_id(), id, None),
            ("wrong-parent", id, Some(load())),
            (parent.thread.thread_id(), "wrong-child", Some(load())),
        ] {
            let messages = super::cold_conversation(parent_id, child_id, saved, || {
                vec![
                    TaskTranscriptItem::User {
                        content: DisplayText::new("task"),
                    },
                    TaskTranscriptItem::Assistant {
                        content: DisplayText::new("reply"),
                    },
                    TaskTranscriptItem::ToolCall {
                        id: SurfaceHistoryId::try_new("one").unwrap(),
                        name: NonEmptyText::try_new("read").unwrap(),
                    },
                    TaskTranscriptItem::ToolResult {
                        id: SurfaceHistoryId::try_new("one").unwrap(),
                        content: DisplayText::new("bytes"),
                        status: TaskTranscriptToolStatus::Completed,
                    },
                ]
            })
            .messages;
            assert!(
                matches!(&messages[..], [ChatMessage::System{text,..},ChatMessage::User(task),ChatMessage::Assistant(reply),ChatMessage::ToolCall{id,name,status,output:Some(output),diff:None,..}] if text==super::CHECKPOINT && task=="task" && reply=="reply" && id=="one" && name=="read" && status=="completed" && output=="bytes")
            );
        }
        parent.shutdown();
    }

    pub(crate) fn check_finished_submit() {
        let (parent, row) = finished_nested();
        let mut visit = AgentVisit::new(&parent);
        visit.open(&row);
        visit.assert_finished("Main is idle · Esc return");
        let (actions, source) = crossbeam_channel::unbounded();
        let (sender, events) = crossbeam_channel::unbounded();
        let (mut dispatcher, commands) = crate::action_dispatcher::TuiActionDispatcher::spawn(
            source,
            sender,
            visit.control.clone(),
            4,
            4,
        )
        .unwrap();
        let before = visit.state.transcript.messages.len();
        crate::idle_submit_actions::submit_command_line_prompt(
            &mut visit.state,
            &actions,
            "kept draft".into(),
        );
        let rejection = events.recv_timeout(super::Duration::from_secs(5)).unwrap();
        assert!(
            matches!(&rejection,super::TuiEvent::SubmissionRejected {prompt,message,..} if prompt=="kept draft" && message=="this agent has finished: return to the main conversation to send a message")
        );
        visit.state.update(rejection);
        assert_eq!(visit.state.transcript.messages.len(), before + 1);
        assert!(
            matches!(&visit.state.transcript.messages[before - 1], crate::transcript_state::ChatMessage::System {text,..} if text == super::READ_ONLY)
        );
        assert_eq!(
            crate::test_support::frame_string(&mut visit.state, 120, 40)
                .matches(
                    "this agent has finished: return to the main conversation to send a message"
                )
                .count(),
            1
        );
        assert!(commands.is_empty());
        dispatcher.shutdown().unwrap();
        parent.shutdown();
    }

    pub(crate) fn check_finished_edge() {
        use orca_runtime::prompt_queue::PromptQueueAction;

        let parent = parent_with_kept_agents();
        let marker = parent.home.path().join("finish-child");
        let prompt = format!(
            "subagent async mock_stream_release_marker {}",
            marker.display()
        );
        let (sender, events) = crossbeam_channel::unbounded();
        let worker = {
            let thread = parent.thread.clone();
            let config = parent.config.clone();
            std::thread::spawn(move || run_child_turn(&thread, config, &prompt, &sender))
        };
        let row = loop {
            let event = events
                .recv_timeout(super::Duration::from_secs(10))
                .unwrap()
                .into_test_payload();
            if let super::TuiEvent::SurfaceProjectionSynced(projection) = event
                && let Some(row) = projection.workflow_tasks.iter().find(|row| {
                    row.status == TaskStatus::Running && row.subagent_child_thread_id.is_some()
                })
            {
                break row.clone();
            }
        };
        let child = parent
            .host
            .handle()
            .resolve_live_thread(row.subagent_child_thread_id.as_deref().unwrap())
            .unwrap();
        // The parent publishes the binding before the child's operation starts.
        // Focus only after the operation has something for the reader to follow.
        wait_for_surface(&child, |snapshot| {
            snapshot
                .foreground_operation
                .as_ref()
                .filter(|operation| operation.terminal.is_none())
                .map(|_| ())
        });
        let mut visit = AgentVisit::new(&parent);
        let (captured, attachment_rx) = crossbeam_channel::bounded(1);
        let thread = parent.thread.clone();
        let id = row.id.clone();
        super::BEFORE_CHILD_RESET.set(Some(Box::new(move |bridge| {
            captured
                .send((bridge.surface.clone(), bridge.client.clone()))
                .unwrap();
            std::fs::write(marker, b"").unwrap();
            worker.join().unwrap();
            let deadline = std::time::Instant::now() + super::Duration::from_secs(10);
            while super::finished_revision(&super::read_parent_snapshot(&thread).unwrap(), &id)
                .is_none()
            {
                assert!(
                    std::time::Instant::now() < deadline,
                    "main never published the task's end"
                );
                std::thread::sleep(super::Duration::from_millis(10));
            }
            // Keep the child reader parked until retirement so it cannot
            // clear the operation binding ahead of the wrong notices.
            true
        })));
        visit.view.handle(
            super::HostedChildAction::Focus {
                task_id: row.id.clone(),
                expected_revision: row.publication_revision.unwrap(),
            },
            &visit.control,
        );
        let (old_surface, old_client) = attachment_rx.try_recv().unwrap();
        assert!(visit.control.has_focused_child_surface());
        let (actions, source) = crossbeam_channel::unbounded();
        let mut runtime = crate::agent_runtime::TuiAgentRuntime::spawn_hosted(
            source,
            visit.view.main_sender(),
            4,
            visit.control.clone(),
            |_, _, _| {},
        )
        .unwrap();
        let mut end_event = None;
        let mut catalog_delivered = false;
        while end_event.is_none() || !catalog_delivered {
            let event = visit
                .events
                .recv_timeout(super::Duration::from_secs(5))
                .expect("focus delivers the initial catalog and the committed task end");
            if let super::TuiEvent::Attached(attached) = &event {
                match attached.event {
                    super::TuiEvent::BackgroundTasksUpdated(_) => {
                        end_event = Some(event);
                        continue;
                    }
                    super::TuiEvent::MainMcpCatalogWhileVisiting(_) => catalog_delivered = true,
                    _ => {}
                }
            }
            if let Ok(Some(payload)) = accept_attached_tui_event(&mut visit.state, event) {
                visit.state.update(payload);
            }
        }
        // Announcing readiness enables main's finished-result wake. Keep its
        // real queue paused while testing how the child end reaches the view.
        assert!(
            parent
                .thread
                .prompt_queue(PromptQueueAction::Pause {
                    expected_revision: queue(&parent.thread).revision,
                })
                .unwrap()
                .paused
        );
        crate::hosted_session::announce_runtime_ready(
            &parent.thread,
            &visit.view.main_sender(),
            &visit.control,
        );
        assert_eq!(
            visit.control.runtime_thread().unwrap().thread_id(),
            parent.thread.thread_id()
        );
        let old = visit.state.active_session_attachment.unwrap();
        let visible = || {
            visit.view.visible_binding(
                Some(parent.thread.clone()),
                &visit.view.main_sender(),
                SessionAttachmentId::new(1),
            )
        };
        let ended = agent_row(&parent);
        assert_eq!(ended.status, TaskStatus::Completed);
        let notice = || super::FinishedTask {
            attachment: old,
            task_id: row.id.clone(),
            bound_thread_id: row.subagent_child_thread_id.clone().unwrap(),
        };
        for wrong in [
            super::FinishedTask {
                task_id: "other".into(),
                ..notice()
            },
            super::FinishedTask {
                bound_thread_id: "other".into(),
                ..notice()
            },
            super::FinishedTask {
                attachment: old.next(),
                ..notice()
            },
        ] {
            visit
                .view
                .handle(super::HostedChildAction::Finished(wrong), &visit.control);
            assert!(visit.control.has_focused_child_surface());
            let (child, _, attachment) = visible();
            assert_eq!(
                child.unwrap().thread_id(),
                row.subagent_child_thread_id.as_deref().unwrap()
            );
            assert_eq!(attachment, old);
        }
        crate::renderer_runtime::tests::deliver_to_hosted_view(&runtime,&mut visit.state,end_event.expect("an end committed during open is delivered after reset without another main publication"));
        loop {
            let event = visit
                .events
                .recv_timeout(super::Duration::from_secs(5))
                .expect("renderer and dispatcher install the finished view");
            if let Ok(Some(payload)) = accept_attached_tui_event(&mut visit.state, event) {
                // The finished catalog follows the conversation on the same sender.
                let finished_catalog =
                    matches!(payload, super::TuiEvent::MainMcpCatalogWhileVisiting(_));
                visit.state.update(payload);
                if finished_catalog {
                    break;
                }
            }
        }
        visit.apply();
        visit.assert_finished("Main is idle · Esc return");
        let current = visit.state.active_session_attachment.unwrap();
        visit.view.handle(
            super::HostedChildAction::Finished(super::FinishedTask {
                attachment: current,
                ..notice()
            }),
            &visit.control,
        );
        assert!(!visit.control.has_focused_child_surface());
        assert!(matches!(
            old_surface.detach(
                &old_client,
                orca_runtime::surface::DetachRequest {
                    request_id: super::SurfaceRequestId::new()
                }
            ),
            orca_runtime::surface::DetachResult::AlreadyDetached { .. }
        ));
        assert!(super::FinishedTask::for_view(&visit.state, &[ended]).is_none());
        assert!(visit.events.is_empty());
        assert_eq!(
            visit.control.runtime_thread().unwrap().thread_id(),
            parent.thread.thread_id()
        );
        assert_ne!(visit.state.active_session_attachment, Some(old));
        runtime.shutdown().unwrap();
        drop(actions);
        parent.shutdown();
    }

    pub(crate) fn check_finished_return() {
        let (parent, row) = finished_nested();
        for has_reader in [false, true] {
            let mut visit = AgentVisit::new(&parent);
            let marker = parent
                .home
                .path()
                .join(format!("release-main-{has_reader}"));
            let prompt = format!("mock_stream_release_marker {}", marker.display());
            let (sender, events) = crossbeam_channel::unbounded();
            let control = if has_reader {
                visit.control.clone()
            } else {
                super::TuiSurfaceTaskControl::isolated_for_test()
            };
            let runtime = parent.thread.typed_surface();
            let config = parent.config.clone();
            let worker = std::thread::spawn(move || {
                crate::surface_actions::TuiSurfaceActions::new(runtime)
                    .run_turn(
                        orca_runtime::runtime_host::HostedTurnRequest::new(prompt),
                        config,
                        &control,
                        &sender,
                    )
                    .unwrap()
            });
            while !matches!(
                events
                    .recv_timeout(super::Duration::from_secs(5))
                    .unwrap()
                    .into_test_payload(),
                super::TuiEvent::MessageDelta(_)
            ) {}
            let checked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                visit.open(&row);
                visit.assert_finished("Main is running · Esc return");
                visit
                    .view
                    .handle(super::HostedChildAction::Return, &visit.control);
                visit.apply();
                assert!(!visit.state.finished_child);
                assert!(visit.state.conversation_target().task_id().is_none());
                assert_eq!(visit.state.status, crate::types::AppStatus::Running);
                assert_eq!(
                    visit.state.lifecycle_cursor.as_ref().unwrap().live,
                    has_reader
                );
            }));
            std::fs::write(marker, b"").unwrap();
            worker.join().unwrap();
            if let Err(panic) = checked {
                std::panic::resume_unwind(panic);
            }
        }
        parent.shutdown();
    }

    #[test]
    fn failed_and_blocked_agent_end_lines_name_the_agent_live_and_after_resume() {
        use crate::transcript_state::ChatMessage;
        let parent = ChildThread::configured(|config| {
            config.approval_mode = orca_core::approval_types::ApprovalMode::FullAuto;
        });
        parent.host.handle().keep_subagents_in_process();
        let (sender, events) = crossbeam_channel::unbounded();
        run_child_turn(
            &parent.thread,
            parent.config.clone(),
            "subagent sync mock_fail",
            &sender,
        );
        let mut state = AgentVisit::new(&parent).state;
        for event in events.try_iter() {
            state.update(event.into_test_payload());
        }
        let resumed = resume_parent(parent);
        let snapshot = super::read_parent_snapshot(&resumed.thread).unwrap();
        let rebuilt = crate::surface_projection::history_messages_from_surface_snapshot(&snapshot);
        let mut blocked = snapshot.clone();
        let task = blocked
            .tasks
            .iter_mut()
            .find(|task| task.task_type == orca_runtime::surface::SurfaceTaskType::Subagent)
            .unwrap();
        task.status = orca_runtime::surface::SurfaceTaskStatus::Blocked;
        task.description = orca_runtime::surface::DisplayText::new("scout");
        task.error = Some(orca_runtime::surface::DisplayText::new("offline"));
        let mut blocked_live = AgentVisit::new(&resumed).state;
        blocked_live.update(crate::protocol::TuiEvent::SurfaceProjectionSynced(
            Box::new(SurfaceProjectionState::from_surface_snapshot(&blocked)),
        ));
        let blocked_rebuilt =
            crate::surface_projection::history_messages_from_surface_snapshot(&blocked);
        let lines = [
            &state.transcript.messages,
            &rebuilt,
            &blocked_live.transcript.messages,
            &blocked_rebuilt,
        ]
        .map(|messages| {
            messages
                .iter()
                .filter_map(|message| match message {
                    ChatMessage::System { text, .. }
                        if text.starts_with("Agent failed: ")
                            || text.starts_with("Agent blocked: ") =>
                    {
                        Some(text.clone())
                    }
                    _ => None,
                })
                .collect::<Vec<_>>()
        });
        assert_eq!(
            lines,
            [
                ["Agent failed: mock_fail"],
                ["Agent failed: mock_fail"],
                ["Agent blocked: scout"],
                ["Agent blocked: scout"]
            ]
        );
        for (app, reason) in [
            (&mut state, "mock child failure requested"),
            (&mut blocked_live, "offline"),
        ] {
            app.panel_mode = crate::types::PanelMode::Agents;
            let frame = crate::test_support::frame_string(app, 120, 40);
            assert!(frame.contains(&format!("error {reason}")), "{frame}");
        }
        resumed.shutdown();
    }

    #[test]
    fn a_uuid_sync_batch_has_no_launch_item_live_or_rebuilt() {
        use crate::transcript_state::ChatMessage;
        let child = ChildThread::configured(|config| {
            config.approval_mode = orca_core::approval_types::ApprovalMode::FullAuto
        });
        child.host.handle().keep_subagents_in_process();
        let (sender, events) = crossbeam_channel::unbounded();
        run_child_turn(
            &child.thread,
            child.config.clone(),
            "subagent batch schema_fail",
            &sender,
        );
        let snapshot = super::read_parent_snapshot(&child.thread).unwrap();
        let requests: Vec<_> = snapshot
            .tools
            .iter()
            .filter(|tool| tool.request.name.as_str() == "subagent")
            .collect();
        assert_eq!(requests.len(), 2);
        assert!(requests.iter().all(|tool| tool.result.is_none()));
        assert!(!snapshot.items.iter().any(|item| matches!(
            item,
            orca_runtime::surface::SurfaceItem::ToolResultMessage { .. }
        )));
        assert_eq!(snapshot.subagents.len(), 2);
        let batch = &snapshot.subagents[0].batch_id;
        uuid::Uuid::parse_str(batch.as_str()).unwrap();
        assert!(
            snapshot
                .subagents
                .iter()
                .all(|agent| &agent.batch_id == batch && agent.batch_size == 2)
        );
        let mut state = crate::types::AppState::new(
            crossbeam_channel::unbounded().0,
            "test".into(),
            "mock".into(),
            "/tmp".into(),
        );
        for event in events.try_iter() {
            state.update(event.into_test_payload());
        }
        let rows = |messages: &[ChatMessage]| {
            messages
                .iter()
                .filter_map(|message| match message {
                    ChatMessage::System { text, .. } if text.starts_with("Delegating") => {
                        Some("launch")
                    }
                    ChatMessage::System { text, .. } if text.starts_with("Agent completed:") => {
                        Some("success")
                    }
                    ChatMessage::System { text, .. } if text.starts_with("Agent failed:") => {
                        Some("failure")
                    }
                    ChatMessage::Assistant(text) | ChatMessage::AssistantChunk { text, .. }
                        if text.contains("Mock completed after tool execution.") =>
                    {
                        Some("reply")
                    }
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
        let live = rows(&state.transcript.messages);
        let rebuilt =
            rows(&crate::surface_projection::history_messages_from_surface_snapshot(&snapshot));
        assert_eq!(live.len(), 4, "{live:?}");
        assert_eq!((live[0], live[3]), ("launch", "reply"));
        let saved =
            crate::hosted_session::load_saved_history_fallback(child.thread.thread_id()).unwrap();
        let records = std::fs::read_to_string(saved.path)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
            .collect::<Vec<_>>();
        let mut launches = Vec::new();
        let mut ends = Vec::new();
        let mut replies = Vec::new();
        for pair in records.windows(2) {
            let [prepared, committed] = pair else {
                unreachable!()
            };
            if prepared["type"] != "runtime.surface_commit.prepared"
                || committed["type"] != "runtime.surface_commit.committed"
                || prepared["commit_id"] != committed["commit_id"]
                || prepared["batch_digest"] != committed["batch_digest"]
            {
                continue;
            }
            for envelope in prepared["batch"]["events"].as_array().unwrap() {
                let seq = prepared["cursor_before"].as_u64().unwrap()
                    + envelope["ordinal"].as_u64().unwrap();
                let event = &envelope["event"];
                if event["Subagent"]["Started"].is_object() {
                    launches.push(seq);
                }
                if event["Subagent"]["Completed"].is_object() {
                    ends.push(seq);
                }
                if event["Assistant"]["ResponseCompleted"]["response"]["message_item"]["text"]
                    == "Mock completed after tool execution."
                {
                    replies.push(seq);
                }
            }
        }
        assert_eq!((launches.len(), ends.len(), replies.len()), (2, 2, 1));
        assert!(launches[1] < ends[0] && ends[1] < replies[0]);

        let (returned, cold) = returned_and_resumed_main(child, &state);
        assert_eq!(
            [&rebuilt, &rows(&returned), &rows(&cold)],
            [&live, &live, &live],
            "main commit positions: launches={launches:?}, ends={ends:?}, reply={replies:?}"
        );
        for ends in [&live[1..3], &rebuilt[1..3]] {
            assert_eq!(ends.len(), 2);
            assert!(ends.contains(&"success") && ends.contains(&"failure"));
        }
    }

    fn attach_schedule_controls(parent: &ChildThread) {
        use orca_runtime::prompt_queue::PromptQueueAction;
        parent.host.handle().keep_subagents_in_process();
        parent.thread.prompt_queue(PromptQueueAction::List).unwrap();
        parent
            .thread
            .set_prompt_queue_event_observer(super::Arc::new(
                |_: &orca_core::event_schema::EventEnvelope| Ok(()),
            ));
        parent
            .thread
            .schedules()
            .unwrap()
            .set_clock(super::Arc::new(|| 0));
    }

    struct HoldRun {
        release: crossbeam_channel::Receiver<()>,
    }

    impl orca_runtime::runtime_host::ThreadOperationExecutor for HoldRun {
        fn run_turn(
            &self,
            thread: &mut orca_runtime::thread::RuntimeThread,
            request: &orca_runtime::runtime_host::HostedTurnRequest,
            generation: &orca_runtime::runtime_host::GenerationContext,
            events: &mut orca_core::event_schema::EventFactory,
            writer: &mut (dyn std::io::Write + Send),
            cancel: &orca_core::cancel::CancelToken,
        ) -> std::io::Result<orca_runtime::runtime_host::ThreadOperationOutcome> {
            if request.prompt().starts_with("<scheduled-run ") {
                let _ = self.release.recv_timeout(super::Duration::from_secs(15));
            }
            orca_runtime::runtime_host::RuntimeHost::default_executor_for_test()
                .run_turn(thread, request, generation, events, writer, cancel)
        }
    }

    fn held_schedule_parent() -> (ChildThread, crossbeam_channel::Sender<()>) {
        held_schedule_parent_with(|_| {})
    }

    fn held_schedule_parent_with(
        configure: impl FnOnce(&mut orca_core::config::RunConfig),
    ) -> (ChildThread, crossbeam_channel::Sender<()>) {
        use orca_runtime::runtime_host::RuntimeHost;
        let (release, wait) = crossbeam_channel::bounded(1);
        let parent = ChildThread::with_host(
            || {
                RuntimeHost::start_with_executor(super::Arc::new(HoldRun { release: wait }))
                    .unwrap()
            },
            |config| {
                config.alarms.interactive = true;
                configure(config);
            },
        );
        attach_schedule_controls(&parent);
        (parent, release)
    }

    fn wait_for_schedule(predicate: impl FnMut() -> bool) {
        wait_for_schedule_value({
            let mut predicate = predicate;
            move || predicate().then_some(())
        });
    }

    fn wait_for_schedule_value<T>(mut read: impl FnMut() -> Option<T>) -> T {
        let deadline = std::time::Instant::now() + super::Duration::from_secs(10);
        loop {
            if let Some(value) = read() {
                return value;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "schedule effect did not arrive"
            );
            std::thread::sleep(super::Duration::from_millis(10));
        }
    }

    fn start_held_run(
        parent: &ChildThread,
        task: &orca_runtime::schedules::Task,
    ) -> orca_runtime::schedules::LiveRun {
        parent
            .thread
            .schedule_control(orca_runtime::runtime_host::ScheduleControl::RunNow {
                id: task.id.clone(),
            })
            .unwrap();
        let store = parent.thread.schedules().unwrap();
        wait_for_schedule_value(|| {
            store
                .view()
                .live
                .into_iter()
                .find(|run| run.thread_id.is_some())
        })
    }

    fn schedule_key(
        state: &mut AppState,
        config: &orca_core::config::RunConfig,
        actions: &crossbeam_channel::Sender<crate::protocol::UserAction>,
        input: &[crossterm::event::KeyCode],
    ) {
        use crate::input_event_actions::BatchedInputEvent;
        use crate::terminal_presentation::{TerminalPresentation, TerminalPresentationProfile};
        use crossterm::event::{Event, KeyEvent, KeyModifiers};
        let mut config = config.clone();
        let shared = super::Arc::new(super::Mutex::new(config.clone()));
        let preloaded = super::Arc::new(super::Mutex::new(None));
        let theme = crate::theme::Theme::named(orca_core::config::ThemeName::Dark);
        let mut vim = crate::vim::VimState::new(false);
        let mut textarea = crate::composer_textarea::make_textarea(&vim, &theme);
        let mut terminal = TerminalPresentation::new(
            false,
            TerminalPresentationProfile {
                osc9_supported: false,
                tmux_passthrough: false,
            },
        );
        for &key in input {
            crate::renderer_input_router::RendererInputRouter::new(
                state,
                &mut config,
                &shared,
                actions,
                &preloaded,
                &mut textarea,
                &mut vim,
                &theme,
                &mut terminal,
                &None,
            )
            .route(
                BatchedInputEvent::Event(Event::Key(KeyEvent::new(key, KeyModifiers::NONE))),
                std::time::Instant::now(),
                || Ok(()),
            )
            .unwrap();
        }
    }

    fn publish_main_schedule(visit: &mut AgentVisit, parent: &ChildThread) {
        let attachment = visit.state.active_session_attachment.unwrap();
        let (sender, events) = crossbeam_channel::unbounded();
        super::project_returned_main(
            &parent.thread,
            &super::read_parent_snapshot(&parent.thread).unwrap(),
            attachment,
            &sender,
            &visit.control,
            &super::Arc::new(super::Mutex::new(super::AttachmentRouting::new(attachment))),
        )
        .unwrap();
        for event in events.try_iter() {
            if let Ok(Some(payload)) = accept_attached_tui_event(&mut visit.state, event) {
                visit.state.update(payload);
            }
        }
    }

    #[test]
    fn recurring_run_workspace_opens_queues_and_stops_a_deleted_tasks_run() {
        use crate::protocol::{TuiEvent, UserAction};
        use crossterm::event::KeyCode;
        use orca_runtime::prompt_queue::PromptQueueAction;
        let (parent, release) = held_schedule_parent();
        let store = parent.thread.schedules().unwrap();
        let task = crate::surfaces::schedule::tests::create_task(&store, "Commit digest", 10);
        let run = start_held_run(&parent, &task);
        let child = parent
            .host
            .handle()
            .resolve_live_thread(run.thread_id.as_deref().unwrap())
            .unwrap();
        let mut binding_in_flight = run.clone();
        binding_in_flight.thread_id = None;
        store.set_live(binding_in_flight);
        assert_eq!(
            super::scheduled_child_binding(&parent.thread, &run.agent_task_id)
                .err()
                .unwrap(),
            "the selected child has no live conversation"
        );
        store.set_live(run.clone());
        let mut visit = AgentVisit::new(&parent);
        store.delete(&task.id).unwrap();
        visit
            .state
            .update(crate::protocol::TuiEvent::SchedulesUpdated(Some(
                store.view(),
            )));
        visit.state.show_agents();
        let frame = crate::test_support::frame_string(&mut visit.state, 120, 40);
        assert!(frame.contains("Commit digest · scheduled"), "{frame}");
        assert!(!frame.contains("No tasks yet"), "{frame}");
        let (actions, sent) = crossbeam_channel::unbounded();
        crate::agent_workspace_actions::handle_agent_workspace_key(
            KeyCode::Enter,
            &mut visit.state,
            &actions,
        );
        let UserAction::FocusChildThread { task_id, .. } = sent.try_recv().unwrap() else {
            panic!("focus action");
        };
        visit.view.handle(
            super::HostedChildAction::Focus {
                task_id,
                expected_revision: u64::MAX,
            },
            &visit.control,
        );
        visit.apply();
        assert_eq!(
            visit.state.conversation_target().task_id(),
            Some(run.agent_task_id.as_str())
        );
        assert!(visit.state.agent_display_tasks().is_empty());
        visit.state.console = Some(Default::default());
        let frame = crate::test_support::frame_string(&mut visit.state, 145, 40);
        assert!(
            frame.contains("← Main · Commit digest · scheduled"),
            "{frame}"
        );
        let target = visit.state.submission_target(false);
        let queued = || UserAction::QueuePrompt {
            target: target.clone(),
            prompt: "only for the run".into(),
            bindings: Default::default(),
            images: Vec::new(),
        };
        let mut message: Vec<_> = "only for the run".chars().map(KeyCode::Char).collect();
        message.push(KeyCode::Enter);
        schedule_key(&mut visit.state, &parent.config, &actions, &message);
        let action = sent.try_recv().expect("typed message action");
        assert!(
            matches!(&action, UserAction::QueuePrompt { prompt, .. } | UserAction::SubmitWithMentions { prompt, .. } if prompt == "only for the run")
        );
        visit
            .view
            .send_to_agent(&target, action)
            .unwrap_or_else(|error| panic!("{}", error.message));
        assert_eq!(
            child
                .prompt_queue(PromptQueueAction::List)
                .unwrap()
                .items
                .len(),
            1
        );
        assert!(
            parent
                .thread
                .prompt_queue(PromptQueueAction::List)
                .unwrap()
                .items
                .is_empty()
        );
        assert!(
            super::read_parent_snapshot(&parent.thread)
                .unwrap()
                .tasks
                .is_empty()
        );
        let mut rebound = run.clone();
        rebound.thread_id = Some(uuid::Uuid::new_v4().to_string());
        store.set_live(rebound);
        assert_eq!(
            visit
                .view
                .send_to_agent(&target, queued())
                .err()
                .unwrap()
                .message,
            "the conversation is unavailable"
        );
        store.set_live(run.clone());

        let (events, notices) = crossbeam_channel::unbounded();
        let (mut dispatcher, commands) = crate::action_dispatcher::TuiActionDispatcher::spawn(
            sent,
            events,
            visit.control.clone(),
            8,
            8,
        )
        .unwrap();
        let stop = [
            KeyCode::Char('/'),
            KeyCode::Char('s'),
            KeyCode::Char('t'),
            KeyCode::Char('o'),
            KeyCode::Char('p'),
            KeyCode::Enter,
        ];
        schedule_key(&mut visit.state, &parent.config, &actions, &stop);
        assert!(
            matches!(notices.recv_timeout(super::Duration::from_secs(10)).unwrap(),
            TuiEvent::Notice(text) if text == "Stopping \"Commit digest · scheduled\".")
        );
        assert!(commands.is_empty());
        release.send(()).unwrap();
        wait_for_schedule(|| store.view().live.is_empty());
        let record = store.runs(&task.id, 1).unwrap().pop().unwrap();
        assert_eq!(
            record.outcome,
            orca_runtime::schedules::Outcome::Interrupted
        );
        assert_eq!(record.reason.as_deref(), Some("Stopped by you"));
        assert_eq!(
            super::scheduled_child_binding(&parent.thread, &run.agent_task_id)
                .err()
                .unwrap(),
            "the selected child is no longer running"
        );
        assert_eq!(
            visit
                .view
                .send_to_agent(&target, queued())
                .err()
                .unwrap()
                .message,
            crate::hosted_view::FINISHED_AGENT
        );
        assert_eq!(
            visit.state.conversation_target().task_id(),
            Some(run.agent_task_id.as_str())
        );
        visit
            .view
            .handle(super::HostedChildAction::Return, &visit.control);
        visit.apply();
        assert!(visit.state.conversation_target().task_id().is_none());
        visit.state.show_agents();
        let frame = crate::test_support::frame_string(&mut visit.state, 120, 40);
        assert!(frame.contains("No tasks yet"), "{frame}");
        dispatcher.shutdown().unwrap();
        drop(visit);
        parent.shutdown();
    }

    fn load_schedule_catalog(state: &mut AppState, parent: &ChildThread) -> Vec<String> {
        let page = orca_runtime::thread_store::list_session_page(0, 100, false, None).unwrap();
        let owner = parent.thread.session_id().unwrap();
        let saved_runs = page
            .sessions
            .iter()
            .filter(|session| {
                session.parent_id.as_deref() == Some(owner) && session.is_scheduled_run().unwrap()
            })
            .map(|session| session.session_id.clone())
            .collect::<Vec<_>>();
        let catalog =
            crate::session_catalog::SessionCatalog::from_page(&state.workspace_path, page);
        for session in catalog.children_of(owner) {
            assert!(!saved_runs.contains(&session.session_id));
        }
        state
            .console
            .get_or_insert_with(Default::default)
            .threads
            .catalog = Some(catalog);
        saved_runs
    }

    fn hosted_switch_events(
        parent: &ChildThread,
        state: &mut AppState,
        current: &mut Option<super::RuntimeThreadHandle>,
        action: crate::hosted_session_lifecycle::HostedSessionAction,
    ) -> Vec<super::TuiEvent> {
        use crate::protocol::TuiEvent;
        let (root, events) = crossbeam_channel::unbounded();
        let mut sender = root.clone();
        let mut attachment = state
            .active_session_attachment
            .unwrap_or(SessionAttachmentId::new(1));
        let routing = super::Arc::new(super::Mutex::new(super::AttachmentRouting::new(attachment)));
        let control = super::TuiSurfaceTaskControl::isolated_for_test();
        crate::hosted_session_lifecycle::handle_hosted_session_action(
            action,
            current,
            &parent.host.handle(),
            &super::Arc::new(super::Mutex::new(parent.config.clone())),
            &Default::default(),
            &crate::bridge::PendingWorkflowNotifications::new(),
            &root,
            &mut sender,
            &mut attachment,
            &routing,
            &control,
        );
        sender
            .send(TuiEvent::Notice("end of switch events".into()))
            .unwrap();
        let deadline = std::time::Instant::now() + super::Duration::from_secs(10);
        let mut received = Vec::new();
        loop {
            let event = events.recv_deadline(deadline).unwrap();
            if let Ok(Some(event)) = accept_attached_tui_event(state, event) {
                if matches!(&event, TuiEvent::Notice(text) if text == "end of switch events") {
                    return received;
                }
                state.update(event.clone());
                received.push(event);
            }
        }
    }

    fn assert_switch_notice(events: &[super::TuiEvent], expected: Option<&str>) {
        use crate::protocol::TuiEvent;
        let mut new_view = false;
        let mut notices = Vec::new();
        for event in events {
            match event {
                TuiEvent::NewSessionStarted | TuiEvent::HistoryLoaded { .. } => new_view = true,
                TuiEvent::Notice(text) if text.starts_with("Stopped ") => {
                    assert!(
                        new_view,
                        "notice was sent before the new conversation was shown"
                    );
                    notices.push(text.as_str());
                }
                _ => {}
            }
        }
        assert_eq!(notices, expected.into_iter().collect::<Vec<_>>());
    }

    #[test]
    fn leaving_runs_stops_them_on_new_fork_and_resume_and_keeps_the_timetable() {
        use crate::hosted_session_lifecycle::HostedSessionAction;
        use orca_runtime::schedules::{Days, Outcome, Rule, TaskDraft, TaskMode};
        for switch in ["new", "fork", "resume"] {
            let (parent, release) = held_schedule_parent();
            let saved = parent
                .host
                .start_thread(parent.config.clone(), "another conversation")
                .unwrap();
            let saved_id = saved.session_id().unwrap().to_owned();
            saved.shutdown().unwrap();
            let store = parent.thread.schedules().unwrap();
            let now = chrono::Utc::now().timestamp_millis();
            store.set_clock(super::Arc::new(move || now));
            let task = store
                .commit(
                    store
                        .normalize(
                            None,
                            TaskDraft {
                                name: "Commit digest".into(),
                                prompt: "Report changes".into(),
                                mode: TaskMode::AutoEdit,
                                model: None,
                                rule: Rule::At {
                                    hour: 9,
                                    minute: 0,
                                    days: Days::Every,
                                },
                                run_limit_secs: None,
                                failure_limit: None,
                            },
                            &chrono::Local,
                        )
                        .unwrap(),
                )
                .unwrap();
            let original_id = parent.thread.session_id().unwrap().to_owned();
            let mut visit = AgentVisit::new(&parent);
            let run = start_held_run(&parent, &task);
            publish_main_schedule(&mut visit, &parent);
            assert_eq!(visit.state.schedules.as_ref().unwrap().live, [run]);
            let mut current = Some(parent.thread.clone());
            let action = match switch {
                "new" => HostedSessionAction::New,
                "fork" => HostedSessionAction::ForkCurrent { title: None },
                _ => HostedSessionAction::ResumeSaved {
                    session_id: saved_id,
                },
            };
            let events = hosted_switch_events(&parent, &mut visit.state, &mut current, action);
            release.send(()).unwrap();
            let notice = "Stopped 1 run of a recurring task.";
            assert_switch_notice(&events, Some(notice));
            let frame = crate::test_support::frame_string(&mut visit.state, 145, 40);
            assert_eq!(frame.matches(notice).count(), 1, "{frame}");
            assert!(
                current
                    .as_ref()
                    .unwrap()
                    .schedules()
                    .unwrap()
                    .list()
                    .is_empty()
            );
            wait_for_schedule(|| store.view().live.is_empty());
            let run = store.runs(&task.id, 1).unwrap().pop().unwrap();
            assert_eq!(run.outcome, Outcome::Interrupted);
            assert_eq!(
                run.reason.as_deref(),
                Some("The conversation was closed during the run")
            );
            wait_for_schedule(|| {
                parent
                    .host
                    .handle()
                    .resolve_live_thread(&original_id)
                    .is_err()
            });
            let events = hosted_switch_events(
                &parent,
                &mut visit.state,
                &mut current,
                HostedSessionAction::ResumeSaved {
                    session_id: original_id,
                },
            );
            assert_switch_notice(&events, None);
            let reopened = current.unwrap();
            let view = reopened.schedules().unwrap().view();
            assert!(view.live.is_empty());
            assert_eq!(view.tasks[0].next_due_at_ms, task.next_due_at_ms);
            assert_eq!(view.tasks[0].failures_in_a_row, 0);
            assert_eq!(visit.state.schedules.as_ref(), Some(&view));
            visit.state.show_agents();
            let frame = crate::test_support::frame_string(&mut visit.state, 145, 40);
            assert!(frame.contains("No tasks yet"), "{frame}");
            visit.state.show_conversation();
            crate::surfaces::schedule::open(&mut visit.state);
            let frame = crate::test_support::frame_string(&mut visit.state, 145, 40);
            let next = crate::surfaces::schedule::format_due_time(
                task.next_due_at_ms.unwrap(),
                None,
                &chrono::Local,
            );
            assert!(frame.contains(" · last interrupted"), "{frame}");
            assert!(frame.contains(&next), "{next}: {frame}");
            reopened.shutdown().unwrap();
            drop(visit);
            parent.host.shutdown().unwrap();
        }
    }

    #[test]
    fn leaving_runs_counts_an_end_waiting_for_its_journal() {
        use crate::hosted_session_lifecycle::HostedSessionAction;
        let (parent, release) = held_schedule_parent();
        let store = parent.thread.schedules().unwrap();
        let ending = crate::surfaces::schedule::tests::create_task(&store, "Finished digest", 10);
        let running = crate::surfaces::schedule::tests::create_task(&store, "Held digest", 10);
        let journal = orca_runtime::tasks::scheduled_task_dir(
            parent.thread.session_id().unwrap(),
            &ending.id,
        )
        .unwrap()
        .join("runs.jsonl");
        std::fs::create_dir_all(&journal).unwrap();
        let ended = start_held_run(&parent, &ending);
        release.send(()).unwrap();
        let registry = parent.thread.task_registry();
        wait_for_schedule(|| {
            !registry
                .get(&ended.agent_task_id)
                .unwrap()
                .status
                .is_active()
        });
        // The actor settled the agent before trying to save the end. The
        // directory at the journal path keeps the live entry in the view.
        parent
            .thread
            .prompt_queue(orca_runtime::prompt_queue::PromptQueueAction::List)
            .unwrap();
        parent.thread.schedule_run_now(&running.id).unwrap();
        assert_eq!(store.view().live.len(), 2);
        let mut current = Some(parent.thread.clone());
        let mut visit = AgentVisit::new(&parent);
        publish_main_schedule(&mut visit, &parent);
        assert_eq!(visit.state.schedules.as_ref().unwrap().live.len(), 2);
        let events = hosted_switch_events(
            &parent,
            &mut visit.state,
            &mut current,
            HostedSessionAction::New,
        );
        std::fs::remove_dir(journal).unwrap();
        release.send(()).unwrap();
        assert_switch_notice(&events, Some("Stopped 2 runs of recurring tasks."));
        current.unwrap().shutdown().unwrap();
        drop(visit);
        parent.host.shutdown().unwrap();
    }

    #[test]
    fn leaving_runs_does_nothing_when_the_switch_is_refused() {
        use crate::hosted_session_lifecycle::HostedSessionAction;
        let (parent, release) = held_schedule_parent();
        let store = parent.thread.schedules().unwrap();
        let task = crate::surfaces::schedule::tests::create_task(&store, "Commit digest", 10);
        let run = start_held_run(&parent, &task);
        let mut current = Some(parent.thread.clone());
        let mut visit = AgentVisit::new(&parent);
        publish_main_schedule(&mut visit, &parent);
        let events = hosted_switch_events(
            &parent,
            &mut visit.state,
            &mut current,
            HostedSessionAction::ResumeSaved {
                session_id: "missing session".into(),
            },
        );
        assert!(events.iter().any(
            |event| matches!(event, super::TuiEvent::OperationRejected(message)
            if message.starts_with("failed to load saved conversation: "))
        ));
        assert_switch_notice(&events, None);
        assert_eq!(store.view().live, [run.clone()]);
        assert_eq!(current.unwrap().thread_id(), parent.thread.thread_id());
        assert!(
            !parent
                .thread
                .task_registry()
                .get(&run.agent_task_id)
                .unwrap()
                .control
                .cancel
                .is_cancelled()
        );
        release.send(()).unwrap();
        wait_for_schedule(|| store.view().live.is_empty());
        assert_eq!(
            store.runs(&task.id, 1).unwrap()[0].outcome,
            orca_runtime::schedules::Outcome::Report
        );
        drop(visit);
        parent.shutdown();
    }

    #[test]
    fn leaving_runs_reopen_recovers_a_run_that_outlived_the_owner() {
        use crate::hosted_session_lifecycle::HostedSessionAction;
        let (parent, release) = held_schedule_parent();
        let store = parent.thread.schedules().unwrap();
        let now = chrono::Utc::now().timestamp_millis();
        store.set_clock(super::Arc::new(move || now));
        let task = crate::surfaces::schedule::tests::create_task(&store, "Slow digest", 10);
        let owner = parent.thread.session_id().unwrap().to_owned();
        let run = start_held_run(&parent, &task);
        let child_id = run.thread_id.unwrap();
        let host = parent.host.handle();
        let mut visit = AgentVisit::new(&parent);
        let mut current = Some(parent.thread.clone());
        publish_main_schedule(&mut visit, &parent);
        let events = hosted_switch_events(
            &parent,
            &mut visit.state,
            &mut current,
            HostedSessionAction::New,
        );
        assert_switch_notice(&events, Some("Stopped 1 run of a recurring task."));
        wait_for_schedule(|| host.resolve_live_thread(&owner).is_err());
        assert!(host.resolve_live_thread(&child_id).is_ok());
        release.send(()).unwrap();
        wait_for_schedule(|| host.resolve_live_thread(&child_id).is_err());

        let events = hosted_switch_events(
            &parent,
            &mut visit.state,
            &mut current,
            HostedSessionAction::ResumeSaved { session_id: owner },
        );
        assert_switch_notice(&events, None);
        let reopened = current.unwrap();
        let restored = reopened.schedules().unwrap();
        let runs = restored.runs(&task.id, 5).unwrap();
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].reason.as_deref(), Some("Orca quit during the run"));
        assert!(visit.state.schedules.as_ref().unwrap().live.is_empty());
        visit.state.show_agents();
        let frame = crate::test_support::frame_string(&mut visit.state, 145, 40);
        assert!(frame.contains("No tasks yet"), "{frame}");
        visit.state.show_conversation();
        crate::surfaces::schedule::open(&mut visit.state);
        let frame = crate::test_support::frame_string(&mut visit.state, 145, 40);
        assert!(frame.contains(" · last interrupted"), "{frame}");
        assert_eq!(restored.view().tasks[0].next_due_at_ms, task.next_due_at_ms);
        reopened.shutdown().unwrap();
        drop(visit);
        parent.host.shutdown().unwrap();
    }

    fn after_owner_lease_released<T>(
        mut operation: impl FnMut() -> std::io::Result<T>,
    ) -> std::io::Result<T> {
        // Thread shutdown acknowledges before the actor drops its owner lease.
        let deadline = std::time::Instant::now() + super::Duration::from_secs(10);
        loop {
            let error = match operation() {
                Err(error)
                    if matches!(
                        error.get_ref().and_then(
                            |source| source.downcast_ref::<orca_platform::PlatformError>()
                        ),
                        Some(orca_platform::PlatformError::LockContended { .. })
                    ) =>
                {
                    error
                }
                result => return result,
            };
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            if remaining.is_zero() {
                return Err(error);
            }
            std::thread::sleep(remaining.min(super::Duration::from_millis(10)));
        }
    }

    #[test]
    fn compressed_main_and_agent_resume_with_their_hosted_rows() {
        use crate::transcript_state::ChatMessage;
        use orca_core::config::HistoryMode;
        use orca_runtime::thread_store::{archive_session, compress_session, list_session_page};

        let rows = |thread: &super::RuntimeThreadHandle, mode: &HistoryMode| {
            let (sender, events) = crossbeam_channel::unbounded();
            crate::hosted_session::emit_typed_history_snapshot(thread, mode, None, &sender)
                .unwrap();
            let super::TuiEvent::HistoryLoaded { messages, .. } = events.try_recv().unwrap() else {
                panic!("expected hosted history rows");
            };
            messages
        };
        let parent = ChildThread::configured(|config| {
            config.approval_mode = orca_core::approval_types::ApprovalMode::FullAuto;
        });
        let (sender, _) = crossbeam_channel::unbounded();
        run_child_turn(
            &parent.thread,
            parent.config.clone(),
            "subagent sync mock_usage",
            &sender,
        );
        let main = parent.thread.session_id().unwrap().to_owned();
        let agent = list_session_page(0, 100, false, None)
            .unwrap()
            .sessions
            .into_iter()
            .find(|session| session.parent_id.as_deref() == Some(main.as_str()))
            .unwrap()
            .session_id;
        parent.host.shutdown().unwrap();

        let host = orca_runtime::runtime_host::RuntimeHost::start().unwrap();
        let paths =
            [(main, "subagent sync mock_usage"), (agent, "mock_usage")].map(|(id, prompt)| {
                let mut config = parent.config.clone();
                config.history_mode = HistoryMode::Resume(id.clone());
                let active = host
                    .start_thread(config.clone(), "ended conversation")
                    .unwrap();
                let expected = rows(&active, &config.history_mode);
                assert!(
                    expected
                        .iter()
                        .any(|row| matches!(row, ChatMessage::User(text) if text == prompt)),
                    "{expected:?}"
                );
                active.shutdown().unwrap();
                let archived = after_owner_lease_released(|| archive_session(&id)).unwrap();
                let plain = host
                    .start_thread(config.clone(), "plain archive")
                    .unwrap_or_else(|error| panic!("plain archive {id}: {error}"));
                assert_eq!(
                    format!("{:?}", rows(&plain, &config.history_mode)),
                    format!("{expected:?}")
                );
                plain.shutdown().unwrap();
                let compressed = after_owner_lease_released(|| compress_session(&id)).unwrap();
                let resumed = host.start_thread(config, "compressed archive");
                (id, archived, compressed, expected, resumed)
            });
        let errors = paths
            .iter()
            .filter_map(|(id, _, _, _, result)| {
                result.as_ref().err().map(|error| format!("{id}: {error}"))
            })
            .collect::<Vec<_>>();
        assert!(errors.is_empty(), "{}", errors.join("\n"));
        for (id, archived, compressed, expected, resumed) in paths {
            let thread = resumed.unwrap();
            assert_eq!(thread.session_id(), Some(id.as_str()));
            let actual = rows(&thread, &HistoryMode::Resume(id.clone()));
            assert_eq!(format!("{actual:?}"), format!("{expected:?}"));
            assert!(archived.is_file());
            assert!(!compressed.exists());
            let page = list_session_page(0, 100, true, None).unwrap();
            let saved = page
                .sessions
                .iter()
                .filter(|session| session.session_id == id);
            let [saved]: [_; 1] = saved.collect::<Vec<_>>().try_into().unwrap();
            assert!(saved.archived);
            assert_eq!(saved.path, archived);
            thread.shutdown().unwrap();
        }
        host.shutdown().unwrap();
    }

    #[test]
    fn recurring_run_conversations_stay_out_of_tui_lists_and_latest() {
        use crate::console::threads::{ThreadRow, thread_rows};
        use crate::surfaces::{SurfaceCommand, sessions, view};
        use orca_core::config::HistoryMode;
        use orca_runtime::surface::RuntimeSurfaceHostHandle;
        use orca_runtime::thread_store::{
            archive_session, compress_session, list_session_page, load_session,
        };

        let (parent, release) = held_schedule_parent_with(|config| {
            config.approval_mode = orca_core::approval_types::ApprovalMode::FullAuto;
        });
        let (sender, _) = crossbeam_channel::unbounded();
        run_child_turn(
            &parent.thread,
            parent.config.clone(),
            "subagent sync mock_usage",
            &sender,
        );
        let owner = parent.thread.session_id().unwrap().to_owned();
        let other = parent
            .host
            .start_thread(parent.config.clone(), "Ordinary saved conversation")
            .unwrap();
        let other_id = other.session_id().unwrap().to_owned();
        other.shutdown().unwrap();
        let archived_main = parent
            .host
            .start_thread(parent.config.clone(), "Ordinary archived conversation")
            .unwrap();
        let archived_main_id = archived_main.session_id().unwrap().to_owned();
        archived_main.shutdown().unwrap();
        after_owner_lease_released(|| archive_session(&archived_main_id)).unwrap();
        let task = crate::surfaces::schedule::tests::create_task(
            &parent.thread.schedules().unwrap(),
            "Recurring catalog digest",
            10,
        );
        let run = start_held_run(&parent, &task);
        let run_id = run.thread_id.unwrap();
        let run_transcript = load_session(&run_id).unwrap();
        let mut state = crate::test_support::test_state();
        state.workspace_path = parent.config.cwd.as_ref().unwrap().display().to_string();
        let (actions, _) = crossbeam_channel::unbounded();
        let mut config = parent.config.clone();
        let shared = super::Arc::new(super::Mutex::new(config.clone()));
        let picker_shortcut = |state: &mut AppState, key| {
            let mut surface = state.command_surface.take().unwrap();
            assert!(matches!(
                crate::surfaces::on_command(state, &mut surface, SurfaceCommand::Shortcut(key)),
                crate::command_surface::SurfaceOutcome::Stay
            ));
            state.command_surface = Some(surface);
        };
        let assert_picker_ids = |state: &AppState, expected: &[&str]| {
            let surface = state.command_surface.as_ref().unwrap();
            let surface = view(state, surface, 140);
            let ids = surface
                .items
                .iter()
                .map(|row| row.id.as_str())
                .collect::<Vec<_>>();
            assert_eq!(ids.len(), expected.len(), "{ids:?}");
            assert!(expected.iter().all(|id| ids.contains(id)), "{ids:?}");
        };

        for phase in ["live", "ended", "archived", "compressed"] {
            let archived = matches!(phase, "archived" | "compressed");
            RuntimeSurfaceHostHandle::wait_for_saved_session_index().unwrap();
            let all = list_session_page(0, 100, true, None).unwrap();
            let saved_run = all
                .sessions
                .iter()
                .find(|row| row.session_id == run_id)
                .unwrap();
            assert_eq!(saved_run.archived, archived);
            assert!(saved_run.is_scheduled_run().unwrap());
            assert_eq!(
                saved_run.path.extension().unwrap() == "zst",
                phase == "compressed"
            );
            let picker_id = |id: &str| {
                let summary = all
                    .sessions
                    .iter()
                    .find(|row| row.session_id == id)
                    .unwrap();
                crate::session_picker_actions::session_catalog_identity(summary)
            };
            let ordinary_child = all
                .sessions
                .iter()
                .find(|row| row.parent_id.as_deref() == Some(&owner) && row.session_id != run_id)
                .unwrap();
            assert!(!ordinary_child.is_scheduled_run().unwrap());

            state.console = None;
            sessions::open_at_launch(&mut state);
            picker_shortcut(&mut state, 't');
            assert_picker_ids(&state, &[picker_id(&owner), picker_id(&other_id)]);
            state.command_surface = None;
            crate::slash_command_actions::handle_slash_command(
                "/resume",
                &mut config,
                &shared,
                &mut state,
                &actions,
            )
            .unwrap();
            picker_shortcut(&mut state, 't');
            assert_picker_ids(&state, &[picker_id(&owner), picker_id(&other_id)]);
            picker_shortcut(&mut state, 'g');
            assert_picker_ids(&state, &[picker_id(&archived_main_id)]);
            state.command_surface = None;

            let active =
                RuntimeSurfaceHostHandle::list_saved_session_page_with_parent_context(0, 100, None)
                    .unwrap();
            let catalog =
                crate::session_catalog::SessionCatalog::from_page(&state.workspace_path, active);
            assert_eq!(
                catalog
                    .children_of(&owner)
                    .map(|child| child.session_id.as_str())
                    .collect::<Vec<_>>(),
                [ordinary_child.session_id.as_str()]
            );
            state.console = Some(Default::default());
            let threads = &mut state.console.as_mut().unwrap().threads;
            threads.catalog = Some(catalog);
            let rows = thread_rows(&state, &state.console.as_ref().unwrap().threads);
            assert!(
                rows.iter()
                    .any(|row| matches!(row, ThreadRow::Project { count: 3, .. }))
            );
            let ids = rows
                .iter()
                .filter_map(|row| match row {
                    ThreadRow::Session { summary, .. } => Some(summary.session_id.as_str()),
                    _ => None,
                })
                .collect::<Vec<_>>();
            assert_eq!(ids.len(), 2, "{phase}: {ids:?}");
            assert!(ids.contains(&owner.as_str()) && ids.contains(&other_id.as_str()));

            let query = &saved_run.title;
            let search = RuntimeSurfaceHostHandle::list_saved_session_page_with_parent_context(
                0,
                1,
                Some(query),
            )
            .unwrap();
            if !archived {
                assert_eq!(search.sessions[0].session_id, run_id);
                assert!(search.sessions.iter().any(|row| row.session_id == owner));
            }
            crate::console::actions::set_threads_query(&mut state, query.clone());
            let threads = &mut state.console.as_mut().unwrap().threads;
            threads.search.as_mut().unwrap().catalog = Some(
                crate::session_catalog::SessionCatalog::from_page(&state.workspace_path, search),
            );
            let rows = thread_rows(&state, &state.console.as_ref().unwrap().threads);
            assert!(!rows.iter().any(|row| matches!(row, ThreadRow::Session { summary, .. } if summary.session_id == run_id)));
            assert_eq!(load_session(&run_id).unwrap().meta.session_id, run_id);
            assert_ne!(load_session("latest").unwrap().meta.session_id, run_id);

            match phase {
                "live" => {
                    let first = list_session_page(0, 1, false, None).unwrap();
                    assert_eq!(first.sessions[0].session_id, run_id);
                    assert_eq!(first.next_offset, Some(1));
                    let latest = load_session("latest").unwrap().meta.session_id;
                    assert!(latest == owner || latest == other_id, "{latest}");
                    release.send(()).unwrap();
                    wait_for_schedule(|| parent.thread.schedules().unwrap().view().live.is_empty());
                }
                "ended" | "archived" | "compressed" => {
                    if phase == "ended" {
                        parent.thread.shutdown().unwrap();
                        wait_for_schedule(|| {
                            parent.host.handle().resolve_live_thread(&run_id).is_err()
                        });
                        assert!(run_transcript.path.is_file());
                    }
                    let mut reopen = parent.config.clone();
                    reopen.history_mode = HistoryMode::Resume(run_id.clone());
                    let explicit = parent
                        .host
                        .start_thread(reopen, "open the run by id")
                        .unwrap_or_else(|error| panic!("{phase}: {error}"));
                    assert_eq!(explicit.session_id(), Some(run_id.as_str()));
                    explicit.shutdown().unwrap();
                    if phase == "ended" {
                        after_owner_lease_released(|| archive_session(&run_id)).unwrap();
                    } else if phase == "archived" {
                        after_owner_lease_released(|| compress_session(&run_id)).unwrap();
                    }
                }
                _ => unreachable!("unknown catalog phase"),
            }
        }
        parent.host.shutdown().unwrap();
    }

    #[test]
    fn recurring_run_rows_stop_from_workspace_and_stay_gone_after_reopen() {
        use crate::protocol::{TuiEvent, UserAction};
        use crossterm::event::KeyCode;
        use orca_runtime::runtime_host::ScheduleControl;
        use orca_runtime::schedules::Outcome;
        let (parent, release) = held_schedule_parent();
        let store = parent.thread.schedules().unwrap();
        let task = crate::surfaces::schedule::tests::create_task(&store, "Commit digest", 10);
        let mut visit = AgentVisit::new(&parent);
        publish_main_schedule(&mut visit, &parent);
        let (watch_tx, watch_rx) = crossbeam_channel::unbounded();
        crate::hosted_session::announce_runtime_ready(&parent.thread, &watch_tx, &visit.control);
        let run = start_held_run(&parent, &task);
        let latest = |view: &orca_runtime::schedules::SchedulesView| {
            view.live.iter().any(|entry| entry == &run)
        };
        let deadline = std::time::Instant::now() + super::Duration::from_secs(10);
        loop {
            let event = watch_rx.recv_deadline(deadline).unwrap();
            let bound = matches!(&event, TuiEvent::SchedulesUpdated(Some(view)) if latest(view));
            visit.state.update(event);
            if bound {
                break;
            }
        }
        let (actions, sent) = crossbeam_channel::unbounded();
        let tick = visit.state.tick;
        let now = std::time::Instant::now();
        let cadence = super::Duration::from_millis(100);
        let mut frame_owner = crate::renderer_frame::RendererFrameOwner::new(now, cadence, cadence);
        let mut terminal = crate::terminal_presentation::TerminalPresentation::new(
            false,
            crate::terminal_presentation::TerminalPresentationProfile {
                osc9_supported: false,
                tmux_passthrough: false,
            },
        );
        frame_owner.prepare_iteration(now + cadence, &mut visit.state, &mut terminal);
        assert_ne!(visit.state.tick, tick);
        schedule_key(&mut visit.state, &parent.config, &actions, &[KeyCode::Esc]);
        assert!(
            sent.try_iter().all(|action| !matches!(
                action,
                UserAction::StopTask { .. } | UserAction::Interrupt
            ))
        );
        assert_eq!(store.view().live, [run.clone()]);
        assert!(visit.state.workflow_tasks().is_empty());
        let frame = crate::test_support::frame_string(&mut visit.state, 145, 40);
        assert!(frame.contains("Agents 1 active"), "{frame}");
        visit.state.select_next_agent_dock_task();
        assert_eq!(
            visit.state.selected_agent_dock_task().unwrap().id,
            run.agent_task_id
        );
        let frame = crate::test_support::frame_string(&mut visit.state, 145, 40);
        assert!(
            frame.contains("Commit digest · scheduled · running"),
            "{frame}"
        );
        assert!(visit.state.agent_hit_areas.iter().any(|hit| matches!(
            &hit.target,
            crate::agent_workspace::AgentHitTarget::DockAgent(id) if id == &run.agent_task_id
        )));
        crate::surfaces::usage_status::open(&mut visit.state, &parent.config, 1);
        visit.state.command_surface.as_mut().unwrap().query = "Active tasks".into();
        let frame = crate::test_support::frame_string(&mut visit.state, 145, 40);
        assert!(
            frame
                .lines()
                .any(|line| line.trim() == "1" || line.trim_end().ends_with(" 1")),
            "{frame}"
        );
        visit.state.command_surface = None;
        visit.state.console = Some(Default::default());
        assert_eq!(load_schedule_catalog(&mut visit.state, &parent).len(), 1);
        let frame = crate::test_support::frame_string(&mut visit.state, 145, 40);
        assert!(frame.contains("Subagents · 1"), "{frame}");
        assert!(frame.contains("Commit digest · scheduled"), "{frame}");
        visit.state.update(TuiEvent::SideConversationChanged {
            active: true,
            available: false,
            parent_thread_id: parent.thread.thread_id().into(),
            parent_title: "Main".into(),
            parent_status: super::SideParentStatus::Idle,
        });
        assert!(visit.state.agent_display_tasks().is_empty());
        visit.state.update(TuiEvent::SideConversationChanged {
            active: false,
            available: false,
            parent_thread_id: parent.thread.thread_id().into(),
            parent_title: "Main".into(),
            parent_status: super::SideParentStatus::Idle,
        });
        publish_main_schedule(&mut visit, &parent);
        visit.state.console = None;
        visit.state.show_agents();
        let row = visit.state.agent_rows().pop().unwrap();
        let crate::agent_workspace::AgentWorkspaceRow::Subagent { task: row, .. } = row else {
            panic!("scheduled agent row");
        };
        assert_eq!(row.started_at_ms, Some(run.started_at_ms));
        assert_eq!(row.description, "Commit digest · scheduled");
        let (events, notices) = crossbeam_channel::unbounded();
        let (mut dispatcher, commands) = crate::action_dispatcher::TuiActionDispatcher::spawn(
            sent,
            events,
            visit.control.clone(),
            8,
            8,
        )
        .unwrap();
        schedule_key(
            &mut visit.state,
            &parent.config,
            &actions,
            &[KeyCode::Char('s')],
        );
        let notice = notices
            .recv_timeout(super::Duration::from_secs(10))
            .unwrap();
        assert!(
            matches!(&notice, TuiEvent::Notice(text) if text == "Stopping \"Commit digest · scheduled\".")
        );
        visit.state.update(notice);
        assert!(commands.is_empty());
        release.send(()).unwrap();
        let deadline = std::time::Instant::now() + super::Duration::from_secs(10);
        loop {
            let event = watch_rx.recv_deadline(deadline).unwrap();
            let settled = matches!(&event, TuiEvent::SchedulesUpdated(Some(view)) if view.live.is_empty() && view.tasks[0].last_outcome == Some(Outcome::Interrupted));
            visit.state.update(event);
            if settled {
                break;
            }
        }
        assert!(
            super::read_parent_snapshot(&parent.thread)
                .unwrap()
                .tasks
                .is_empty()
        );
        let record = store.runs(&task.id, 1).unwrap().pop().unwrap();
        assert_eq!(record.outcome, Outcome::Interrupted);
        assert_eq!(record.reason.as_deref(), Some("Stopped by you"));
        let stale_stop = crate::action_dispatcher::stop_scheduled_run(
            &parent.thread,
            &run.agent_task_id,
            orca_runtime::surface::StopOrigin::AgentsPanel,
            None,
        );
        assert!(
            matches!(stale_stop, TuiEvent::Notice(text) if text == "the task had already finished.")
        );
        assert_eq!(
            store.view().tasks[0].failures_in_a_row,
            task.failures_in_a_row
        );
        let frame = crate::test_support::frame_string(&mut visit.state, 145, 40);
        assert!(frame.contains("No tasks yet"), "{frame}");
        visit.state.show_conversation();
        crate::surfaces::schedule::open(&mut visit.state);
        let frame = crate::test_support::frame_string(&mut visit.state, 145, 40);
        assert!(frame.contains(" · last interrupted"), "{frame}");
        visit.state.command_surface = None;
        visit.state.console = Some(Default::default());
        assert_eq!(load_schedule_catalog(&mut visit.state, &parent).len(), 1);
        let frame = crate::test_support::frame_string(&mut visit.state, 145, 40);
        assert!(!frame.contains("Subagents · 1"), "{frame}");
        dispatcher.shutdown().unwrap();
        drop(visit);

        start_held_run(&parent, &task);
        parent
            .thread
            .schedule_control(ScheduleControl::Leave)
            .unwrap();
        release.send(()).unwrap();
        wait_for_schedule(|| store.view().live.is_empty());
        let parent = resume_parent(parent);
        let restored = parent.thread.schedules().unwrap();
        let record = restored.runs(&task.id, 1).unwrap().pop().unwrap();
        assert_eq!(record.outcome, Outcome::Interrupted);
        assert_eq!(
            record.reason.as_deref(),
            Some("The conversation was closed during the run")
        );
        let mut reopened = AgentVisit::new(&parent);
        publish_main_schedule(&mut reopened, &parent);
        reopened.state.show_agents();
        let frame = crate::test_support::frame_string(&mut reopened.state, 145, 40);
        assert!(frame.contains("No tasks yet"), "{frame}");
        reopened.state.show_conversation();
        let frame = crate::test_support::frame_string(&mut reopened.state, 145, 40);
        assert!(!frame.contains("Agents 1 active"), "{frame}");
        crate::surfaces::usage_status::open(&mut reopened.state, &parent.config, 1);
        reopened.state.command_surface.as_mut().unwrap().query = "Active tasks".into();
        let frame = crate::test_support::frame_string(&mut reopened.state, 145, 40);
        assert!(
            frame
                .lines()
                .any(|line| line.trim() == "0" || line.trim_end().ends_with(" 0")),
            "{frame}"
        );
        reopened.state.command_surface = None;
        let mut saved_runs = load_schedule_catalog(&mut reopened.state, &parent);
        assert_eq!(saved_runs.len(), 2);
        let frame = crate::test_support::frame_string(&mut reopened.state, 145, 40);
        assert!(!frame.contains("Subagents ·"), "{frame}");
        for id in &saved_runs {
            let path = orca_runtime::thread_store::compress_session(id).unwrap();
            assert_eq!(path.extension().unwrap(), "zst");
        }
        let mut compressed_runs = load_schedule_catalog(&mut reopened.state, &parent);
        saved_runs.sort();
        compressed_runs.sort();
        assert_eq!(compressed_runs, saved_runs);
        let frame = crate::test_support::frame_string(&mut reopened.state, 145, 40);
        assert!(!frame.contains("Subagents ·"), "{frame}");
        crate::surfaces::schedule::open(&mut reopened.state);
        let frame = crate::test_support::frame_string(&mut reopened.state, 200, 40);
        assert!(frame.contains(" · last interrupted"), "{frame}");
        drop(reopened);
        parent.shutdown();
    }

    #[test]
    fn recurring_run_focused_transcript_survives_replacement_and_deletion() {
        use crate::protocol::UserAction;
        use orca_runtime::runtime_host::ScheduleControl;
        use orca_runtime::surface::{
            AttachResult, FreshAttachRequest, SurfaceAttachmentRole, SurfaceCapability,
            SurfaceSubscriptionItem,
        };
        for replace in [true, false] {
            let (parent, release) = held_schedule_parent();
            let store = parent.thread.schedules().unwrap();
            let task = crate::surfaces::schedule::tests::create_task(&store, "Commit digest", 10);
            let run = start_held_run(&parent, &task);
            let thread_id = run.thread_id.as_ref().unwrap();
            let child = parent.host.handle().resolve_live_thread(thread_id).unwrap();
            let surface = child.surface();
            let AttachResult::FreshAttached { attachment } =
                surface.attach_fresh(FreshAttachRequest {
                    request_id: super::SurfaceRequestId::new(),
                    role: SurfaceAttachmentRole::Tui,
                    requested_capabilities: [SurfaceCapability::ReadSnapshot].into(),
                    interaction_capabilities: Default::default(),
                })
            else {
                panic!("attach closure witness")
            };
            let mut subscription = surface
                .claim_subscription(&attachment.subscription)
                .unwrap();
            let mut visit = AgentVisit::new(&parent);
            visit.open(&crate::surface_projection::scheduled_run_summary(&run));
            release.send(()).unwrap();
            wait_for_schedule(|| store.view().live.is_empty());
            wait_for_schedule(|| {
                visit.apply();
                crate::test_support::frame_string(&mut visit.state, 120, 40)
                    .contains("Mock completed after tool execution.")
            });
            assert!(parent.host.handle().resolve_live_thread(thread_id).is_ok());
            if replace {
                parent
                    .thread
                    .schedule_control(ScheduleControl::RunNow {
                        id: task.id.clone(),
                    })
                    .unwrap();
                release.send(()).unwrap();
            } else {
                store.delete(&task.id).unwrap();
            }
            let deadline = std::time::Instant::now() + super::Duration::from_secs(10);
            loop {
                let remaining = deadline.saturating_duration_since(std::time::Instant::now());
                assert!(!remaining.is_zero(), "the run's surface did not seal");
                match subscription.recv_timeout(remaining) {
                    Some(SurfaceSubscriptionItem::Sealed { .. }) => break,
                    Some(_) => {}
                    None => panic!("the run's surface disconnected before Sealed"),
                }
            }
            visit.apply();
            visit.state.console = Some(Default::default());
            let frame = crate::test_support::frame_string(&mut visit.state, 145, 40);
            assert!(
                frame.contains("← Main · Commit digest · scheduled · idle"),
                "{frame}"
            );
            assert!(
                frame.contains("Mock completed after tool execution."),
                "{frame}"
            );
            assert_eq!(
                visit.state.conversation_target().task_id(),
                Some(run.agent_task_id.as_str())
            );
            let target = visit.state.submission_target(false);
            let refusal = visit
                .view
                .send_to_agent(
                    &target,
                    UserAction::QueuePrompt {
                        target: target.clone(),
                        prompt: "Do not send".into(),
                        bindings: Default::default(),
                        images: Vec::new(),
                    },
                )
                .err()
                .expect("a finished run refuses input");
            assert_eq!(refusal.message, crate::hosted_view::FINISHED_AGENT);
            visit
                .view
                .handle(super::HostedChildAction::Return, &visit.control);
            visit.apply();
            assert!(visit.state.conversation_target().task_id().is_none());
            drop(visit);
            parent.shutdown();
        }
    }

    #[test]
    fn recurring_schedule_view_is_resent_on_return_to_main() {
        use std::sync::{Arc, Mutex};

        for enabled in [true, false] {
            let parent = ChildThread::configured(|config| config.alarms.interactive = enabled);
            let expected = parent.thread.schedules().map(|store| {
                crate::surfaces::schedule::tests::create_task(&store, "Daily digest", 10);
                store.view()
            });
            assert_eq!(expected.is_some(), enabled);
            let snapshot = super::read_parent_snapshot(&parent.thread).unwrap();
            let mut visit = AgentVisit::new(&parent);
            let attachment = visit.state.active_session_attachment.unwrap();
            let (sender, events) = crossbeam_channel::unbounded();
            super::project_returned_main(
                &parent.thread,
                &snapshot,
                attachment,
                &sender,
                &visit.control,
                &Arc::new(Mutex::new(super::AttachmentRouting::new(attachment))),
            )
            .unwrap();
            let mut received = false;
            for event in events.try_iter() {
                if let Ok(Some(payload)) = accept_attached_tui_event(&mut visit.state, event) {
                    received |= matches!(&payload, crate::protocol::TuiEvent::SchedulesUpdated(view) if *view == expected);
                    visit.state.update(payload);
                }
            }
            assert!(received);
            assert_eq!(visit.state.schedules, expected);
            parent.shutdown();
        }
    }

    #[test]
    fn the_alarm_view_is_sent_again_on_return_to_main() {
        use std::sync::{Arc, Mutex};

        let parent = ChildThread::configured(|config| config.alarms.interactive = true);
        let store = parent.thread.alarms().unwrap();
        store.set_clock(Arc::new(|| 0));
        store.set(60_000, "check CI").unwrap();
        let snapshot = super::read_parent_snapshot(&parent.thread).unwrap();
        let visit = AgentVisit::new(&parent);
        let attachment = visit.state.active_session_attachment.unwrap();
        let (sender, events) = crossbeam_channel::unbounded();
        super::project_returned_main(
            &parent.thread,
            &snapshot,
            attachment,
            &sender,
            &visit.control,
            &Arc::new(Mutex::new(super::AttachmentRouting::new(attachment))),
        )
        .unwrap();
        let mut state = visit.state;
        for event in events.try_iter() {
            if let Ok(Some(payload)) = accept_attached_tui_event(&mut state, event) {
                state.update(payload);
            }
        }
        assert_eq!(state.alarms, Some(store.view()));
        parent.shutdown();
    }

    fn returned_and_resumed_main(
        main: ChildThread,
        live: &AppState,
    ) -> (
        Vec<crate::transcript_state::ChatMessage>,
        Vec<crate::transcript_state::ChatMessage>,
    ) {
        let agents = |state: &AppState| {
            state
                .workflow_tasks()
                .iter()
                .filter(|row| row.task_type == TaskType::Subagent)
                .map(|row| (row.id.clone(), row.description.clone(), row.status))
                .collect::<Vec<_>>()
        };
        let row = agent_row(&main);
        let return_to_main = |main: &ChildThread| {
            let mut visit = AgentVisit::new(main);
            visit.open(&row);
            visit
                .view
                .handle(super::HostedChildAction::Return, &visit.control);
            visit.apply();
            (agents(&visit.state), visit.state.transcript.messages)
        };
        let (returned_agents, returned) = return_to_main(&main);
        let resumed = resume_parent(main);
        let (resumed_agents, cold) = return_to_main(&resumed);
        resumed.shutdown();
        assert_eq!(returned_agents, agents(live), "Agents after return");
        assert_eq!(resumed_agents, returned_agents, "Agents after resume");
        (returned, cold)
    }

    fn main_agent_line_order(messages: &[crate::transcript_state::ChatMessage]) -> Vec<&str> {
        use crate::transcript_state::ChatMessage;
        messages
            .iter()
            .filter_map(|message| match message {
                ChatMessage::System { text, .. } if text.starts_with("Delegating") => {
                    Some("launch")
                }
                ChatMessage::System { text, .. } if text.starts_with("Agent completed:") => {
                    Some("end")
                }
                ChatMessage::Assistant(text) | ChatMessage::AssistantChunk { text, .. }
                    if text.contains("Mock completed after tool execution.")
                        || text.contains("Mock release-marker stream completed.") =>
                {
                    Some("reply")
                }
                _ => None,
            })
            .collect()
    }

    #[test]
    fn a_kept_agents_end_after_mains_reply_keeps_its_committed_order() {
        use crate::protocol::TuiEvent;
        let main = parent_with_kept_agents();
        let release = ReleaseOnDrop(main.home.path().join("release-late-agent"));
        let (sender, events) = crossbeam_channel::unbounded();
        let worker = {
            let thread = main.thread.clone();
            let config = main.config.clone();
            let prompt = format!("subagent async mock_stage3 hold {}", release.display());
            std::thread::spawn(move || run_child_turn(&thread, config, &prompt, &sender))
        };
        // Release only after the first main reply is a committed item.
        wait_for_surface(&main.thread, |snapshot| {
            snapshot
                .items
                .iter()
                .any(|item| {
                    matches!(item,
            orca_runtime::surface::SurfaceItem::AssistantMessage { text, .. }
                if text.as_str() == "Mock completed after tool execution." )
                })
                .then_some(())
        });
        std::fs::write(&*release, b"").unwrap();
        worker.join().unwrap();
        let mut state = AppState::new(
            crossbeam_channel::unbounded().0,
            "test".into(),
            "mock".into(),
            "/tmp".into(),
        );
        for event in events.try_iter() {
            let event: TuiEvent = event.into_test_payload();
            state.update(event);
        }
        let (returned, cold) = returned_and_resumed_main(main, &state);
        let live = main_agent_line_order(&state.transcript.messages);
        assert_eq!(live, ["launch", "reply", "end", "reply"], "live");
        assert_eq!(main_agent_line_order(&returned), live, "return");
        assert_eq!(main_agent_line_order(&cold), live, "resume");
    }

    #[test]
    fn a_kept_agents_end_committed_during_the_next_dated_turn_stays_there() {
        use orca_runtime::surface::{SurfaceAssistantStreamState, SurfaceSubagentStatus};
        let main = parent_with_kept_agents();
        let child_release = ReleaseOnDrop(main.home.path().join("release-agent-from-first-turn"));
        let first_release = ReleaseOnDrop(main.home.path().join("release-first-turn"));
        let release = ReleaseOnDrop(main.home.path().join("release-next-turn"));
        let (sender, events) = crossbeam_channel::unbounded();
        let spawn = |prompt: String| {
            let thread = main.thread.clone();
            let config = main.config.clone();
            let sender = sender.clone();
            std::thread::spawn(move || child_turn_status(&thread, config, &prompt, &sender))
        };
        let first_turn = spawn(format!(
            "mock_stage3_textless_parent {} mock_stage3 hold {}",
            first_release.display(),
            child_release.display()
        ));
        let first = wait_for_surface(&main.thread, |snapshot| {
            crate::surface_projection::workflow_task_summaries(snapshot)
                .into_iter()
                .find(|row| {
                    row.task_type == TaskType::Subagent
                        && row.status == TaskStatus::Running
                        && row.subagent_child_thread_id.is_some()
                })
        });
        std::fs::write(&*first_release, b"").unwrap();
        assert_eq!(
            first_turn.join().unwrap(),
            "failed",
            "textless first turn leaves its kept child running"
        );
        assert!(!main.thread.is_busy());
        let first_operation = super::read_parent_snapshot(&main.thread)
            .unwrap()
            .operation_history
            .last()
            .unwrap()
            .operation_id
            .clone();
        let worker = spawn(format!("mock_stream_release_marker {}", release.display()));
        let turn_tasks = wait_for_surface(&main.thread, |snapshot| {
            snapshot
                .assistant_streams
                .iter()
                .any(|stream| {
                    stream.state == SurfaceAssistantStreamState::Open
                        && stream
                            .text
                            .as_str()
                            .contains("Mock release-marker stream started.")
                })
                .then(|| {
                    snapshot
                        .operation_history
                        .iter()
                        .chain(&snapshot.foreground_operation)
                        .flat_map(|operation| &operation.agent_loop_turns)
                        .filter_map(|turn| turn.admitted_main_task_id.clone())
                        .collect::<Vec<_>>()
                })
        });
        let registry = main.thread.task_registry();
        let dates = turn_tasks
            .iter()
            .map(|id| {
                let row = registry.get(id.as_str()).unwrap();
                assert_eq!(row.task_type, TaskType::MainSession);
                row.started_at_ms.unwrap()
            })
            .collect::<Vec<_>>();
        std::fs::write(&*child_release, b"").unwrap();
        let ended = wait_for_surface(&main.thread, |snapshot| {
            snapshot
                .subagents
                .iter()
                .any(|agent| {
                    agent.task_id.as_str() == first.id
                        && agent.status == SurfaceSubagentStatus::Completed
                })
                .then_some(())?;
            snapshot
                .tasks
                .iter()
                .find(|task| task.task_id.as_str() == first.id)?
                .completed_at
        });
        std::fs::write(&*release, b"").unwrap();
        assert_eq!(worker.join().unwrap(), "success");
        let mut state = AppState::new(
            crossbeam_channel::unbounded().0,
            "test".into(),
            "mock".into(),
            "/tmp".into(),
        );
        for event in events.try_iter() {
            state.update(event.into_test_payload());
        }
        let snapshot = super::read_parent_snapshot(&main.thread).unwrap();
        assert_eq!(dates.len(), 2, "dated main turns: {dates:?}");
        assert!(dates[0] < dates[1] && dates[1] <= ended.get());
        let task = snapshot
            .tasks
            .iter()
            .find(|task| task.task_id.as_str() == first.id)
            .unwrap();
        assert_eq!(task.parent_operation.as_ref(), Some(&first_operation));
        let (returned, cold) = returned_and_resumed_main(main, &state);
        let live = main_agent_line_order(&state.transcript.messages);
        assert_eq!(live, ["launch", "end", "reply"], "live");
        assert_eq!(main_agent_line_order(&returned), live, "return");
        assert_eq!(main_agent_line_order(&cold), live, "resume");
    }

    /// What the view was sent for one turn of the child.
    struct ViewedTurn {
        started: bool,
        reply: String,
    }

    /// Reads what the bridge sends up to the end of the child's next turn,
    /// keeping every event in `seen`. A turn that does not reach the view
    /// within ten seconds, or a bridge that ends first, fails the test.
    fn next_viewed_turn(
        events: &crossbeam_channel::Receiver<crate::protocol::TuiEvent>,
        seen: &mut Vec<crate::protocol::TuiEvent>,
    ) -> ViewedTurn {
        use crate::protocol::TuiEvent;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let mut turn = ViewedTurn {
            started: false,
            reply: String::new(),
        };
        loop {
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            let event = match events.recv_timeout(remaining) {
                Ok(event) => event,
                Err(crossbeam_channel::RecvTimeoutError::Timeout) => {
                    panic!("the child's turn did not reach its view; it was sent {seen:?}")
                }
                Err(crossbeam_channel::RecvTimeoutError::Disconnected) => {
                    panic!("the child's view ended before its turn did; it was sent {seen:?}")
                }
            };
            let ended = match &event {
                TuiEvent::TurnStarted { .. } => {
                    turn.started = true;
                    None
                }
                TuiEvent::MessageDelta(text) => {
                    turn.reply.push_str(text);
                    None
                }
                // A completed response replaces what was streamed.
                TuiEvent::AssistantResponseCompleted(Some(text), _) => {
                    turn.reply = text.clone();
                    None
                }
                TuiEvent::SessionCompleted { status } => Some(status.clone()),
                _ => None,
            };
            seen.push(event);
            if let Some(status) = ended {
                assert_eq!(status, "success", "the child's turn ends as it did");
                return turn;
            }
        }
    }

    #[test]
    fn a_child_opened_before_its_turn_starts_is_followed_once_it_does() {
        let child = ChildThread::start();
        let control = crate::operation_controller::TuiSurfaceTaskControl::isolated_for_test();
        let (mut bridge, projection, events) = child.open_view(&control);
        assert!(
            projection.foreground_operation_id.is_none(),
            "the child has no operation when its view opens"
        );

        let (turn_tx, _turn_events) = crossbeam_channel::unbounded();
        run_child_turn(
            &child.thread,
            child.config.clone(),
            "hello\nmock_history_echo",
            &turn_tx,
        );
        let mut seen = Vec::new();
        let turn = next_viewed_turn(&events, &mut seen);

        assert!(turn.started, "the view shows the turn starting: {seen:?}");
        assert!(
            turn.reply.contains("hello"),
            "the view shows the child's reply, got {:?}",
            turn.reply
        );
        bridge.stop();
        child.shutdown();
    }

    #[test]
    fn the_view_goes_on_to_the_childs_next_turn() {
        let child = ChildThread::start();
        let control = crate::operation_controller::TuiSurfaceTaskControl::isolated_for_test();
        // The first turn streams its first words and then waits for the
        // marker, so the view opens on it while it runs.
        let marker = child.home.path().join("release-the-first-turn");
        let (first_tx, first_events) = crossbeam_channel::unbounded();
        let first_turn = {
            let thread = child.thread.clone();
            let config = child.config.clone();
            let prompt = format!("mock_stream_release_marker {}", marker.display());
            std::thread::spawn(move || run_child_turn(&thread, config, &prompt, &first_tx))
        };
        loop {
            match first_events.recv_timeout(std::time::Duration::from_secs(10)) {
                Ok(crate::protocol::TuiEvent::MessageDelta(_)) => break,
                Ok(_) => {}
                Err(error) => panic!("the first turn did not start streaming: {error:?}"),
            }
        }
        let (mut bridge, projection, events) = child.open_view(&control);
        assert!(
            projection.foreground_operation_id.is_some(),
            "the view opens on the running first turn"
        );

        std::fs::write(&marker, b"").expect("release the first turn");
        first_turn.join().expect("the first turn's client");
        let mut seen = Vec::new();
        let first = next_viewed_turn(&events, &mut seen);
        let (second_tx, _second_events) = crossbeam_channel::unbounded();
        run_child_turn(
            &child.thread,
            child.config.clone(),
            "two\nmock_history_echo",
            &second_tx,
        );
        let second = next_viewed_turn(&events, &mut seen);

        assert!(first.started, "the view shows the first turn: {seen:?}");
        assert_eq!(
            first.reply,
            "Mock release-marker stream started.Mock release-marker stream completed."
        );
        assert!(
            second.started,
            "the view shows the next turn starting: {seen:?}"
        );
        assert!(
            second.reply.contains("two"),
            "the view shows the next turn's reply after the first's, got {:?}",
            second.reply
        );

        // The child's thread closes after its last turn: the view ends there
        // on its own, and says nothing went wrong.
        let ChildThread {
            thread, host, home, ..
        } = child;
        thread.shutdown().expect("the child's thread closes");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            match events.recv_timeout(remaining) {
                Ok(event) => seen.push(event),
                Err(crossbeam_channel::RecvTimeoutError::Disconnected) => break,
                Err(crossbeam_channel::RecvTimeoutError::Timeout) => {
                    panic!("the view did not end with the child's thread; it was sent {seen:?}")
                }
            }
        }
        bridge.stop();
        host.shutdown().expect("host shutdown");
        drop(home);
        assert!(
            !seen
                .iter()
                .any(|event| matches!(event, crate::protocol::TuiEvent::Error(_))),
            "the view reports no error: {seen:?}"
        );
    }

    #[test]
    fn running_agent_can_use_the_slash_menu_and_stop_from_it() {
        use crate::composer_textarea::{make_textarea, textarea_text};
        use crate::protocol::UserAction;
        use crate::theme::Theme;
        use crate::types::AppStatus;
        use crate::vim::VimState;
        use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};

        let mut held = HeldAgent::start("hold", false, false);
        let row = held.agents(1).pop().unwrap();
        let child = held.child(&row);
        wait_for_surface(&child, |snapshot| {
            (!snapshot.assistant_streams.is_empty()).then_some(())
        });
        let mut visit = AgentVisit::new(&held.parent);
        visit.open(&row);
        let deadline = std::time::Instant::now() + super::Duration::from_secs(10);
        while visit.state.status != AppStatus::Running {
            let event = visit
                .events
                .recv_deadline(deadline)
                .expect("agent's Running projection");
            if let Ok(Some(payload)) = accept_attached_tui_event(&mut visit.state, event) {
                visit.state.update(payload);
            }
        }
        let (tx, rx) = crossbeam_channel::unbounded();
        let mut config = held.parent.config.clone();
        let shared = super::Arc::new(super::Mutex::new(config.clone()));
        let theme = Theme::named(orca_core::config::ThemeName::Dark);
        let mut vim = VimState::new(false);
        let mut press = |code, state: &mut AppState, textarea: &mut _, vim: &mut _| {
            let key = KeyEvent::new(code, KeyModifiers::NONE);
            assert!(crate::queued_input_actions::handle_running_key(
                &Event::Key(key),
                &key,
                state,
                &mut config,
                &shared,
                &tx,
                textarea,
                vim,
                &theme,
            ));
        };
        let mut textarea = make_textarea(&vim, &theme);
        for ch in "/mo".chars() {
            press(KeyCode::Char(ch), &mut visit.state, &mut textarea, &mut vim);
        }
        let highlight = |state: &AppState| {
            let menu = state
                .slash_menu
                .as_ref()
                .expect("running agent's slash menu");
            menu.items[menu.selected].command.clone()
        };
        assert_eq!(highlight(&visit.state), "/model");
        press(KeyCode::Down, &mut visit.state, &mut textarea, &mut vim);
        assert_eq!(highlight(&visit.state), "/mode");
        press(KeyCode::Up, &mut visit.state, &mut textarea, &mut vim);
        assert_eq!(highlight(&visit.state), "/model");
        press(KeyCode::Tab, &mut visit.state, &mut textarea, &mut vim);
        assert_eq!(textarea_text(&textarea), "/model ");
        assert!(visit.state.slash_menu.is_none());

        textarea = make_textarea(&vim, &theme);
        for ch in "/sta".chars() {
            press(KeyCode::Char(ch), &mut visit.state, &mut textarea, &mut vim);
        }
        assert_eq!(highlight(&visit.state), "/status");
        press(KeyCode::Enter, &mut visit.state, &mut textarea, &mut vim);
        let surface = visit.state.command_surface.take().expect("status surface");
        assert_eq!(
            surface.kind,
            crate::command_surface::SurfaceKind::UsageStatus
        );
        assert_eq!(surface.tab, 1);
        assert!(rx.is_empty());

        for ch in "/sto".chars() {
            press(KeyCode::Char(ch), &mut visit.state, &mut textarea, &mut vim);
        }
        assert_eq!(highlight(&visit.state), "/stop");
        press(KeyCode::Enter, &mut visit.state, &mut textarea, &mut vim);
        let stop = rx
            .try_recv()
            .expect("highlighted /stop emits the stop intent");
        assert!(
            matches!(&stop, UserAction::StopTask { task_id, origin: orca_runtime::surface::StopOrigin::AgentConversation, .. } if *task_id == row.id)
        );
        assert!(rx.is_empty());
        let (actions, source) = crossbeam_channel::unbounded();
        let (events, _received) = crossbeam_channel::unbounded();
        let (mut dispatcher, _commands) = crate::action_dispatcher::TuiActionDispatcher::spawn(
            source,
            events,
            visit.control.clone(),
            8,
            8,
        )
        .unwrap();
        actions.send(stop).unwrap();
        let closed = wait_for_queue(&child, |snapshot| snapshot.closed.is_some());
        assert_eq!(
            closed.closed.unwrap().reason,
            orca_runtime::prompt_queue::QueueCloseReason::Stopped
        );
        dispatcher.shutdown().unwrap();
        held.finish_main();
        drop(visit);
        held.parent.shutdown();
    }
}
