//! Hosted Side lifecycle ownership: start/toggle/close transactions, attached
//! parent state, active config selection, sender rotation, and child-before-
//! parent shutdown.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use crossbeam_channel as mpsc;

use crate::attachment_routing::{AttachmentRouting, spawn_attached_event_sender_with_routing};
use crate::bridge;
use crate::hosted_session::{
    HistoryTarget, announce_runtime_ready, project_hosted_thread_attached,
    read_hosted_projection_batch,
};
use crate::hosted_session_lifecycle::{preflight_started_session, reap_hosted_thread};
use crate::hosted_submission::handle_hosted_submitted_turn;
use crate::operation_controller::TuiSurfaceTaskControl;
use crate::protocol::SessionAttachmentId;
use crate::protocol::TuiEvent;
use crate::submitted_turn::SubmittedTurn;
use crate::surface_actions::TuiSurfaceActions;
use crate::types::SideParentStatus;
use orca_core::approval_types::ApprovalMode;
use orca_core::config::{HistoryMode, RunConfig};
use orca_runtime::history;
use orca_runtime::runtime_host::{RuntimeHostHandle, RuntimeThreadHandle, RuntimeThreadState};

pub(crate) struct HostedSideParent {
    pub(crate) thread: RuntimeThreadHandle,
    pub(crate) event_tx: mpsc::Sender<TuiEvent>,
    pub(crate) attachment: SessionAttachmentId,
    pub(crate) side_thread: RuntimeThreadHandle,
    pub(crate) side_event_tx: mpsc::Sender<TuiEvent>,
    pub(crate) side_attachment: SessionAttachmentId,
    pub(crate) side_config: Arc<Mutex<RunConfig>>,
    pub(crate) parent_title: String,
}

pub(crate) fn shutdown_attached_side_on_controller_exit(side: HostedSideParent) {
    // The controller owns both actors while the attached child exists.
    // Always settle/join the child first, even when it is the visible
    // projection, then release the parent. No actor may be left behind on
    // TUI exit or allowed to publish late events.
    let _ = side
        .side_thread
        .shutdown_with_timeout(Duration::from_secs(5));
    let _ = side.thread.shutdown_with_timeout(Duration::from_secs(5));
}

pub(crate) fn side_parent_status_for_runtime_thread(
    thread: &RuntimeThreadHandle,
) -> SideParentStatus {
    match thread.state() {
        Ok(RuntimeThreadState::Running { .. }) => SideParentStatus::Running,
        Ok(RuntimeThreadState::Idle) => SideParentStatus::Idle,
        Ok(RuntimeThreadState::Unavailable) | Err(_) => SideParentStatus::Closed,
    }
}

pub(crate) fn hosted_config_for_active(
    side_parent: Option<&HostedSideParent>,
    thread: Option<&RuntimeThreadHandle>,
    main_config: &Arc<Mutex<RunConfig>>,
) -> Arc<Mutex<RunConfig>> {
    if let (Some(side), Some(active)) = (side_parent, thread)
        && active.thread_id() == side.side_thread.thread_id()
    {
        return side.side_config.clone();
    }
    main_config.clone()
}

pub(crate) fn rotate_side_event_sender(
    root_event_tx: &mpsc::Sender<TuiEvent>,
    attachment: &mut SessionAttachmentId,
    routing: &Arc<Mutex<AttachmentRouting>>,
) -> mpsc::Sender<TuiEvent> {
    AttachmentRouting::retire_attachment(routing, *attachment);
    *attachment = AttachmentRouting::allocate_next(routing);
    spawn_attached_event_sender_with_routing(
        root_event_tx.clone(),
        *attachment,
        Some(routing.clone()),
    )
}

pub(crate) enum HostedSideAction {
    Start { prompt: Option<String> },
    Toggle,
    Close,
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn handle_hosted_side_action(
    action: HostedSideAction,
    thread: &mut Option<RuntimeThreadHandle>,
    side_parent: &mut Option<HostedSideParent>,
    host: &RuntimeHostHandle,
    config: &Arc<Mutex<RunConfig>>,
    preloaded: &Arc<Mutex<Option<history::SessionTranscript>>>,
    root_event_tx: &mpsc::Sender<TuiEvent>,
    event_tx: &mut mpsc::Sender<TuiEvent>,
    session_attachment: &mut SessionAttachmentId,
    attachment_routing: &Arc<Mutex<AttachmentRouting>>,
    control: &TuiSurfaceTaskControl,
    pending_workflow_notifications: &bridge::PendingWorkflowNotifications,
) {
    match action {
        HostedSideAction::Start { prompt } => {
            if side_parent.is_some() {
                let _ = event_tx.send(TuiEvent::OperationRejected(
                    "a side conversation is already open".to_string(),
                ));
                return;
            }
            let Some(parent) = thread.take() else {
                let _ = event_tx.send(TuiEvent::OperationRejected(
                    "start the main conversation before opening a side conversation".to_string(),
                ));
                return;
            };
            let parent_state = parent.state().unwrap_or(RuntimeThreadState::Unavailable);
            let parent_status = match parent_state {
                RuntimeThreadState::Running { .. } => SideParentStatus::Running,
                RuntimeThreadState::Idle => SideParentStatus::Idle,
                RuntimeThreadState::Unavailable => SideParentStatus::Closed,
            };
            let parent_title = TuiSurfaceActions::new(parent.typed_surface())
                .read_snapshot()
                .map(|snapshot| snapshot.thread.title.as_str().to_string())
                .unwrap_or_else(|_| "main".to_string());
            let mut side_config =
                crate::hosted_session_lifecycle::config_for_attachment(config, control);
            side_config.history_mode = HistoryMode::Disabled;
            side_config.auto_memory = false;
            side_config.approval_mode = ApprovalMode::Plan;
            let started =
                match host.start_side_thread(&parent, side_config.clone(), "Side conversation") {
                    Ok(started) => started,
                    Err(error) => {
                        *thread = Some(parent);
                        let _ = event_tx.send(TuiEvent::OperationRejected(format!(
                            "failed to start side conversation: {error}"
                        )));
                        return;
                    }
                };
            let (started, side_projection) =
                match preflight_started_session(started, "start side conversation") {
                    Ok(result) => result,
                    Err(error) => {
                        *thread = Some(parent);
                        let _ = event_tx.send(TuiEvent::OperationRejected(error));
                        return;
                    }
                };
            let conversation = match read_hosted_projection_batch(&started, HistoryTarget::Side) {
                Ok((_, conversation)) => conversation,
                Err(error) => {
                    reap_hosted_thread(started);
                    *thread = Some(parent);
                    let _ = event_tx.send(TuiEvent::OperationRejected(format!(
                        "failed to project side conversation: {error}"
                    )));
                    return;
                }
            };
            let parent_event_tx = event_tx.clone();
            if let Some(view) = control.view() {
                view.note_main_thread(&parent);
            }
            let parent_attachment = *session_attachment;
            let side_config = Arc::new(Mutex::new(side_config));
            let side_attachment = AttachmentRouting::allocate_next(attachment_routing);
            let side_event_tx = spawn_attached_event_sender_with_routing(
                root_event_tx.clone(),
                side_attachment,
                Some(attachment_routing.clone()),
            );
            *side_parent = Some(HostedSideParent {
                thread: parent,
                event_tx: parent_event_tx,
                attachment: parent_attachment,
                side_thread: started,
                side_event_tx,
                side_attachment,
                side_config,
                parent_title: parent_title.clone(),
            });
            *thread = Some(
                side_parent
                    .as_ref()
                    .expect("side parent state")
                    .side_thread
                    .clone(),
            );
            *session_attachment = side_parent
                .as_ref()
                .expect("side parent state")
                .side_attachment;
            *event_tx = side_parent
                .as_ref()
                .expect("side parent state")
                .side_event_tx
                .clone();
            AttachmentRouting::switch_attachment(
                attachment_routing,
                root_event_tx,
                *session_attachment,
                Some(parent_attachment),
                false,
            );
            if let Err(error) = project_hosted_thread_attached(
                side_projection,
                conversation,
                Some("Inherited conversation context."),
                *session_attachment,
                root_event_tx,
            ) {
                let _ = event_tx.send(TuiEvent::Error(format!(
                    "failed to project side conversation: {error}"
                )));
                return;
            }
            let _ = event_tx.send(TuiEvent::SideConversationChanged {
                active: true,
                available: true,
                parent_thread_id: side_parent
                    .as_ref()
                    .expect("side parent state")
                    .thread
                    .thread_id()
                    .to_string(),
                parent_title,
                parent_status,
            });
            announce_runtime_ready(thread.as_ref().expect("side thread"), event_tx, control);
            let _ = event_tx.send(TuiEvent::Notice(
                "Side conversation opened. Inherited history is reference-only.".to_string(),
            ));
            if let Some(prompt) = prompt {
                handle_hosted_submitted_turn(
                    SubmittedTurn::user(prompt),
                    &side_parent.as_ref().expect("side parent").side_config,
                    preloaded,
                    thread,
                    event_tx,
                    control,
                    pending_workflow_notifications,
                    host,
                );
            }
        }
        HostedSideAction::Toggle => {
            if let Some(side) = side_parent.as_mut() {
                let side_active = thread
                    .as_ref()
                    .is_some_and(|current| current.thread_id() == side.side_thread.thread_id());
                let target_thread = if side_active {
                    &side.thread
                } else {
                    &side.side_thread
                };
                if side_active {
                    attachment_routing
                        .lock()
                        .unwrap_or_else(|err| err.into_inner())
                        .defer_parent(side.attachment);
                }
                let snapshot =
                    match TuiSurfaceActions::new(target_thread.typed_surface()).read_snapshot() {
                        Ok(snapshot) => snapshot,
                        Err(error) => {
                            if side_active {
                                AttachmentRouting::cancel_deferred_parent_events(
                                    attachment_routing,
                                    root_event_tx,
                                );
                            }
                            let target = if side_active { "main" } else { "side" };
                            let _ = event_tx.send(TuiEvent::SideConversationToggleRejected {
                                message: format!(
                                    "failed to switch to the {target} conversation: {error}"
                                ),
                                ends_operation: true,
                            });
                            return;
                        }
                    };
                *thread = Some(target_thread.clone());
                if side_active {
                    *event_tx = side.event_tx.clone();
                    *session_attachment = side.attachment;
                    AttachmentRouting::switch_attachment_deferred(
                        attachment_routing,
                        root_event_tx,
                        *session_attachment,
                        Some(side.attachment),
                    );
                } else {
                    side.side_event_tx = rotate_side_event_sender(
                        root_event_tx,
                        &mut side.side_attachment,
                        attachment_routing,
                    );
                    *event_tx = side.side_event_tx.clone();
                    *session_attachment = side.side_attachment;
                    AttachmentRouting::switch_attachment(
                        attachment_routing,
                        root_event_tx,
                        *session_attachment,
                        Some(side.attachment),
                        false,
                    );
                }
                let projected = if side_active && snapshot.foreground_operation.is_some() {
                    crate::hosted_child::project_returned_main(
                        target_thread,
                        &snapshot,
                        *session_attachment,
                        root_event_tx,
                        control,
                        attachment_routing,
                    )
                } else {
                    let (target, label) = if side_active {
                        (HistoryTarget::Conversation, None)
                    } else {
                        (HistoryTarget::Side, Some("Inherited conversation context."))
                    };
                    let (projection, conversation) =
                        crate::hosted_session::hosted_projection_batch_from_snapshot(
                            target_thread,
                            &snapshot,
                            target,
                        );
                    project_hosted_thread_attached(
                        projection,
                        conversation,
                        label,
                        *session_attachment,
                        root_event_tx,
                    )
                };
                if let Err(error) = projected {
                    let _ = event_tx.send(TuiEvent::Error(format!(
                        "failed to project switched conversation: {error}"
                    )));
                    return;
                }
                if !side_active
                    && let Err(error) = crate::surface_client::rebind_background_presentations(
                        &target_thread.typed_surface(),
                        control,
                        event_tx.clone(),
                    )
                {
                    let _ = event_tx.send(TuiEvent::OperationRejected(format!(
                        "failed to reattach side background task presentation: {error}"
                    )));
                }
                if side_active {
                    AttachmentRouting::release_deferred_parent_events(
                        attachment_routing,
                        root_event_tx,
                    );
                    let _ = event_tx.send(TuiEvent::SideConversationChanged {
                        active: false,
                        available: true,
                        parent_thread_id: side.thread.thread_id().to_string(),
                        parent_title: side.parent_title.clone(),
                        parent_status: side_parent_status_for_runtime_thread(&side.thread),
                    });
                    announce_runtime_ready(
                        thread.as_ref().expect("parent thread"),
                        event_tx,
                        control,
                    );
                } else {
                    let parent_status = side_parent_status_for_runtime_thread(&side.thread);
                    let _ = event_tx.send(TuiEvent::SideConversationChanged {
                        active: true,
                        available: true,
                        parent_thread_id: side.thread.thread_id().to_string(),
                        parent_title: side.parent_title.clone(),
                        parent_status,
                    });
                    announce_runtime_ready(
                        thread.as_ref().expect("side thread"),
                        event_tx,
                        control,
                    );
                }
            }
        }
        HostedSideAction::Close => {
            if let Some(side) = side_parent.take() {
                let side_active = thread
                    .as_ref()
                    .is_some_and(|current| current.thread_id() == side.side_thread.thread_id());
                let parent_snapshot = if side_active {
                    attachment_routing
                        .lock()
                        .unwrap_or_else(|err| err.into_inner())
                        .defer_parent(side.attachment);
                    match TuiSurfaceActions::new(side.thread.typed_surface()).read_snapshot() {
                        Ok(snapshot) => Some(snapshot),
                        Err(error) => {
                            AttachmentRouting::cancel_deferred_parent_events(
                                attachment_routing,
                                root_event_tx,
                            );
                            let _ = event_tx.send(TuiEvent::OperationRejected(format!(
                                "failed to return to the main conversation: {error}"
                            )));
                            *side_parent = Some(side);
                            return;
                        }
                    }
                } else {
                    None
                };
                let side_thread = side.side_thread;
                if let Err(error) = side_thread.shutdown_with_timeout(Duration::from_secs(5)) {
                    if side_active {
                        AttachmentRouting::cancel_deferred_parent_events(
                            attachment_routing,
                            root_event_tx,
                        );
                    }
                    let _ = event_tx.send(TuiEvent::OperationRejected(format!(
                        "failed to close side conversation: {error}"
                    )));
                    *side_parent = Some(HostedSideParent {
                        side_thread,
                        ..side
                    });
                    return;
                }
                if side_active {
                    *thread = Some(side.thread.clone());
                    *event_tx = side.event_tx.clone();
                    *session_attachment = side.attachment;
                    AttachmentRouting::switch_attachment_deferred(
                        attachment_routing,
                        root_event_tx,
                        *session_attachment,
                        Some(side.attachment),
                    );
                    if let Err(error) = crate::hosted_child::project_returned_main(
                        &side.thread,
                        &parent_snapshot.expect("parent snapshot"),
                        *session_attachment,
                        root_event_tx,
                        control,
                        attachment_routing,
                    ) {
                        let _ = event_tx.send(TuiEvent::Error(format!(
                            "failed to project main conversation: {error}"
                        )));
                    }
                    AttachmentRouting::release_deferred_parent_events(
                        attachment_routing,
                        root_event_tx,
                    );
                } else {
                    *thread = Some(side.thread);
                    AttachmentRouting::switch_attachment(
                        attachment_routing,
                        root_event_tx,
                        *session_attachment,
                        None,
                        false,
                    );
                }
                let _ = event_tx.send(TuiEvent::SideConversationChanged {
                    active: false,
                    available: false,
                    parent_thread_id: String::new(),
                    parent_title: String::new(),
                    parent_status: SideParentStatus::Idle,
                });
                announce_runtime_ready(thread.as_ref().expect("parent thread"), event_tx, control);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use orca_core::config::HistoryMode;

    #[test]
    fn a_rewound_report_stays_gone_after_closing_side() {
        use crate::attachment_routing::accept_attached_tui_event;
        use crate::hosted_runtime::TuiHostedOperationOutcome;
        use crate::hosted_session::load_saved_history_fallback;
        use crate::transcript_state::ChatMessage;
        use orca_core::rewind::RewindMode;
        use orca_runtime::runtime_host::HostedTurnRequest;
        use orca_runtime::schedules::{Outcome, Rule, RunEnd, TaskDraft, TaskMode, Unit};

        let home = crate::test_support::isolate_orca_home();
        let mut config = crate::test_support::test_run_config();
        config.cwd = Some(home.path().to_owned());
        config.history_mode = HistoryMode::Record;
        config.alarms.interactive = true;
        let runtime = orca_runtime::runtime_host::RuntimeHost::start().unwrap();
        let parent = runtime.start_thread(config.clone(), "main").unwrap();
        let control = TuiSurfaceTaskControl::isolated_for_test();
        let (root, events) = mpsc::unbounded();
        let main = SessionAttachmentId::new(1);
        let routing = Arc::new(Mutex::new(AttachmentRouting::new(main)));
        let mut sender =
            spawn_attached_event_sender_with_routing(root.clone(), main, Some(routing.clone()));
        announce_runtime_ready(&parent, &sender, &control);
        let main_stop = control.queue_watcher_stop_for_test().unwrap();
        let actions = TuiSurfaceActions::new(parent.typed_surface());
        let prompt = "A turn to rewind";
        let turn = actions
            .run_turn(
                HostedTurnRequest::new(prompt),
                config.clone(),
                &control,
                &sender,
            )
            .unwrap();
        assert!(matches!(turn, TuiHostedOperationOutcome::Turn { status } if status == "success"));

        let store = parent.schedules().unwrap();
        let draft = TaskDraft {
            name: "Daily report".into(),
            rule: Rule::Every {
                n: 5,
                unit: Unit::Minutes,
            },
            prompt: "Report on the workspace".into(),
            mode: TaskMode::AutoEdit,
            model: None,
            run_limit_secs: None,
            failure_limit: None,
        };
        let task = store
            .commit(store.normalize(None, draft, &chrono::Local).unwrap())
            .unwrap();
        let settle = |body: &str| {
            let run = store.run_now(&task.id, &chrono::Local).unwrap();
            store
                .settle(
                    &run.run_id,
                    RunEnd {
                        outcome: Outcome::Report,
                        reason: None,
                        text: Some(body.into()),
                        ended_at_ms: store.now_ms(),
                        tokens: 0,
                        cost: 0.0,
                        run_session: None,
                    },
                    &chrono::Local,
                )
                .unwrap();
        };
        let mut state = crate::types::AppState::new(
            mpsc::unbounded().0,
            "test".into(),
            "mock".into(),
            home.path().display().to_string(),
        );
        state.active_session_attachment = Some(main);
        state.push_message(ChatMessage::User(prompt.into()));
        let receive_report = |state: &mut crate::types::AppState, body: &str| {
            let deadline = std::time::Instant::now() + Duration::from_secs(10);
            loop {
                let event = events.recv_deadline(deadline).expect(body);
                if let Ok(Some(event)) = accept_attached_tui_event(state, event) {
                    let id = match &event {
                        TuiEvent::Delivery(delivery) if delivery.body.as_deref() == Some(body) => {
                            Some(delivery.id.clone())
                        }
                        _ => None,
                    };
                    state.update(event);
                    if let Some(id) = id {
                        return id;
                    }
                }
            }
        };
        settle("Report before rewind");
        let removed = receive_report(&mut state, "Report before rewind");
        assert!(state.delivery_already_visible(&removed));
        let session_id = parent.session_id().unwrap();
        assert!(
            load_saved_history_fallback(session_id)
                .unwrap()
                .deliveries
                .iter()
                .any(|entry| entry.delivery.id == removed)
        );

        let target = actions.list_rewind_checkpoints().unwrap().pop().unwrap();
        assert_eq!(target.prompt_preview, prompt);
        let rewind = actions
            .rewind_checkpoint(&target.message_id, RewindMode::Conversation, false)
            .unwrap();
        assert!(!rewind.report.dry_run);
        state.update(TuiEvent::RewindCompleted(rewind));
        assert!(!state.delivery_already_visible(&removed));
        assert!(
            load_saved_history_fallback(session_id)
                .unwrap()
                .deliveries
                .is_empty()
        );
        let (_, rebuilt) =
            read_hosted_projection_batch(&parent, HistoryTarget::Conversation).unwrap();
        assert!(
            !rebuilt.messages.iter().any(
                |row| matches!(row, ChatMessage::Delivery(delivery) if delivery.id == removed)
            )
        );
        let feed = parent.subscribe_deliveries().unwrap();
        assert!(feed.borrow().iter().any(|delivery| delivery.id == removed));

        let mut thread = Some(parent.clone());
        let mut side = None;
        let mut attachment = main;
        let config = Arc::new(Mutex::new(config));
        let mut act = |action| {
            handle_hosted_side_action(
                action,
                &mut thread,
                &mut side,
                &runtime.handle(),
                &config,
                &Default::default(),
                &root,
                &mut sender,
                &mut attachment,
                &routing,
                &control,
                &Default::default(),
            );
        };
        act(HostedSideAction::Start { prompt: None });
        assert_ne!(
            control.runtime_thread().unwrap().thread_id(),
            parent.thread_id()
        );
        assert!(main_stop.load(std::sync::atomic::Ordering::Acquire));
        act(HostedSideAction::Close);
        assert!(side.is_none());
        assert_eq!(attachment, main);
        assert_eq!(
            control.runtime_thread().unwrap().thread_id(),
            parent.thread_id()
        );
        let return_stop = control.queue_watcher_stop_for_test().unwrap();
        let stop_changed = !Arc::ptr_eq(&main_stop, &return_stop);
        eprintln!("main watcher stop token changed after side close: {stop_changed}");
        assert!(stop_changed);
        // The watcher feeds rows in order, so this report follows any replay.
        settle("Report after side close");
        let new_report = receive_report(&mut state, "Report after side close");
        assert!(state.delivery_already_visible(&new_report));
        control.shutdown();
        runtime.shutdown().unwrap();
        assert!(
            !state.delivery_already_visible(&removed),
            "rewound report returned after closing side"
        );
    }

    #[test]
    fn side_conversation_reads_saved_mcp_settings_without_editing_main() {
        let home = crate::test_support::isolate_orca_home();
        let mut config = crate::test_support::test_run_config();
        config.cwd = Some(home.path().to_owned());
        config.history_mode = HistoryMode::Record;
        let runtime = orca_runtime::runtime_host::RuntimeHost::start().unwrap();
        let parent = runtime.start_thread(config.clone(), "main").unwrap();
        let mut thread = Some(parent);
        let mut side = None;
        let mut attachment = SessionAttachmentId::new(1);
        let routing = Arc::new(Mutex::new(AttachmentRouting::new(attachment)));
        let (root, _events) = mpsc::unbounded();
        let config = Arc::new(Mutex::new(config));
        let control = TuiSurfaceTaskControl::isolated_for_test()
            .with_user_config_dir(Some(home.path().into()));
        orca_core::config::user_edit::add_user_mcp_server_in(
            home.path(),
            &orca_core::mcp_types::McpServerConfig {
                name: "docs".into(),
                command: Some("docs-mcp".into()),
                disabled: true,
                ..Default::default()
            },
        )
        .unwrap();
        handle_hosted_side_action(
            HostedSideAction::Start { prompt: None },
            &mut thread,
            &mut side,
            &runtime.handle(),
            &config,
            &Default::default(),
            &root,
            &mut root.clone(),
            &mut attachment,
            &routing,
            &control,
            &Default::default(),
        );
        assert_eq!(
            side.unwrap().side_config.lock().unwrap().mcp_servers[0].name,
            "docs"
        );
        assert!(config.lock().unwrap().mcp_servers.is_empty());
        runtime.shutdown().unwrap();
    }

    #[test]
    fn fix6_failed_side_close_read_routes_deferred_events_once() {
        failed_side_return(HostedSideAction::Close, true);
    }

    #[test]
    fn fix6_failed_side_shutdown_routes_deferred_events_once() {
        failed_side_return(HostedSideAction::Close, false);
    }

    #[test]
    fn a_failed_toggle_back_to_main_reports_the_refusal() {
        failed_side_return(HostedSideAction::Toggle, true);
    }

    fn failed_side_return(action: HostedSideAction, fail_read: bool) {
        let home = crate::test_support::isolate_orca_home();
        let mut config = crate::test_support::test_run_config();
        config.cwd = Some(home.path().to_owned());
        config.history_mode = HistoryMode::Record;
        let runtime = orca_runtime::runtime_host::RuntimeHost::start().unwrap();
        let parent = runtime.start_thread(config.clone(), "main").unwrap();
        let main = SessionAttachmentId::new(1);
        let routing = Arc::new(Mutex::new(AttachmentRouting::new(main)));
        let (root, events) = mpsc::unbounded();
        let mut attachment = main;
        let mut sender = root.clone();
        let mut thread = Some(parent.clone());
        let mut side = None;
        let control = TuiSurfaceTaskControl::isolated_for_test();
        let config = Arc::new(Mutex::new(config));
        let act = |action, thread: &mut _, side: &mut _, attachment: &mut _, sender: &mut _| {
            handle_hosted_side_action(
                action,
                thread,
                side,
                &runtime.handle(),
                &config,
                &Default::default(),
                &root,
                sender,
                attachment,
                &routing,
                &control,
                &Default::default(),
            )
        };
        act(
            HostedSideAction::Start { prompt: None },
            &mut thread,
            &mut side,
            &mut attachment,
            &mut sender,
        );
        let visible = attachment;
        let doomed = if fail_read {
            &parent
        } else {
            thread.as_ref().unwrap()
        };
        doomed.shutdown().unwrap();
        let (errors, rejected) = mpsc::unbounded();
        sender = errors;
        let task = serde_json::from_value(serde_json::json!({"id":"deferred dock","type":"subagent","description":"child","status":"running","createdAtMs":1})).unwrap();
        {
            let mut routing = routing.lock().unwrap();
            routing.defer_parent(main);
            routing.route(&root, main, TuiEvent::WorkflowTasksUpdated(vec![task]));
            routing.route(
                &root,
                main,
                TuiEvent::TurnKeptInForeground("deferred keep".into()),
            );
        }
        let toggle = matches!(action, HostedSideAction::Toggle);
        act(action, &mut thread, &mut side, &mut attachment, &mut sender);
        let refusal = rejected.try_recv().unwrap();
        if toggle {
            assert!(
                matches!(refusal, TuiEvent::SideConversationToggleRejected { message, ends_operation: true }
                    if message.starts_with("failed to switch to the main conversation:"))
            );
        } else {
            let expected = if fail_read {
                "failed to return"
            } else {
                "failed to close"
            };
            assert!(
                matches!(refusal, TuiEvent::OperationRejected(reason) if reason.contains(expected))
            );
        }
        assert!(side.is_some());
        assert_eq!(attachment, visible);
        let effects: Vec<_> = events
            .try_iter()
            .filter_map(|event| match event {
                TuiEvent::BackgroundTasksUpdated(rows)
                    if rows.iter().any(|task| task.id == "deferred dock") =>
                {
                    Some("dock")
                }
                TuiEvent::TurnKeptInForeground(text) if text == "deferred keep" => Some("notice"),
                _ => None,
            })
            .collect();
        control.shutdown();
        runtime.shutdown().unwrap();
        assert_eq!(effects, ["dock", "notice"]);
    }

    #[test]
    fn fix5_closing_side_reseeds_mains_stale_owner() {
        let home = crate::test_support::isolate_orca_home();
        let mut config = crate::test_support::test_run_config();
        config.cwd = Some(home.path().to_owned());
        config.history_mode = HistoryMode::Record;
        let runtime = orca_runtime::runtime_host::RuntimeHost::start().unwrap();
        let parent = runtime
            .start_thread(config.clone(), "side-close parent")
            .unwrap();
        let config = Arc::new(Mutex::new(config));
        let mut thread = Some(parent.clone());
        let (root, events) = mpsc::unbounded();
        let mut sender = root.clone();
        let main = SessionAttachmentId::new(1);
        let mut attachment = main;
        let routing = Arc::new(Mutex::new(AttachmentRouting::new(main)));
        let control = TuiSurfaceTaskControl::isolated_for_test();
        let mut side = None;
        let mut action = |action| {
            handle_hosted_side_action(
                action,
                &mut thread,
                &mut side,
                &runtime.handle(),
                &config,
                &Arc::new(Mutex::new(None)),
                &root,
                &mut sender,
                &mut attachment,
                &routing,
                &control,
                &Default::default(),
            )
        };
        action(HostedSideAction::Start { prompt: None });
        let mut cursor = crate::surface_client::read_snapshot(&parent.typed_surface())
            .unwrap()
            .cursor;
        let op = || {
            orca_runtime::surface::SurfaceOperationId::try_from_bytes(
                *uuid::Uuid::now_v7().as_bytes(),
            )
            .unwrap()
        };
        routing.lock().unwrap().route(
            &root,
            main,
            TuiEvent::RuntimeTurnStarted {
                turn_id: "stale".into(),
                wake: None,
            }
            .at_operation_cursor(true, &cursor, &op()),
        );
        assert!(events.try_iter().any(|event| matches!(
            event,
            TuiEvent::SideParentStatusChanged(SideParentStatus::Running)
        )));
        action(HostedSideAction::Close);
        assert!(side.is_none());
        cursor.next_seq = orca_runtime::surface::SequenceNumber::new(cursor.next_seq.get() + 1);
        routing.lock().unwrap().route(
            &root,
            main,
            TuiEvent::SessionCompleted {
                status: "cancelled".into(),
            }
            .at_operation_cursor(true, &cursor, &op()),
        );
        let accepted = events.try_iter().any(|event| matches!(event.into_test_payload(),TuiEvent::SessionCompleted {status} if status=="cancelled"));
        control.shutdown();
        runtime.shutdown().unwrap();
        assert!(accepted, "stale owner survived the side close");
    }

    #[test]
    fn start_without_parent_uses_focused_side_action_owner() {
        let mut run_config = crate::test_support::test_run_config();
        run_config.history_mode = HistoryMode::Record;
        let config = Arc::new(Mutex::new(run_config));
        let preloaded = Arc::new(Mutex::new(None));
        let pending = crate::bridge::PendingWorkflowNotifications::new();
        let control = crate::operation_controller::TuiSurfaceTaskControl::isolated_for_test();
        let (root_event_tx, root_event_rx) = mpsc::unbounded();
        let (attached_event_tx, attached_event_rx) = mpsc::unbounded();
        let mut event_tx = attached_event_tx;
        let mut attachment = SessionAttachmentId::new(1);
        let initial_attachment = attachment;
        let routing = Arc::new(Mutex::new(AttachmentRouting::new(attachment)));
        let runtime = orca_runtime::runtime_host::RuntimeHost::start().expect("runtime host");
        let host = runtime.handle();
        runtime.shutdown().expect("runtime host shutdown");
        let mut thread = None;
        let mut side_parent = None;

        handle_hosted_side_action(
            HostedSideAction::Start {
                prompt: Some("not submitted".to_string()),
            },
            &mut thread,
            &mut side_parent,
            &host,
            &config,
            &preloaded,
            &root_event_tx,
            &mut event_tx,
            &mut attachment,
            &routing,
            &control,
            &pending,
        );

        assert!(matches!(
            attached_event_rx.try_recv(),
            Ok(TuiEvent::OperationRejected(message))
                if message == "start the main conversation before opening a side conversation"
        ));
        assert!(attached_event_rx.try_recv().is_err());
        assert!(root_event_rx.try_recv().is_err());
        assert!(thread.is_none());
        assert!(side_parent.is_none());
        assert_eq!(attachment, initial_attachment);
        assert!(matches!(
            config.lock().expect("config").history_mode,
            HistoryMode::Record
        ));
        assert!(preloaded.lock().expect("preloaded state").is_none());
    }
}
