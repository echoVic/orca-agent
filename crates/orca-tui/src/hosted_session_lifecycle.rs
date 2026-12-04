//! Hosted session start, replacement, Goal recovery, preflight, and reaping ownership.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use crossbeam_channel as mpsc;
use orca_core::config::{HistoryMode, RunConfig};
use orca_runtime::history;
use orca_runtime::runtime_host::{
    HostedOperationKind, RuntimeHostHandle, RuntimeThreadHandle, RuntimeThreadStartRequest,
    ScheduleControl,
};
use orca_runtime::surface::RuntimeSurfaceHostHandle;

use crate::attachment_routing::{AttachmentRouting, rotate_attached_event_sender};
use crate::background_tasks::notify_recovered_background_approvals_for_tui;
use crate::bridge;
use crate::exit_policy::{leaving_alarm_pause_notice, pending_alarm_count};
use crate::hosted_goal::{goal_continuation_prompt, send_goal_history_error};
use crate::hosted_runtime::emit_hosted_operation_error;
use crate::hosted_session::{announce_runtime_ready, emit_typed_history_snapshot};
use crate::operation_controller::TuiSurfaceTaskControl;
use crate::prestart_mcp::offer_prestarted_mcp;
use crate::protocol::SessionAttachmentId;
use crate::protocol::TuiEvent;
use crate::surface_actions::{TuiHostActions, TuiSurfaceActions};
use crate::surface_projection::{SessionProjectionPresentation, SurfaceProjectionState};

pub(crate) fn config_for_attachment(
    config: &Mutex<RunConfig>,
    control: &TuiSurfaceTaskControl,
) -> RunConfig {
    let mut next = config.lock().unwrap().clone();
    if let Some(dir) = control.user_config_dir() {
        let mut last_valid = control.last_valid_mcp.lock().unwrap();
        if let Ok(saved) = orca_core::config::user_edit::list_user_mcp_servers_in(dir)
            && saved.invalid.is_empty()
        {
            next.mcp_servers = saved.servers;
            *last_valid = Some(crate::protocol::McpAttachmentConfigs(
                next.mcp_servers.clone(),
            ));
        } else if let Some(saved) = last_valid.as_ref() {
            next.mcp_servers.clone_from(&saved.0);
        }
    }
    next
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn ensure_hosted_thread(
    thread: &mut Option<RuntimeThreadHandle>,
    host: &RuntimeHostHandle,
    config: &Arc<Mutex<RunConfig>>,
    _preloaded: &Arc<Mutex<Option<history::SessionTranscript>>>,
    title: &str,
    event_tx: &mpsc::Sender<TuiEvent>,
    control: &TuiSurfaceTaskControl,
) -> Result<(), String> {
    if thread.is_none() {
        let mut next_config = config_for_attachment(config, control);
        let request = offer_prestarted_mcp(
            RuntimeThreadStartRequest::new(next_config.clone(), title),
            control,
            &next_config.mcp_servers,
        );
        #[cfg(test)]
        let request = if let Some(transcript) = _preloaded.lock().unwrap().clone() {
            request.with_preloaded(transcript)
        } else {
            request
        };
        let started = host
            .start_thread_with_request(request)
            .map_err(|error| format!("failed to initialize conversation history: {error}"))?;
        // Read the runtime without holding the config or installation locks.
        // Legacy unrecorded threads do not expose a typed settings snapshot.
        if started.session_id().is_some() {
            let snapshot = match TuiSurfaceActions::new(started.typed_surface()).read_snapshot() {
                Ok(snapshot) => snapshot,
                Err(error) => {
                    reap_hosted_thread(started);
                    return Err(format!("failed to read initial runtime settings: {error}"));
                }
            };
            if let Err(error) = orca_runtime::runtime_host::hydrate_run_config_from_surface_settings(
                &mut next_config,
                &snapshot.settings.effective,
            ) {
                reap_hosted_thread(started);
                return Err(format!(
                    "failed to apply initial runtime settings: {error:?}"
                ));
            }
        }
        next_config.startup_approval_mode = None;
        notify_recovered_background_approvals_for_tui(
            &TuiSurfaceActions::new(started.typed_surface()),
            event_tx,
        );
        // It has the MCP servers that started with the TUI, lent, until it
        // is announced as the conversation's (`announce_runtime_ready`).
        control.with_hosted_session_install(&started.clone(), || {
            *config.lock().unwrap() = next_config;
            #[cfg(test)]
            {
                *_preloaded.lock().unwrap() = None;
            }
            *thread = Some(started);
        });
    }
    Ok(())
}

/// What `/new` names a conversation until its first prompt names it.
pub(crate) const NEW_CONVERSATION_TITLE: &str = "New conversation";

pub(crate) fn start_new_hosted_session(
    thread: &mut Option<RuntimeThreadHandle>,
    host: &RuntimeHostHandle,
    config: &Arc<Mutex<RunConfig>>,
    preloaded: &Arc<Mutex<Option<history::SessionTranscript>>>,
    pending_workflow_notifications: &bridge::PendingWorkflowNotifications,
    control: &TuiSurfaceTaskControl,
) -> Result<(SurfaceProjectionState, usize), String> {
    ensure_current_session_switchable(thread.as_ref())?;

    let mut next_config = config_for_attachment(config, control);
    next_config.history_mode = HistoryMode::Record;
    next_config.prompt.clear();
    next_config.show_session_picker = false;
    let request = offer_prestarted_mcp(
        RuntimeThreadStartRequest::new(next_config.clone(), NEW_CONVERSATION_TITLE),
        control,
        &next_config.mcp_servers,
    );
    let started = host
        .start_thread_with_request(request)
        .map_err(|error| format!("failed to start a new conversation: {error}"))?;
    let (started, projection) = preflight_started_session(started, "start a new conversation")?;

    let stopped_runs = install_hosted_session(
        thread,
        started,
        next_config,
        config,
        preloaded,
        pending_workflow_notifications,
        control,
    )?;
    Ok((projection, stopped_runs))
}

fn ensure_current_session_switchable(current: Option<&RuntimeThreadHandle>) -> Result<(), String> {
    let Some(current) = current else {
        return Ok(());
    };
    let snapshot = TuiSurfaceActions::new(current.typed_surface())
        .read_snapshot()
        .map_err(|error| format!("failed to inspect the current conversation: {error}"))?;
    let has_non_terminal_task = snapshot.tasks.iter().any(|task| {
        !matches!(
            task.status,
            orca_runtime::surface::SurfaceTaskStatus::Stopped
                | orca_runtime::surface::SurfaceTaskStatus::Completed
                | orca_runtime::surface::SurfaceTaskStatus::Failed
                | orca_runtime::surface::SurfaceTaskStatus::Blocked
                | orca_runtime::surface::SurfaceTaskStatus::Cancelled
        )
    });
    let has_non_terminal_workflow = snapshot.workflows.iter().any(|workflow| {
        !matches!(
            workflow.status,
            orca_runtime::surface::SurfaceWorkflowStatus::Stopped
                | orca_runtime::surface::SurfaceWorkflowStatus::Completed
                | orca_runtime::surface::SurfaceWorkflowStatus::Failed
                | orca_runtime::surface::SurfaceWorkflowStatus::Cancelled
        )
    });
    let has_active_goal = snapshot
        .goal
        .as_ref()
        .is_some_and(|goal| matches!(goal.state, orca_runtime::surface::SurfaceGoalState::Active));
    if snapshot.foreground_operation.is_some()
        || !snapshot.queued_operations.is_empty()
        || !snapshot.background_operations.is_empty()
        || has_non_terminal_task
        || has_non_terminal_workflow
        || has_active_goal
    {
        return Err("current conversation has active work".to_string());
    }
    Ok(())
}

pub(crate) fn reap_hosted_thread(thread: RuntimeThreadHandle) {
    let fallback = thread.clone();
    let result = std::thread::Builder::new()
        .name("orca-tui-session-reaper".to_string())
        .spawn(move || {
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            let mut delay = Duration::from_millis(10);
            loop {
                if thread.shutdown().is_ok() {
                    return;
                }
                let remaining = deadline.saturating_duration_since(std::time::Instant::now());
                if remaining.is_zero() {
                    eprintln!(
                        "orca: runtime session reaper exhausted its 5-second shutdown budget"
                    );
                    return;
                }
                std::thread::sleep(delay.min(remaining));
                delay = delay.saturating_mul(2).min(Duration::from_millis(250));
            }
        });
    if result.is_err() {
        eprintln!("orca: failed to start runtime session reaper; shutting down inline");
        let _ = fallback.shutdown();
    }
}

pub(crate) fn preflight_started_session(
    started: RuntimeThreadHandle,
    operation: &str,
) -> Result<(RuntimeThreadHandle, SurfaceProjectionState), String> {
    let projection = TuiSurfaceActions::new(started.typed_surface())
        .read_snapshot()
        .map(|snapshot| {
            SurfaceProjectionState::from_surface_snapshot(&snapshot)
                .with_local_mcp_configs(&started.mcp_registry())
        })
        .map_err(|error| format!("failed to project conversation before {operation}: {error}"));
    match projection {
        Ok(projection) if projection.session_id.as_deref() == started.session_id() => {
            Ok((started, projection))
        }
        Ok(_) => {
            reap_hosted_thread(started);
            Err(format!(
                "failed to project conversation before {operation}: snapshot identity did not match the runtime handle"
            ))
        }
        Err(error) => {
            reap_hosted_thread(started);
            Err(error)
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn install_hosted_session(
    thread: &mut Option<RuntimeThreadHandle>,
    started: RuntimeThreadHandle,
    mut next_config: RunConfig,
    config: &Arc<Mutex<RunConfig>>,
    preloaded: &Arc<Mutex<Option<history::SessionTranscript>>>,
    pending_workflow_notifications: &bridge::PendingWorkflowNotifications,
    control: &TuiSurfaceTaskControl,
) -> Result<usize, String> {
    let snapshot = match TuiSurfaceActions::new(started.typed_surface()).read_snapshot() {
        Ok(snapshot) => snapshot,
        Err(error) => {
            reap_hosted_thread(started);
            return Err(format!("failed to read restored runtime settings: {error}"));
        }
    };
    if let Err(error) = orca_runtime::runtime_host::hydrate_run_config_from_surface_settings(
        &mut next_config,
        &snapshot.settings.effective,
    ) {
        reap_hosted_thread(started);
        return Err(format!(
            "failed to apply restored runtime settings: {error:?}"
        ));
    }
    let stopped_runs = thread
        .as_ref()
        .and_then(|thread| thread.schedule_control(ScheduleControl::Leave).ok())
        .map_or(0, |view| view.live.len());
    let previous = control.with_hosted_session_install(&started.clone(), || {
        let previous = thread.replace(started);
        *config.lock().unwrap() = next_config;
        *preloaded.lock().unwrap() = None;
        pending_workflow_notifications.clear();
        previous
    });
    if let Some(view) = control.view()
        && let Some(runtime_thread) = thread.as_ref()
    {
        view.note_main_thread(runtime_thread);
    }
    if let Some(previous) = previous {
        reap_hosted_thread(previous);
    }
    Ok(stopped_runs)
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn start_forked_hosted_session(
    thread: &mut Option<RuntimeThreadHandle>,
    host: &RuntimeHostHandle,
    config: &Arc<Mutex<RunConfig>>,
    preloaded: &Arc<Mutex<Option<history::SessionTranscript>>>,
    pending_workflow_notifications: &bridge::PendingWorkflowNotifications,
    title: Option<String>,
    control: &TuiSurfaceTaskControl,
) -> Result<(HistoryMode, SurfaceProjectionState, usize), String> {
    ensure_current_session_switchable(thread.as_ref())?;
    let source_id = thread
        .as_ref()
        .and_then(RuntimeThreadHandle::session_id)
        .ok_or_else(|| "current conversation is not resumable yet".to_string())?
        .to_string();
    let mode = HistoryMode::Fork(source_id);
    let fork_title = title.unwrap_or_else(|| "Forked conversation".to_string());
    let mut next_config = config_for_attachment(config, control);
    next_config.history_mode = mode.clone();
    next_config.prompt.clear();
    next_config.show_session_picker = false;
    let request = offer_prestarted_mcp(
        RuntimeThreadStartRequest::new(next_config.clone(), fork_title.clone()),
        control,
        &next_config.mcp_servers,
    );
    let started = host
        .start_thread_with_request(request)
        .map_err(|error| format!("failed to fork conversation: {error}"))?;
    let (started, projection) = preflight_started_session(started, "fork conversation")?;

    let stopped_runs = install_hosted_session(
        thread,
        started,
        next_config,
        config,
        preloaded,
        pending_workflow_notifications,
        control,
    )?;
    Ok((mode, projection, stopped_runs))
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn switch_saved_hosted_session(
    thread: &mut Option<RuntimeThreadHandle>,
    host: &RuntimeHostHandle,
    config: &Arc<Mutex<RunConfig>>,
    preloaded: &Arc<Mutex<Option<history::SessionTranscript>>>,
    pending_workflow_notifications: &bridge::PendingWorkflowNotifications,
    mode: HistoryMode,
    title: Option<String>,
    control: &TuiSurfaceTaskControl,
) -> Result<(HistoryMode, SurfaceProjectionState, usize), String> {
    ensure_current_session_switchable(thread.as_ref())?;
    let selector = match &mode {
        HistoryMode::Resume(selector)
        | HistoryMode::ResumeAt { selector, .. }
        | HistoryMode::Fork(selector) => selector,
        HistoryMode::Record | HistoryMode::Disabled => {
            return Err("saved-session switch requires resume or fork mode".to_string());
        }
    };
    let transcript = RuntimeSurfaceHostHandle::load_saved_session(selector)
        .map_err(|error| format!("failed to load saved conversation: {error}"))?;
    let switch_title = title.unwrap_or_else(|| match mode {
        HistoryMode::Resume(_) => transcript.meta.title.clone(),
        HistoryMode::ResumeAt { .. } => transcript.meta.title.clone(),
        HistoryMode::Fork(_) => format!("Fork of {}", transcript.meta.title),
        HistoryMode::Record | HistoryMode::Disabled => unreachable!(),
    });
    let mut next_config = config_for_attachment(config, control);
    next_config.history_mode = mode.clone();
    next_config.prompt.clear();
    next_config.show_session_picker = false;
    let request = offer_prestarted_mcp(
        RuntimeThreadStartRequest::new(next_config.clone(), switch_title)
            .with_preloaded(transcript),
        control,
        &next_config.mcp_servers,
    );
    let started = host
        .start_thread_with_request(request)
        .map_err(|error| format!("failed to switch saved conversation: {error}"))?;
    let (started, projection) = preflight_started_session(started, "switch conversation")?;

    let stopped_runs = install_hosted_session(
        thread,
        started,
        next_config,
        config,
        preloaded,
        pending_workflow_notifications,
        control,
    )?;
    Ok((mode, projection, stopped_runs))
}

pub(crate) fn refresh_saved_session_picker(event_tx: &mpsc::Sender<TuiEvent>, notice: String) {
    match RuntimeSurfaceHostHandle::list_saved_session_page(
        0,
        crate::session_picker_actions::SESSION_PICKER_PAGE_SIZE,
        None,
    ) {
        Ok(page) => {
            let _ = event_tx.send(TuiEvent::SavedSessionsUpdated {
                sessions: page.sessions,
                next_offset: page.next_offset,
                backfill_complete: page.backfill_complete,
                notice,
            });
        }
        Err(error) => {
            let _ = event_tx.send(TuiEvent::OperationRejected(format!(
                "saved conversation changed, but the list could not be refreshed: {error}"
            )));
        }
    }
}

pub(crate) enum HostedSessionAction {
    New,
    ForkCurrent { title: Option<String> },
    RenameCurrent { title: String },
    ResumeSaved { session_id: String },
    ForkSaved { session_id: String },
    RenameSaved { session_id: String, title: String },
    ArchiveSaved { session_id: String },
    UnarchiveSaved { session_id: String },
    DeleteSaved { session_id: String },
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn handle_hosted_session_action(
    action: HostedSessionAction,
    thread: &mut Option<RuntimeThreadHandle>,
    host: &RuntimeHostHandle,
    config: &Arc<Mutex<RunConfig>>,
    preloaded: &Arc<Mutex<Option<history::SessionTranscript>>>,
    pending_workflow_notifications: &bridge::PendingWorkflowNotifications,
    root_event_tx: &mpsc::Sender<TuiEvent>,
    event_tx: &mut mpsc::Sender<TuiEvent>,
    session_attachment: &mut SessionAttachmentId,
    attachment_routing: &Arc<Mutex<AttachmentRouting>>,
    control: &TuiSurfaceTaskControl,
) {
    let leaving_notice = if matches!(
        action,
        HostedSessionAction::New
            | HostedSessionAction::ForkCurrent { .. }
            | HostedSessionAction::ResumeSaved { .. }
            | HostedSessionAction::ForkSaved { .. }
    ) {
        leaving_alarm_pause_notice(pending_alarm_count(thread.as_ref()))
    } else {
        None
    };
    let announce_leaving = |event_tx: &mpsc::Sender<TuiEvent>, stopped_runs| {
        if let Some(notice) = leaving_notice {
            let _ = event_tx.send(TuiEvent::Notice(notice));
        }
        let notice = match stopped_runs {
            0 => return,
            1 => "Stopped 1 run of a recurring task.".into(),
            count => format!("Stopped {count} runs of recurring tasks."),
        };
        let _ = event_tx.send(TuiEvent::Notice(notice));
    };
    match action {
        HostedSessionAction::New => match start_new_hosted_session(
            thread,
            host,
            config,
            preloaded,
            pending_workflow_notifications,
            control,
        ) {
            Ok((projection, stopped_runs)) => {
                rotate_attached_event_sender(
                    root_event_tx,
                    session_attachment,
                    event_tx,
                    Some(attachment_routing),
                );
                let _ = event_tx.send(TuiEvent::SessionProjectionReset(Box::new(projection)));
                announce_runtime_ready(
                    thread.as_ref().expect("new hosted thread"),
                    event_tx,
                    control,
                );
                let _ = event_tx.send(TuiEvent::NewSessionStarted);
                announce_leaving(event_tx, stopped_runs);
            }
            Err(error) => {
                let _ = event_tx.send(TuiEvent::OperationRejected(error));
            }
        },
        HostedSessionAction::ForkCurrent { title } => match start_forked_hosted_session(
            thread,
            host,
            config,
            preloaded,
            pending_workflow_notifications,
            title,
            control,
        ) {
            Ok((mode, projection, stopped_runs)) => {
                rotate_attached_event_sender(
                    root_event_tx,
                    session_attachment,
                    event_tx,
                    Some(attachment_routing),
                );
                let _ = event_tx.send(TuiEvent::SessionProjectionReset(Box::new(projection)));
                if let Some(runtime_thread) = thread.as_ref() {
                    if let Err(error) = emit_typed_history_snapshot(
                        runtime_thread,
                        &mode,
                        Some(SessionProjectionPresentation::Forked),
                        event_tx,
                    ) {
                        let _ = event_tx.send(TuiEvent::OperationRejected(format!(
                            "failed to project forked conversation: {error}"
                        )));
                    } else {
                        announce_leaving(event_tx, stopped_runs);
                    }
                    announce_runtime_ready(runtime_thread, event_tx, control);
                }
            }
            Err(error) => {
                let _ = event_tx.send(TuiEvent::OperationRejected(error));
            }
        },
        HostedSessionAction::RenameCurrent { title } => {
            let Some(session_id) = thread
                .as_ref()
                .and_then(RuntimeThreadHandle::session_id)
                .map(str::to_string)
            else {
                let _ = event_tx.send(TuiEvent::OperationRejected(
                    "current conversation is not resumable yet".to_string(),
                ));
                return;
            };
            let rename_result = thread
                .as_ref()
                .map(|runtime_thread| {
                    TuiSurfaceActions::new(runtime_thread.typed_surface())
                        .rename_current_session(&session_id, &title)
                })
                .unwrap_or_else(|| {
                    Err(std::io::Error::other(
                        "current conversation surface is unavailable",
                    ))
                });
            match rename_result {
                Ok(projection) => {
                    let _ = event_tx.send(TuiEvent::SurfaceProjectionSynced(Box::new(projection)));
                }
                Err(error) => {
                    let _ = event_tx.send(TuiEvent::OperationRejected(format!(
                        "failed to rename conversation: {error}"
                    )));
                }
            }
        }
        HostedSessionAction::ResumeSaved { session_id } => {
            match switch_saved_hosted_session(
                thread,
                host,
                config,
                preloaded,
                pending_workflow_notifications,
                HistoryMode::Resume(session_id),
                None,
                control,
            ) {
                Ok((mode, projection, stopped_runs)) => {
                    rotate_attached_event_sender(
                        root_event_tx,
                        session_attachment,
                        event_tx,
                        Some(attachment_routing),
                    );
                    if let Some(runtime_thread) = thread.as_ref() {
                        let _ =
                            event_tx.send(TuiEvent::SessionProjectionReset(Box::new(projection)));
                        if let Err(error) =
                            emit_typed_history_snapshot(runtime_thread, &mode, None, event_tx)
                        {
                            let _ = event_tx.send(TuiEvent::OperationRejected(format!(
                                "failed to project resumed conversation: {error}"
                            )));
                        } else {
                            announce_leaving(event_tx, stopped_runs);
                        }
                        // Binding the observer can start an overdue alarm's wake.
                        announce_runtime_ready(runtime_thread, event_tx, control);
                    }
                }
                Err(error) => {
                    let _ = event_tx.send(TuiEvent::OperationRejected(error));
                }
            }
        }
        HostedSessionAction::ForkSaved { session_id } => {
            match switch_saved_hosted_session(
                thread,
                host,
                config,
                preloaded,
                pending_workflow_notifications,
                HistoryMode::Fork(session_id),
                None,
                control,
            ) {
                Ok((mode, projection, stopped_runs)) => {
                    rotate_attached_event_sender(
                        root_event_tx,
                        session_attachment,
                        event_tx,
                        Some(attachment_routing),
                    );
                    if let Some(runtime_thread) = thread.as_ref() {
                        let _ =
                            event_tx.send(TuiEvent::SessionProjectionReset(Box::new(projection)));
                        if let Err(error) = emit_typed_history_snapshot(
                            runtime_thread,
                            &mode,
                            Some(SessionProjectionPresentation::Forked),
                            event_tx,
                        ) {
                            let _ = event_tx.send(TuiEvent::OperationRejected(format!(
                                "failed to project forked conversation: {error}"
                            )));
                        } else {
                            announce_leaving(event_tx, stopped_runs);
                        }
                        announce_runtime_ready(runtime_thread, event_tx, control);
                    }
                }
                Err(error) => {
                    let _ = event_tx.send(TuiEvent::OperationRejected(error));
                }
            }
        }
        HostedSessionAction::RenameSaved { session_id, title } => {
            match TuiHostActions::rename_saved_session(&session_id, &title) {
                Ok(()) => refresh_saved_session_picker(
                    root_event_tx,
                    format!("Renamed conversation to {title}."),
                ),
                Err(error) => {
                    let _ = root_event_tx.send(TuiEvent::SavedSessionActionFailed(format!(
                        "failed to rename conversation: {error}"
                    )));
                }
            }
        }
        HostedSessionAction::ArchiveSaved { session_id } => {
            if thread
                .as_ref()
                .and_then(RuntimeThreadHandle::session_id)
                .is_some_and(|current| current == session_id)
            {
                let _ = root_event_tx.send(TuiEvent::SavedSessionActionFailed(
                    "cannot archive the current conversation".to_string(),
                ));
                return;
            }
            match TuiHostActions::archive_saved_session(&session_id) {
                Ok(()) => refresh_saved_session_picker(
                    root_event_tx,
                    "Archived saved conversation.".to_string(),
                ),
                Err(error) => {
                    let _ = root_event_tx.send(TuiEvent::SavedSessionActionFailed(format!(
                        "failed to archive conversation: {error}"
                    )));
                }
            }
        }
        HostedSessionAction::UnarchiveSaved { session_id } => {
            match RuntimeSurfaceHostHandle::unarchive_saved_session(&session_id) {
                Ok(_) => refresh_saved_session_picker(
                    root_event_tx,
                    "Unarchived saved conversation.".into(),
                ),
                Err(error) => {
                    let _ = root_event_tx.send(TuiEvent::SavedSessionActionFailed(format!(
                        "failed to unarchive conversation: {error}"
                    )));
                }
            }
        }
        HostedSessionAction::DeleteSaved { session_id } => {
            if thread
                .as_ref()
                .and_then(RuntimeThreadHandle::session_id)
                .is_some_and(|current| current == session_id)
            {
                let _ = root_event_tx.send(TuiEvent::SavedSessionActionFailed(
                    "cannot delete the current conversation".to_string(),
                ));
                return;
            }
            match TuiHostActions::delete_saved_session(&session_id) {
                Ok(()) => refresh_saved_session_picker(
                    root_event_tx,
                    "Deleted saved conversation.".to_string(),
                ),
                Err(error) => {
                    let _ = root_event_tx.send(TuiEvent::SavedSessionActionFailed(format!(
                        "failed to delete conversation: {error}"
                    )));
                }
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn resume_latest_active_goal_hosted(
    thread: &mut Option<RuntimeThreadHandle>,
    host: &RuntimeHostHandle,
    config: &Arc<Mutex<RunConfig>>,
    preloaded: &Arc<Mutex<Option<history::SessionTranscript>>>,
    event_tx: &mpsc::Sender<TuiEvent>,
    control: &TuiSurfaceTaskControl,
    pending_workflow_notifications: &bridge::PendingWorkflowNotifications,
) {
    if matches!(config.lock().unwrap().history_mode, HistoryMode::Disabled) {
        send_goal_history_error(event_tx);
        return;
    }
    let goal = match RuntimeSurfaceHostHandle::latest_active_saved_goal() {
        Ok(Some(goal)) => goal,
        Ok(None) => {
            let _ = event_tx.send(TuiEvent::GoalStatus(None));
            return;
        }
        Err(error) => {
            let _ = event_tx.send(TuiEvent::Error(format!("failed to read goals: {error}")));
            return;
        }
    };
    let transcript = match RuntimeSurfaceHostHandle::load_saved_session(&goal.session_id) {
        Ok(transcript) => transcript,
        Err(error) => {
            let _ = event_tx.send(TuiEvent::Error(format!(
                "failed to load goal session {}: {error}",
                goal.session_id
            )));
            return;
        }
    };
    let mut cfg = config_for_attachment(config, control);
    cfg.history_mode = HistoryMode::Resume(goal.session_id.clone());
    let request = offer_prestarted_mcp(
        RuntimeThreadStartRequest::new(cfg.clone(), &goal.objective).with_preloaded(transcript),
        control,
        &cfg.mcp_servers,
    );
    let resumed = match host.start_thread_with_request(request) {
        Ok(thread) => thread,
        Err(error) => {
            let _ = event_tx.send(TuiEvent::Error(format!(
                "failed to initialize resumed goal session: {error}"
            )));
            return;
        }
    };
    let resumed_actions = TuiSurfaceActions::new(resumed.typed_surface());
    let active_goal = match resumed_actions.goal(&goal.session_id) {
        Ok(Some(goal)) => goal,
        Ok(None) => {
            let _ = event_tx.send(TuiEvent::Error(
                "goal disappeared while restoring its session".to_string(),
            ));
            let _ = resumed.shutdown();
            return;
        }
        Err(error) => {
            let _ = event_tx.send(TuiEvent::Error(format!(
                "failed to project goal in restored session: {error}"
            )));
            let _ = resumed.shutdown();
            return;
        }
    };
    notify_recovered_background_approvals_for_tui(
        &TuiSurfaceActions::new(resumed.typed_surface()),
        event_tx,
    );
    if let Err(error) = install_hosted_session(
        thread,
        resumed,
        cfg,
        config,
        preloaded,
        pending_workflow_notifications,
        control,
    ) {
        let _ = event_tx.send(TuiEvent::Error(error));
        return;
    }
    // This thread is not announced (`announce_runtime_ready`), which would
    // hand it the MCP servers that started with the TUI: it takes them here.
    control.hand_over_prestart_mcp(thread.as_ref().expect("restored goal thread"));
    if let Some(runtime_thread) = thread.as_ref() {
        let actions = TuiSurfaceActions::new(runtime_thread.typed_surface());
        if let Err(error) = actions.resume_goal_and_run_with_started(
            goal_continuation_prompt(&active_goal.objective, 1),
            control,
            event_tx,
            || {
                let _ = event_tx.send(TuiEvent::Notice(
                    "Resumed latest active goal in a restored session.".to_string(),
                ));
            },
        ) {
            emit_hosted_operation_error(event_tx, error, &HostedOperationKind::GoalRun);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use crossbeam_channel as mpsc;
    use orca_core::config::HistoryMode;

    use super::*;

    #[test]
    fn no_current_session_is_switchable() {
        assert!(super::ensure_current_session_switchable(None).is_ok());
    }

    #[test]
    fn new_session_install_waits_for_full_access_publication() {
        let _home = crate::test_support::isolate_orca_home();
        let mut run_config = crate::test_support::test_run_config();
        run_config.history_mode = HistoryMode::Record;
        let config = Arc::new(Mutex::new(run_config.clone()));
        let runtime = orca_runtime::runtime_host::RuntimeHost::start().unwrap();
        let host = runtime.handle();
        let old = host
            .start_thread(run_config.clone(), "old session")
            .unwrap();
        let started = host
            .start_thread(run_config.clone(), "new session")
            .unwrap();
        let control = TuiSurfaceTaskControl::isolated_for_test();
        control.bind_hosted_settings_config(config.clone());
        let (event_tx, event_rx) = mpsc::bounded(0);
        control.bind_prompt_queue_runtime(old.clone(), &event_tx);
        let first = {
            let control = control.clone();
            let old = old.clone();
            let config = config.clone();
            std::thread::spawn(move || {
                control.apply_ordered_settings(
                    Some(&old),
                    &config,
                    &event_tx,
                    vec![orca_runtime::surface::RuntimeSettingsPatch::EnableFullAccess],
                    None,
                )
            })
        };
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while config.lock().unwrap().approval_mode
            != orca_core::approval_types::ApprovalMode::FullAuto
        {
            assert!(std::time::Instant::now() < deadline, "Full Access commit");
            std::thread::yield_now();
        }
        let (installing_tx, installing_rx) = mpsc::bounded(1);
        let install = {
            let config = config.clone();
            let control = control.clone();
            std::thread::spawn(move || {
                let mut thread = Some(old);
                installing_tx.send(()).unwrap();
                super::install_hosted_session(
                    &mut thread,
                    started,
                    run_config,
                    &config,
                    &Arc::new(Mutex::new(None)),
                    &crate::bridge::PendingWorkflowNotifications::new(),
                    &control,
                )
                .unwrap();
                thread.unwrap()
            })
        };
        installing_rx.recv().unwrap();
        let deadline = std::time::Instant::now() + Duration::from_millis(150);
        let mut installed_before_publication = false;
        while std::time::Instant::now() < deadline {
            installed_before_publication |= config.lock().unwrap().approval_mode
                != orca_core::approval_types::ApprovalMode::FullAuto;
            std::thread::yield_now();
        }
        assert!(matches!(
            event_rx.recv_timeout(Duration::from_secs(10)).unwrap(),
            TuiEvent::SettingsUpdated { .. }
        ));
        assert!(first.join().unwrap());
        let new = install.join().unwrap();
        let final_mode = config.lock().unwrap().approval_mode;
        new.shutdown().unwrap();
        runtime.shutdown().unwrap();
        assert!(
            !installed_before_publication,
            "new session replaced config during old Full Access publication"
        );
        assert_eq!(final_mode, orca_core::approval_types::ApprovalMode::Suggest);
    }

    #[test]
    fn full_access_for_replaced_session_cannot_write_new_session_config() {
        let _home = crate::test_support::isolate_orca_home();
        let mut run_config = crate::test_support::test_run_config();
        run_config.history_mode = HistoryMode::Record;
        let config = Arc::new(Mutex::new(run_config.clone()));
        let runtime = orca_runtime::runtime_host::RuntimeHost::start().unwrap();
        let host = runtime.handle();
        let old = host
            .start_thread(run_config.clone(), "old session")
            .unwrap();
        let started = host
            .start_thread(run_config.clone(), "new session")
            .unwrap();
        let control = TuiSurfaceTaskControl::isolated_for_test();
        let (event_tx, event_rx) = mpsc::unbounded();
        control.bind_hosted_settings_config(config.clone());
        control.bind_prompt_queue_runtime(old.clone(), &event_tx);
        let mut thread = Some(old.clone());
        let preloaded = Arc::new(Mutex::new(None));
        let pending = crate::bridge::PendingWorkflowNotifications::new();

        super::install_hosted_session(
            &mut thread,
            started,
            run_config,
            &config,
            &preloaded,
            &pending,
            &control,
        )
        .unwrap();
        // This is the dispatcher's captured old target, before the new
        // attachment is announced. It must not mirror into the new config.
        let applied = control.apply_ordered_settings(
            Some(&old),
            &config,
            &event_tx,
            vec![orca_runtime::surface::RuntimeSettingsPatch::EnableFullAccess],
            None,
        );
        let mode = config.lock().unwrap().approval_mode;
        let events = event_rx.try_iter().collect::<Vec<_>>();
        let settings_events = events
            .iter()
            .filter(|event| matches!(event, TuiEvent::SettingsUpdated { .. }))
            .count();
        thread.unwrap().shutdown().unwrap();
        runtime.shutdown().unwrap();
        assert!(
            !applied,
            "old Full Access request was applied after replacement"
        );
        assert_eq!(mode, orca_core::approval_types::ApprovalMode::Suggest);
        assert_eq!(settings_events, 0);
        assert!(matches!(
            events.as_slice(),
            [TuiEvent::Error(message)] if message == "settings target is no longer in view"
        ));
    }

    #[test]
    fn latest_goal_recovery_rejects_disabled_history_without_starting_thread() {
        let mut run_config = crate::test_support::test_run_config();
        run_config.history_mode = HistoryMode::Disabled;
        let config = Arc::new(Mutex::new(run_config));
        let preloaded = Arc::new(Mutex::new(None));
        let (event_tx, event_rx) = mpsc::unbounded();
        let control = crate::operation_controller::TuiSurfaceTaskControl::isolated_for_test();
        let pending = crate::bridge::PendingWorkflowNotifications::new();
        let runtime = orca_runtime::runtime_host::RuntimeHost::start().expect("runtime host");
        let host = runtime.handle();
        runtime.shutdown().expect("runtime host shutdown");
        let mut thread = None;

        super::resume_latest_active_goal_hosted(
            &mut thread,
            &host,
            &config,
            &preloaded,
            &event_tx,
            &control,
            &pending,
        );

        assert!(matches!(
            event_rx.try_recv(),
            Ok(TuiEvent::Error(message))
                if message == crate::hosted_goal::goal_history_error_message()
        ));
        assert!(thread.is_none());
        assert!(preloaded.lock().expect("preloaded state").is_none());
    }

    #[test]
    fn rename_current_without_thread_uses_focused_session_action_owner() {
        let mut run_config = crate::test_support::test_run_config();
        run_config.history_mode = HistoryMode::Record;
        let config = Arc::new(Mutex::new(run_config));
        let preloaded = Arc::new(Mutex::new(None));
        let pending = crate::bridge::PendingWorkflowNotifications::new();
        let (root_event_tx, event_rx) = mpsc::unbounded();
        let mut event_tx = root_event_tx.clone();
        let mut attachment = crate::protocol::SessionAttachmentId::new(1);
        let initial_attachment = attachment;
        let routing = Arc::new(Mutex::new(
            crate::attachment_routing::AttachmentRouting::new(attachment),
        ));
        let control = TuiSurfaceTaskControl::isolated_for_test();
        let runtime = orca_runtime::runtime_host::RuntimeHost::start().expect("runtime host");
        let host = runtime.handle();
        runtime.shutdown().expect("runtime host shutdown");
        let mut thread = None;

        handle_hosted_session_action(
            HostedSessionAction::RenameCurrent {
                title: "renamed".to_string(),
            },
            &mut thread,
            &host,
            &config,
            &preloaded,
            &pending,
            &root_event_tx,
            &mut event_tx,
            &mut attachment,
            &routing,
            &control,
        );

        assert!(matches!(
            event_rx.try_recv(),
            Ok(TuiEvent::OperationRejected(message))
                if message == "current conversation is not resumable yet"
        ));
        assert!(thread.is_none());
        assert_eq!(attachment, initial_attachment);
        assert!(matches!(
            config.lock().expect("config").history_mode,
            HistoryMode::Record
        ));
        assert!(preloaded.lock().expect("preloaded state").is_none());
    }

    #[test]
    fn destructive_saved_actions_reject_the_current_recorded_session_on_root() {
        let _home = crate::test_support::isolate_orca_home();
        let mut run_config = crate::test_support::test_run_config();
        run_config.history_mode = HistoryMode::Record;
        run_config.show_session_picker = true;
        let runtime = orca_runtime::runtime_host::RuntimeHost::start().expect("runtime host");
        let host = runtime.handle();
        let current = host
            .start_thread(run_config.clone(), "protected conversation")
            .expect("recorded runtime thread");
        let session_id = current
            .session_id()
            .expect("recorded session id")
            .to_string();
        let thread_id = current.thread_id().to_string();
        let transcript = RuntimeSurfaceHostHandle::load_saved_session(&session_id)
            .expect("current transcript is loadable before action");
        let config = Arc::new(Mutex::new(run_config));
        let preloaded = Arc::new(Mutex::new(Some(transcript)));
        let pending = crate::bridge::PendingWorkflowNotifications::new();
        let (root_event_tx, root_event_rx) = mpsc::unbounded();
        let (attached_event_tx, attached_event_rx) = mpsc::unbounded();
        let mut event_tx = attached_event_tx;
        let mut attachment = crate::protocol::SessionAttachmentId::new(7);
        let initial_attachment = attachment;
        let routing = Arc::new(Mutex::new(
            crate::attachment_routing::AttachmentRouting::new(attachment),
        ));
        let mut thread = Some(current);
        let control = TuiSurfaceTaskControl::isolated_for_test();

        for (action, expected) in [
            (
                HostedSessionAction::ArchiveSaved {
                    session_id: session_id.clone(),
                },
                "cannot archive the current conversation",
            ),
            (
                HostedSessionAction::DeleteSaved {
                    session_id: session_id.clone(),
                },
                "cannot delete the current conversation",
            ),
        ] {
            handle_hosted_session_action(
                action,
                &mut thread,
                &host,
                &config,
                &preloaded,
                &pending,
                &root_event_tx,
                &mut event_tx,
                &mut attachment,
                &routing,
                &control,
            );

            assert!(matches!(
                root_event_rx.try_recv(),
                Ok(TuiEvent::SavedSessionActionFailed(message)) if message == expected
            ));
            assert!(root_event_rx.try_recv().is_err());
            assert!(attached_event_rx.try_recv().is_err());
            assert_eq!(
                thread.as_ref().map(RuntimeThreadHandle::thread_id),
                Some(thread_id.as_str())
            );
            assert_eq!(attachment, initial_attachment);
            assert!(matches!(
                config.lock().expect("config").history_mode,
                HistoryMode::Record
            ));
            assert!(config.lock().expect("config").show_session_picker);
            assert_eq!(
                preloaded
                    .lock()
                    .expect("preloaded state")
                    .as_ref()
                    .map(|saved| saved.meta.session_id.as_str()),
                Some(session_id.as_str())
            );
            assert_eq!(
                RuntimeSurfaceHostHandle::load_saved_session(&session_id)
                    .expect("current transcript remains loadable")
                    .meta
                    .session_id,
                session_id
            );
            let saved = RuntimeSurfaceHostHandle::list_saved_sessions(100)
                .expect("saved session list remains readable")
                .into_iter()
                .find(|saved| saved.session_id == session_id)
                .expect("current session remains in the active list");
            assert!(!saved.archived);
        }

        thread
            .take()
            .expect("current thread")
            .shutdown()
            .expect("current thread shutdown");
        runtime.shutdown().expect("runtime host shutdown");
    }
}
