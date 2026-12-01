//! Child presentation and message routing, independent of the main controller.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard};

use crossbeam_channel as mpsc;
use orca_runtime::runtime_host::{
    RuntimeHostHandle, RuntimeThreadHandle, RuntimeThreadState, SteerOperationResult,
};
use orca_runtime::surface::SurfaceOperationId;

use crate::attachment_routing::AttachmentRouting;
use crate::hosted_child::{HostedChildAction, HostedChildFocus, handle_hosted_child_action};
use crate::operation_controller::TuiSurfaceTaskControl;
use crate::protocol::{
    ChildQueueEdit, MessageTarget, SessionAttachmentId, SubmissionTarget, TuiEvent, UserAction,
};
use orca_runtime::prompt_queue::{
    PromptQueueAction, PromptQueueInput, PromptQueueMutationError, PromptQueueSnapshot,
    QueueCloseReason,
};

pub(crate) const FINISHED_AGENT: &str =
    "this agent has finished: return to the main conversation to send a message";
const STALE_MESSAGE: &str = "the conversation is unavailable";

pub(crate) struct MessageRefused {
    pub(crate) action: Box<UserAction>,
    pub(crate) message: String,
    pub(crate) invalid_input: bool,
}

enum AgentDeliveryError {
    Refused(String),
    InvalidInput(String),
}

impl From<String> for AgentDeliveryError {
    fn from(message: String) -> Self {
        Self::Refused(message)
    }
}

/// The main conversation as the controller last held it.
struct MainBinding {
    thread: Option<RuntimeThreadHandle>,
    event_tx: mpsc::Sender<TuiEvent>,
    attachment: SessionAttachmentId,
}

struct Inner {
    main: MainBinding,
    side_active: bool,
    focus: Option<HostedChildFocus>,
    closed: bool,
    queue_watches: Option<QueueWatches>,
}

impl Inner {
    fn accepts_agent_owner(&self, owner: &str) -> bool {
        !self.closed
            && self
                .main
                .thread
                .as_ref()
                .is_none_or(|main| main.thread_id() == owner)
    }
}

// Only the queue receivers remain subscribed when an agent goes off screen.
struct QueueWatches {
    watches: HashMap<String, tokio::task::JoinHandle<()>>,
    cancel: Option<mpsc::Sender<()>>,
    cancelled: mpsc::Receiver<()>,
    runtime: tokio::runtime::Runtime,
}

impl QueueWatches {
    fn new() -> std::io::Result<Self> {
        let (cancel, cancelled) = mpsc::bounded(0);
        Ok(Self {
            watches: HashMap::new(),
            cancel: Some(cancel),
            cancelled,
            runtime: tokio::runtime::Builder::new_multi_thread()
                .worker_threads(1)
                .thread_name("orca-agent-queue-watches")
                .build()?,
        })
    }

    fn watch(
        &mut self,
        thread_id: &str,
        mut queue: tokio::sync::watch::Receiver<PromptQueueSnapshot>,
        task_id: &str,
        label: String,
        event_tx: mpsc::Sender<TuiEvent>,
    ) {
        self.watches.retain(|_, watch| !watch.is_finished());
        self.watches.entry(thread_id.to_owned()).or_insert_with(|| {
            let task_id = task_id.to_owned();
            let cancelled = self.cancelled.clone();
            self.runtime.spawn(async move {
                let entries = {
                    let Ok(snapshot) = queue.wait_for(|snapshot| snapshot.closed.is_some()).await
                    else {
                        return;
                    };
                    if snapshot.items.is_empty()
                        || snapshot
                            .closed
                            .as_ref()
                            .is_some_and(|close| close.reason == QueueCloseReason::Finished)
                    {
                        return;
                    }
                    snapshot.items.clone()
                };
                let event = TuiEvent::QueuedMessagesReturned {
                    task_id,
                    label,
                    entries,
                };
                mpsc::select! {
                    send(event_tx, event) -> _ => {},
                    recv(cancelled) -> _ => {},
                }
            })
        });
    }
}

impl Drop for QueueWatches {
    fn drop(&mut self) {
        // Free a watcher backpressured by a full renderer mailbox before
        // the runtime joins its worker.
        drop(self.cancel.take());
        for watch in self.watches.values() {
            watch.abort();
        }
    }
}

#[derive(Clone)]
pub(crate) struct HostedView {
    inner: Arc<Mutex<Inner>>,
    host: RuntimeHostHandle,
    root_event_tx: mpsc::Sender<TuiEvent>,
    routing: Arc<Mutex<AttachmentRouting>>,
}

impl std::fmt::Debug for HostedView {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HostedView").finish_non_exhaustive()
    }
}

impl HostedView {
    pub(crate) fn new(
        host: RuntimeHostHandle,
        root_event_tx: mpsc::Sender<TuiEvent>,
        routing: Arc<Mutex<AttachmentRouting>>,
        event_tx: mpsc::Sender<TuiEvent>,
        attachment: SessionAttachmentId,
    ) -> Self {
        Self {
            inner: Arc::new(Mutex::new(Inner {
                main: MainBinding {
                    thread: None,
                    event_tx,
                    attachment,
                },
                side_active: false,
                focus: None,
                closed: false,
                queue_watches: None,
            })),
            host,
            root_event_tx,
            routing,
        }
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Shows a child's conversation, or the main one again, on the calling
    /// thread. It changes what is on screen and nothing the controller
    /// holds.
    pub(crate) fn handle(&self, action: HostedChildAction, control: &TuiSurfaceTaskControl) {
        let mut guard = self.lock();
        let inner = &mut *guard;
        if inner.closed {
            return;
        }
        // Where the action starts from: the child in view, or else the main
        // conversation the controller recorded.
        let (mut thread, mut event_tx, mut attachment) = match inner.focus.as_ref() {
            Some(focus) => (
                focus.interactive.as_ref().map(|(child, _)| child.clone()),
                focus.child_event_tx.clone(),
                focus.child_attachment,
            ),
            None => (
                // The main conversation as the controller last recorded it.
                // Only a turn that started the very first thread has not let
                // the controller record it, and then the control's bound
                // thread is that one.
                inner
                    .main
                    .thread
                    .clone()
                    .or_else(|| control.runtime_thread()),
                inner.main.event_tx.clone(),
                inner.main.attachment,
            ),
        };
        if matches!(action, HostedChildAction::Focus { .. }) {
            // Direct settings stay unavailable throughout the change; the
            // end of this function sets them to what is then on screen.
            control.restrict_hosted_settings(true);
            if inner.focus.is_some() {
                handle_hosted_child_action(
                    HostedChildAction::Return,
                    &mut thread,
                    &mut inner.focus,
                    inner.side_active,
                    &self.host,
                    &self.root_event_tx,
                    &mut event_tx,
                    &mut attachment,
                    &self.routing,
                    control,
                );
            }
        }
        handle_hosted_child_action(
            action,
            &mut thread,
            &mut inner.focus,
            inner.side_active,
            &self.host,
            &self.root_event_tx,
            &mut event_tx,
            &mut attachment,
            &self.routing,
            control,
        );
        // Settings are restricted exactly while a side conversation or a
        // child is on screen: a focus that was refused restricts nothing.
        control.restrict_hosted_settings(inner.side_active || inner.focus.is_some());
    }

    pub(crate) fn record_controller_binding(
        &self,
        thread: Option<&RuntimeThreadHandle>,
        event_tx: &mpsc::Sender<TuiEvent>,
        attachment: SessionAttachmentId,
        side_exists: bool,
    ) {
        let mut inner = self.lock();
        inner.side_active = side_exists;
        if !side_exists {
            inner.main = MainBinding {
                thread: thread.cloned(),
                event_tx: event_tx.clone(),
                attachment,
            };
        }
    }

    pub(crate) fn visible_binding(
        &self,
        thread: Option<RuntimeThreadHandle>,
        event_tx: &mpsc::Sender<TuiEvent>,
        attachment: SessionAttachmentId,
    ) -> (
        Option<RuntimeThreadHandle>,
        mpsc::Sender<TuiEvent>,
        SessionAttachmentId,
    ) {
        let inner = self.lock();
        if let Some(focus) = inner.focus.as_ref() {
            (
                focus.interactive.as_ref().map(|(child, _)| child.clone()),
                focus.child_event_tx.clone(),
                focus.child_attachment,
            )
        } else {
            (thread, event_tx.clone(), attachment)
        }
    }

    fn agent_runtime(
        &self,
        target: &SubmissionTarget,
    ) -> Result<(RuntimeThreadHandle, String), String> {
        let MessageTarget::Agent {
            owner,
            task_id,
            thread,
        } = &target.destination
        else {
            return Err(FINISHED_AGENT.to_owned());
        };
        let parent = self
            .host
            .resolve_live_thread(owner)
            .map_err(|_| STALE_MESSAGE.to_owned())?;
        let label = crate::hosted_child::validate_message_binding(&parent, task_id, thread)?;
        let child = self
            .host
            .resolve_live_thread(thread)
            .map_err(|_| FINISHED_AGENT.to_owned())?;
        if child.parent_thread_id() != Some(parent.thread_id()) {
            return Err(STALE_MESSAGE.to_owned());
        }
        Ok((child, label))
    }

    pub(crate) fn conversation_stop_parent(
        &self,
        target: &SubmissionTarget,
        task_id: &str,
    ) -> Result<RuntimeThreadHandle, String> {
        let parent = {
            let inner = self.lock();
            let focus = inner
                .focus
                .as_ref()
                .filter(|focus| {
                    !inner.closed && !inner.side_active && focus.accepts_stop(target, task_id)
                })
                .ok_or_else(|| STALE_MESSAGE.to_owned())?;
            focus.parent_thread.clone()
        };
        let MessageTarget::Agent { thread, .. } = &target.destination else {
            return Err(STALE_MESSAGE.to_owned());
        };
        crate::hosted_child::validate_message_binding(&parent, task_id, thread)?;
        self.host
            .resolve_live_thread(thread)
            .map_err(|_| FINISHED_AGENT.to_owned())?;
        Ok(parent)
    }

    pub(crate) fn agent_mcp_servers(
        &self,
        target: &SubmissionTarget,
    ) -> Option<crate::prestart_mcp::McpServers> {
        self.agent_runtime(target)
            .ok()
            .map(|(thread, _)| crate::prestart_mcp::McpServers::Thread(Box::new(thread)))
    }

    pub(crate) fn controller_accepts(
        target: &SubmissionTarget,
        thread: Option<&RuntimeThreadHandle>,
        attachment: Option<SessionAttachmentId>,
        side_on_screen: bool,
    ) -> bool {
        match &target.destination {
            MessageTarget::Main => {
                !side_on_screen
                    && (target.attachment.is_none() || target.attachment == attachment)
                    && target
                        .main_thread
                        .as_deref()
                        .is_none_or(|id| thread.is_some_and(|thread| thread.thread_id() == id))
            }
            MessageTarget::Side { thread: id } => {
                side_on_screen
                    && target.attachment == attachment
                    && thread.is_some_and(|thread| thread.thread_id() == id)
            }
            MessageTarget::Agent { .. } | MessageTarget::ReadOnly => false,
        }
    }

    pub(crate) fn accepts_dispatch(
        &self,
        target: &SubmissionTarget,
        control: &TuiSurfaceTaskControl,
    ) -> bool {
        let inner = self.lock();
        let attachment = if inner.side_active {
            self.routing
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .active_attachment()
        } else {
            Some(inner.main.attachment)
        };
        let thread = control
            .runtime_thread()
            .or_else(|| inner.main.thread.clone());
        // A parked side still restricts commands and child focus. The active
        // attachment tells us whether it is the one taking input.
        let side_on_screen = inner.side_active && attachment != Some(inner.main.attachment);
        Self::controller_accepts(target, thread.as_ref(), attachment, side_on_screen)
    }

    pub(crate) fn send_to_agent(
        &self,
        target: &SubmissionTarget,
        action: UserAction,
    ) -> Result<(), MessageRefused> {
        self.deliver_agent_input(target, &action).map_err(|error| {
            let (message, invalid_input) = match error {
                AgentDeliveryError::Refused(message) => (message, false),
                AgentDeliveryError::InvalidInput(message) => (message, true),
            };
            MessageRefused {
                action: Box::new(action),
                message,
                invalid_input,
            }
        })
    }

    fn deliver_agent_input(
        &self,
        target: &SubmissionTarget,
        action: &UserAction,
    ) -> Result<(), AgentDeliveryError> {
        if matches!(target.destination, MessageTarget::ReadOnly) {
            return Err(FINISHED_AGENT.to_owned().into());
        }
        let MessageTarget::Agent { owner, task_id, .. } = &target.destination else {
            return Err(STALE_MESSAGE.to_owned().into());
        };
        if !self.lock().accepts_agent_owner(owner) {
            return Err(STALE_MESSAGE.to_owned().into());
        }
        let (thread, label) = self.agent_runtime(target)?;
        if let UserAction::PromptQueueControl(action, _) = action {
            if !self.lock().accepts_agent_owner(owner) {
                return Err(STALE_MESSAGE.to_owned().into());
            }
            let deleted_id = match action {
                PromptQueueAction::Delete { id, .. } => Some(id.clone()),
                _ => None,
            };
            let result = crate::queued_input::settled_queue_action(
                action,
                thread.prompt_queue(action.clone()),
            );
            let (snapshot, edit) = match result {
                Ok(snapshot) => (snapshot, deleted_id.map(ChildQueueEdit::Deleted)),
                Err(error) => {
                    if let (PromptQueueMutationError::RevisionConflict { current }, Some(id)) =
                        (&error, deleted_id)
                    {
                        (
                            current.clone(),
                            Some(ChildQueueEdit::RevisionConflict {
                                id,
                                message: error.to_string(),
                            }),
                        )
                    } else {
                        return Err(agent_queue_error(error));
                    }
                }
            };
            if let Some(attachment) = target.attachment {
                let _ = crate::attachment_routing::send_attached_event(
                    &self.root_event_tx,
                    attachment,
                    TuiEvent::ChildQueueUpdated {
                        thread_id: thread.thread_id().to_owned(),
                        attachment,
                        snapshot,
                        edit,
                    },
                );
            }
            return Ok(());
        }
        let input = match action {
            UserAction::Submit(prompt, _) => PromptQueueInput::text(prompt.clone()),
            UserAction::SubmitWithMentions {
                prompt,
                bindings,
                images,
                ..
            }
            | UserAction::QueuePrompt {
                prompt,
                bindings,
                images,
                ..
            }
            | UserAction::SubmitNow {
                prompt,
                bindings,
                images,
                ..
            }
            | UserAction::SubmitQueued {
                prompt,
                bindings,
                images,
                ..
            } => PromptQueueInput {
                text: prompt.clone(),
                mention_bindings: bindings.clone(),
                images: crate::composer_images::ComposerImageState::image_inputs(images),
            },
            _ => return Err(STALE_MESSAGE.to_owned().into()),
        };
        let urgent = matches!(action, UserAction::SubmitNow { .. });
        {
            // Resolution may have waited on the runtimes. Recheck the stamp
            // and prepare the watcher before an input can be accepted.
            let mut inner = self.lock();
            if !inner.accepts_agent_owner(owner) {
                return Err(STALE_MESSAGE.to_owned().into());
            }
            let _ = match &mut inner.queue_watches {
                Some(watches) => watches,
                slot => slot.insert(QueueWatches::new().map_err(|error| error.to_string())?),
            };
        }
        let steered = urgent
            && input.mention_bindings.is_empty()
            && input.images.is_empty()
            && target.operation.as_ref().is_some_and(|operation| {
                steer_displayed_operation(&thread, operation, &input.text)
            });
        if !steered {
            #[cfg(test)]
            tests::before_agent_add();
            let queued = thread
                .prompt_queue(PromptQueueAction::Add { input })
                .map_err(agent_queue_error)?;
            if urgent
                && let Some(ordered_ids) = crate::operation_controller::newest_first_order(&queued)
            {
                let _ = thread.prompt_queue(PromptQueueAction::Reorder {
                    expected_revision: queued.revision,
                    ordered_ids,
                });
            }
        }
        let queue = thread.subscribe_prompt_queue();
        let thread_id = thread.thread_id();
        let mut inner = self.lock();
        // The actor accepted the input even if the view closed or main changed
        // while it was answering.
        if inner.accepts_agent_owner(owner)
            && let Some(watches) = &mut inner.queue_watches
        {
            watches.watch(thread_id, queue, task_id, label, self.root_event_tx.clone());
        }
        Ok(())
    }

    pub(crate) fn has_focus(&self) -> bool {
        self.lock().focus.is_some()
    }

    /// The main conversation, retained when the controller switches to another thread.
    pub(crate) fn main_runtime(
        &self,
        control: &TuiSurfaceTaskControl,
    ) -> Option<RuntimeThreadHandle> {
        let inner = self.lock();
        if let Some(focus) = &inner.focus {
            return Some(focus.parent_thread.clone());
        }
        if inner.side_active {
            return inner.main.thread.clone();
        }
        inner
            .main
            .thread
            .clone()
            .or_else(|| control.runtime_thread())
    }

    pub(crate) fn main_sender(&self) -> mpsc::Sender<TuiEvent> {
        let inner = self.lock();
        inner.focus.as_ref().map_or_else(
            || inner.main.event_tx.clone(),
            |focus| focus.parent_event_tx.clone(),
        )
    }

    pub(crate) fn focused_sender(&self) -> Option<mpsc::Sender<TuiEvent>> {
        self.lock()
            .focus
            .as_ref()
            .map(|focus| focus.child_event_tx.clone())
    }

    pub(crate) fn command_refusal(
        &self,
        action: &crate::protocol::UserAction,
    ) -> Option<&'static str> {
        let inner = self.lock();
        crate::hosted_controller::restricted_command(
            action,
            inner.side_active && inner.focus.is_none(),
            inner.focus.is_some(),
        )
    }

    /// Puts a child on screen without going through a focus action.
    #[cfg(test)]
    pub(crate) fn show_child_for_test(&self, focus: HostedChildFocus) {
        self.lock().focus = Some(focus);
    }

    /// Ends the view as the controller ends: nothing can be shown through
    /// it afterwards, and the child still on screen is handed back to be
    /// shut down.
    pub(crate) fn close(&self) -> Option<HostedChildFocus> {
        let (focus, watches) = {
            let mut inner = self.lock();
            inner.closed = true;
            (inner.focus.take(), inner.queue_watches.take())
        };
        drop(watches);
        focus
    }

    /// The controller replaced its main thread in the middle of an action
    /// (a session installed, then a turn run on it): a focus made during
    /// that turn must start from the new thread.
    pub(crate) fn note_main_thread(&self, thread: &RuntimeThreadHandle) {
        let watches = {
            let mut inner = self.lock();
            let watches = if inner
                .main
                .thread
                .as_ref()
                .is_some_and(|main| main.thread_id() != thread.thread_id())
            {
                inner.queue_watches.take()
            } else {
                None
            };
            inner.main.thread = Some(thread.clone());
            watches
        };
        drop(watches);
    }

    /// Said by the controller before it starts or switches to a side
    /// conversation, so that no child is focused meanwhile. The controller
    /// records the truth again as it next records its binding.
    pub(crate) fn set_side_active(&self, active: bool) {
        self.lock().side_active = active;
    }

    pub(crate) fn side_active(&self) -> bool {
        self.lock().side_active
    }
}

fn steer_displayed_operation(
    thread: &RuntimeThreadHandle,
    expected: &SurfaceOperationId,
    prompt: &str,
) -> bool {
    let actions = crate::surface_actions::TuiSurfaceActions::new(thread.typed_surface());
    let matches_operation = || {
        actions.read_snapshot().is_ok_and(|snapshot| {
            snapshot.foreground_operation.is_some_and(|operation| {
                operation.terminal.is_none() && &operation.operation_id == expected
            })
        })
    };
    // The surface and actor reads are separate. Check the displayed operation
    // on both sides of the actor lookup before using its generation's ID.
    if !matches_operation() {
        return false;
    }
    let Ok(RuntimeThreadState::Running { generation, .. }) = thread.state() else {
        return false;
    };
    matches_operation()
        && matches!(
            thread.steer_operation(generation.operation_id(), prompt),
            Ok(SteerOperationResult::Accepted { .. })
        )
}

fn agent_queue_error(error: PromptQueueMutationError) -> AgentDeliveryError {
    match error {
        PromptQueueMutationError::AgentFinished { .. } => FINISHED_AGENT.to_owned().into(),
        PromptQueueMutationError::RuntimeUnavailable => {
            format!("runtime prompt queue failed: {error:?}").into()
        }
        _ => AgentDeliveryError::InvalidInput(format!("runtime prompt queue failed: {error:?}")),
    }
}

#[cfg(test)]
mod tests {
    use super::HostedView;
    use super::mpsc;
    use crate::protocol::SessionAttachmentId;
    use crate::protocol::{MessageTarget, SubmissionTarget, UserAction};

    thread_local! {
        static BEFORE_AGENT_ADD: std::cell::Cell<Option<mpsc::Sender<()>>> = const { std::cell::Cell::new(None) };
    }

    pub(super) fn before_agent_add() {
        if let Some(entered) = BEFORE_AGENT_ADD.take() {
            entered.send(()).unwrap();
        }
    }

    #[test]
    fn the_view_remains_available_while_an_agent_queue_add_waits() {
        use std::time::Duration;

        crate::hosted_child::tests::with_bound_agent(|control, target, child| {
            let view = control.view().unwrap();
            let queue = child.subscribe_prompt_queue();
            let (entered_tx, entered_rx) = mpsc::bounded(1);
            let (view_tx, view_rx) = mpsc::bounded(1);
            let timeout = Duration::from_secs(5);
            let (view_while_pending, delivery) = std::thread::scope(|scope| {
                // The actor must publish the new revision before answering Add.
                // A borrowed watch snapshot holds that publication until dropped.
                let held_snapshot = queue.borrow();
                let sender = view.clone();
                let delivery = scope.spawn(move || {
                    BEFORE_AGENT_ADD.set(Some(entered_tx));
                    let action = UserAction::Submit("accepted draft".into(), target.clone());
                    sender.send_to_agent(&target, action)
                });
                entered_rx.recv_timeout(timeout).expect("send reached Add");
                let reader = view.clone();
                scope.spawn(move || {
                    let focused = reader.has_focus();
                    view_tx.send((focused, reader.close())).unwrap();
                });
                let view_while_pending = view_rx.recv_timeout(timeout);
                drop(held_snapshot);
                (view_while_pending, delivery.join().unwrap())
            });

            let (focused, closed_focus) = view_while_pending.expect("view locked during Add");
            assert!(focused);
            assert!(closed_focus.is_some());
            delivery.unwrap_or_else(|refused| panic!("{}", refused.message));
            assert_eq!(queue.borrow().items[0].input.text, "accepted draft");
            assert!(view.lock().queue_watches.is_none());
        });
    }

    fn id(value: u64) -> SessionAttachmentId {
        SessionAttachmentId::new(value)
    }

    #[test]
    fn only_the_stamped_controller_attachment_accepts_a_main_message() {
        let mut target = SubmissionTarget {
            attachment: Some(id(1)),
            ..Default::default()
        };
        assert!(HostedView::controller_accepts(
            &target,
            None,
            Some(id(1)),
            false
        ));
        assert!(!HostedView::controller_accepts(
            &target,
            None,
            Some(id(2)),
            false
        ));
        target.destination = MessageTarget::ReadOnly;
        assert!(!HostedView::controller_accepts(
            &target,
            None,
            Some(id(1)),
            false
        ));
    }

    fn view_for_test() -> (
        super::HostedView,
        crate::operation_controller::TuiSurfaceTaskControl,
        crossbeam_channel::Receiver<crate::protocol::TuiEvent>,
        orca_runtime::runtime_host::RuntimeHost,
    ) {
        let control = crate::operation_controller::TuiSurfaceTaskControl::isolated_for_test();
        let host = orca_runtime::runtime_host::RuntimeHost::start_with_background_capacity(1)
            .expect("runtime host");
        let (event_tx, event_rx) = crossbeam_channel::unbounded();
        let attachment = id(1);
        let view = super::HostedView::new(
            host.handle(),
            event_tx.clone(),
            std::sync::Arc::new(std::sync::Mutex::new(
                crate::attachment_routing::AttachmentRouting::new(attachment),
            )),
            event_tx,
            attachment,
        );
        (view, control, event_rx, host)
    }

    fn focus_action() -> crate::hosted_child::HostedChildAction {
        crate::hosted_child::HostedChildAction::Focus {
            task_id: "child".to_string(),
            expected_revision: 1,
        }
    }

    #[test]
    fn term_on_a_side_interrupts_its_turn_and_the_hidden_queued_main() {
        use orca_runtime::{
            prompt_queue::{PromptQueueAction, PromptQueueInput},
            surface::{CancelReason, OperationTerminal},
        };
        let home = crate::test_support::isolate_orca_home();
        let mut config = crate::test_support::test_run_config();
        config.cwd = Some(home.path().into());
        config.history_mode = orca_core::config::HistoryMode::Record;
        let (view, control, _, host) = view_for_test();
        control.bind_view(view.clone());
        let main = host.start_thread(config.clone(), "main").unwrap();
        config.history_mode = orca_core::config::HistoryMode::Disabled;
        let side = host
            .handle()
            .start_side_thread(&main, config, "side")
            .unwrap();
        let (sender, _events) = crossbeam_channel::unbounded();
        let attachment = id(1);
        view.record_controller_binding(Some(&main), &sender, attachment, false);
        let start = |runtime: &orca_runtime::runtime_host::RuntimeThreadHandle, sender: &_| {
            crate::hosted_session::announce_runtime_ready(runtime, sender, &control);
            runtime
                .prompt_queue(PromptQueueAction::Add {
                    input: PromptQueueInput::text("mock_stream_delay_ms 30000"),
                })
                .unwrap();
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            loop {
                let snapshot =
                    crate::surface_client::read_snapshot(&runtime.typed_surface()).unwrap();
                if !snapshot.assistant_streams.is_empty() {
                    break snapshot.foreground_operation.unwrap().operation_id;
                }
                assert!(std::time::Instant::now() < deadline, "turn never streamed");
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
        };
        let main_op = start(&main, &sender);
        view.set_side_active(true);
        view.record_controller_binding(Some(&side), &sender, attachment, true);
        let side_op = start(&side, &sender);
        let (actions, keys) = crossbeam_channel::unbounded();
        let mut state = crate::types::AppState::new(
            actions.clone(),
            "test".into(),
            "mock".into(),
            "/tmp".into(),
        );
        state.update(crate::protocol::TuiEvent::SideConversationChanged {
            active: true,
            available: true,
            parent_thread_id: main.thread_id().into(),
            parent_title: "main".into(),
            parent_status: crate::types::SideParentStatus::Running,
        });
        state.set_status(crate::types::AppStatus::Running);
        let start = std::time::Instant::now();
        assert_eq!(
            crate::global_actions::quit_on_termination_signal(
                orca_runtime::termination_signals::TerminationSignal::Terminate,
                &mut state,
                &actions
            ),
            143
        );
        for action in keys.try_iter() {
            match action {
                crate::protocol::UserAction::Interrupt => {
                    control.interrupt_current().unwrap();
                }
                crate::protocol::UserAction::Cancel => control.shutdown(),
                other => panic!("{other:?}"),
            }
        }
        assert!(start.elapsed() < std::time::Duration::from_secs(5));
        for (thread, op) in [(&main, main_op), (&side, side_op)] {
            let snapshot = crate::surface_client::read_snapshot(&thread.typed_surface()).unwrap();
            let end = snapshot
                .operation_history
                .into_iter()
                .chain(snapshot.foreground_operation)
                .find(|candidate| candidate.operation_id == op)
                .unwrap()
                .terminal;
            assert!(
                matches!(end,Some(record) if record.terminal==OperationTerminal::Cancelled{reason:CancelReason::User}),
                "{} did not cancel before teardown",
                thread.thread_id()
            );
        }
        control.unbind_view();
        host.shutdown().unwrap();
    }

    #[test]
    fn main_runtime_stays_main_in_a_side_conversation() {
        let home = crate::test_support::isolate_orca_home();
        let mut config = crate::test_support::test_run_config();
        config.cwd = Some(home.path().into());
        let (view, control, _, host) = view_for_test();
        control.bind_view(view.clone());
        let main = host.start_thread(config.clone(), "main").unwrap();
        let side = host
            .handle()
            .start_side_thread(&main, config, "side")
            .unwrap();
        let (sender, _events) = crossbeam_channel::unbounded();
        let attachment = id(1);
        view.record_controller_binding(Some(&main), &sender, attachment, false);
        view.set_side_active(true);
        let _ = control.bind_prompt_queue_runtime(side.clone(), &sender);
        view.record_controller_binding(Some(&side), &sender, attachment, true);
        assert_eq!(
            control.runtime_thread().unwrap().thread_id(),
            side.thread_id()
        );
        assert_eq!(
            control.main_runtime().unwrap().thread_id(),
            main.thread_id()
        );
        assert!(
            matches!(control.mcp_servers(),Some(crate::prestart_mcp::McpServers::Thread(owner)) if owner.thread_id()==side.thread_id())
        );
    }

    #[test]
    fn a_focus_is_refused_while_a_side_conversation_is_starting() {
        let (view, control, events, _host) = view_for_test();
        view.set_side_active(true);
        view.handle(focus_action(), &control);
        match events.recv_timeout(std::time::Duration::from_secs(5)) {
            Ok(crate::protocol::TuiEvent::OperationRejected(message)) => assert_eq!(
                message,
                "live child focus is unavailable in a side conversation"
            ),
            other => panic!("expected a rejection, got {other:?}"),
        }
        assert!(!view.has_focus());
    }

    #[test]
    fn a_closed_view_shows_nothing() {
        let (view, control, events, _host) = view_for_test();
        view.handle(focus_action(), &control);
        match events.recv_timeout(std::time::Duration::from_secs(5)) {
            Ok(crate::protocol::TuiEvent::OperationRejected(message)) => {
                assert_eq!(
                    message,
                    "focus a main conversation before selecting a child"
                )
            }
            other => panic!("expected a rejection, got {other:?}"),
        }
        assert!(view.close().is_none());
        view.handle(focus_action(), &control);
        assert!(
            events
                .recv_timeout(std::time::Duration::from_millis(200))
                .is_err(),
            "a closed view emits nothing"
        );
    }

    #[test]
    fn what_the_controller_says_at_a_pass_replaces_what_was_said_ahead_of_a_check() {
        let (view, control, _unused, _host) = view_for_test();
        view.set_side_active(true);
        let (event_tx, events) = crossbeam_channel::unbounded();
        view.record_controller_binding(None, &event_tx, id(1), false);
        assert!(!view.side_active());
        view.handle(focus_action(), &control);
        match events.recv_timeout(std::time::Duration::from_secs(5)) {
            Ok(crate::protocol::TuiEvent::OperationRejected(message)) => {
                assert_eq!(
                    message,
                    "focus a main conversation before selecting a child"
                )
            }
            other => panic!("expected a rejection, got {other:?}"),
        }
    }
}
