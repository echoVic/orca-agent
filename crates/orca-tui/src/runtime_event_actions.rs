use crossbeam_channel as mpsc;

use orca_runtime::mentions::MentionBindings;
use ratatui_textarea::TextArea;

use crate::action_dispatcher::InteractionResponseAck;
use crate::bridge;
use crate::composer_images::ComposerImageAttachment;
use crate::composer_input_actions::sync_vim_mode_label;
use crate::composer_textarea::{
    NOTHING_TO_BACKTRACK_HINT, expand_pending_pastes_with_bindings,
    make_textarea_with_returned_text, make_textarea_with_text, textarea_text,
};
use crate::protocol::{TuiEvent, UserAction};
use crate::terminal_presentation::{TerminalNotification, TerminalPresentation};
use crate::theme::Theme;
use crate::types::{AppState, AppStatus};
use crate::vim::VimState;
use crate::workflow_notifications::{
    drain_pending_workflow_notifications, is_workflow_notification_turn_boundary,
    queue_workflow_terminal_notification, remove_pending_workflow_notification_by_id,
    submit_pending_workflow_notification,
};

pub(crate) fn handle_interaction_response_ack(
    ack: InteractionResponseAck,
    state: &mut AppState,
    textarea: &mut TextArea,
    vim_state: &mut VimState,
    theme: &Theme,
) {
    match ack {
        InteractionResponseAck::Committed { key } => {
            let summary = state
                .interaction
                .pending_submission
                .as_ref()
                .filter(|submission| submission.key == key)
                .and_then(|submission| submission.response_summary.clone());
            state.discard_pending_interaction_submission(&key);
            if let Some(summary) = summary {
                state.push_message(crate::transcript_state::ChatMessage::System {
                    text: summary,
                    expanded: false,
                });
            }
        }
        InteractionResponseAck::NoLongerPending { key, message } => {
            let input_submission = matches!(
                key.kind,
                crate::protocol::TuiInteractionKind::UserInput
                    | crate::protocol::TuiInteractionKind::McpElicitation
            );
            if !input_submission || state.discard_pending_interaction_submission(&key) {
                apply_interaction_operation_rejection(message, state, textarea, vim_state);
            }
        }
        InteractionResponseAck::Failed { key, message } => {
            let input_submission = matches!(
                key.kind,
                crate::protocol::TuiInteractionKind::UserInput
                    | crate::protocol::TuiInteractionKind::McpElicitation
            );
            if input_submission {
                if let Some(visible_text) =
                    state.restore_pending_interaction_submission(&key, message)
                {
                    vim_state.flush_pending_insert_escape(textarea);
                    vim_state.reset_insert(textarea, theme);
                    sync_vim_mode_label(state, vim_state);
                    *textarea = make_textarea_with_text(&visible_text, vim_state, theme);
                    state.reset_history_navigation();
                }
            } else {
                apply_interaction_operation_rejection(message, state, textarea, vim_state);
            }
        }
    }
    if state.viewport.auto_scroll {
        state.scroll_to_bottom();
    }
}

fn apply_interaction_operation_rejection(
    message: String,
    state: &mut AppState,
    textarea: &mut TextArea,
    vim_state: &mut VimState,
) {
    let previous_status = state.status;
    state.update(TuiEvent::OperationRejected(message));
    if state.status != previous_status {
        vim_state.flush_pending_insert_escape(textarea);
        vim_state.cancel_pending_command();
    }
}

pub(crate) fn terminal_notification_for_event(
    event: &TuiEvent,
    state: &AppState,
) -> Option<TerminalNotification> {
    let message = match event {
        TuiEvent::ApprovalNeeded {
            tool,
            target,
            preview,
            ..
        } if crate::types::ApprovalDialog::is_schedule_preview(tool, preview.as_deref())
            || !state.approval_is_allowlisted(tool, target.as_deref()) =>
        {
            "Approval required"
        }
        TuiEvent::ApprovalNeeded { .. } => return None,
        TuiEvent::PermissionApprovalNeeded { .. } => "Permission approval required",
        TuiEvent::UserInputRequested { .. } => "Input required",
        TuiEvent::McpElicitationRequested { .. } => "MCP input required",
        TuiEvent::AlarmLimitReached
            if state.main_alarm_view_visible()
                && state.alarms.as_ref().and_then(|view| view.hold)
                    == Some(orca_runtime::AlarmHold::Limit) =>
        {
            crate::state_reducer::ALARM_LIMIT_NOTIFICATION
        }
        TuiEvent::Delivery(delivery)
            if delivery.kind == orca_runtime::schedules::delivery::DeliveryKind::Report
                && state.conversation_target
                    == orca_core::conversation::ConversationTarget::Main
                && !state.delivery_already_visible(&delivery.id) =>
        {
            return Some(TerminalNotification::new(&delivery.label));
        }
        TuiEvent::SessionCompleted { status } if status == "success" => "Task completed",
        TuiEvent::SessionCompleted { status } => {
            return Some(TerminalNotification::new(format!("Task {status}")));
        }
        TuiEvent::WorkflowNotification { status, .. } if status == "completed" => {
            "Workflow completed"
        }
        TuiEvent::WorkflowNotification { status, .. } => {
            return Some(TerminalNotification::new(format!("Workflow {status}")));
        }
        _ => return None,
    };
    Some(TerminalNotification::new(message))
}

impl AppState {
    fn append_returned(
        &mut self,
        draft: &mut String,
        mut text: String,
        mut bindings: MentionBindings,
        images: Vec<ComposerImageAttachment>,
    ) {
        self.composer_images
            .append_returned_images(draft, &mut text, &mut bindings, images);
        if text.is_empty() {
            return;
        }
        self.mention_bindings.reconcile(draft);
        bindings.reconcile(&text);
        if !draft.is_empty() {
            draft.push_str("\n\n");
        }
        let offset = draft.len();
        draft.push_str(&text);
        let shifted = bindings.bindings().iter().cloned().map(|mut binding| {
            binding.start += offset;
            binding.end += offset;
            binding
        });
        self.mention_bindings = MentionBindings::from_bindings(
            draft,
            self.mention_bindings
                .bindings()
                .iter()
                .cloned()
                .chain(shifted)
                .collect(),
        );
        self.reset_history_navigation();
    }
}

pub(crate) fn append_to_draft(
    state: &mut AppState,
    text: String,
    textarea: &mut TextArea,
    vim_state: &mut VimState,
    theme: &Theme,
) {
    vim_state.flush_pending_insert_escape(textarea);
    vim_state.reset_insert(textarea, theme);
    sync_vim_mode_label(state, vim_state);
    let mut draft = textarea_text(textarea);
    state.append_returned(&mut draft, text, MentionBindings::default(), Vec::new());
    *textarea = make_textarea_with_returned_text(&draft, vim_state, theme);
}

fn restore_conversation_draft(
    state: &mut AppState,
    previous: &str,
    next: &str,
    textarea: &mut TextArea,
    vim_state: &mut VimState,
    theme: &Theme,
) {
    use crate::queued_input::QueuedComposerState;

    vim_state.flush_pending_insert_escape(textarea);
    let visible_text = textarea_text(textarea);
    let images = state.composer_images.attachments_for_text(&visible_text);
    let previous_draft = QueuedComposerState {
        visible_text,
        images,
        mention_bindings: std::mem::take(&mut state.mention_bindings),
        pending_pastes: std::mem::take(&mut state.pending_pastes),
    };
    state
        .conversation_drafts
        .insert(previous.to_owned(), previous_draft);
    let next_draft =
        state
            .conversation_drafts
            .remove(next)
            .unwrap_or_else(|| QueuedComposerState {
                visible_text: String::new(),
                images: Vec::new(),
                mention_bindings: MentionBindings::default(),
                pending_pastes: Vec::new(),
            });
    vim_state.reset_insert(textarea, theme);
    sync_vim_mode_label(state, vim_state);
    *textarea = make_textarea_with_text(&next_draft.visible_text, vim_state, theme);
    state.mention_bindings = next_draft.mention_bindings;
    state.atomic_skill_tokens.clear();
    state.pending_pastes = next_draft.pending_pastes;
    state.composer_images.restore(next_draft.images);
    state.reset_history_navigation();
}

pub(crate) fn handle_runtime_event(
    tui_event: TuiEvent,
    state: &mut AppState,
    action_tx: &mpsc::Sender<UserAction>,
    pending_workflow_notifications: &bridge::PendingWorkflowNotifications,
    textarea: &mut TextArea,
    vim_state: &mut VimState,
    theme: &Theme,
    presentation: &mut TerminalPresentation,
) {
    if matches!(tui_event, TuiEvent::NothingToBacktrack) {
        if state.status == AppStatus::Idle && textarea.is_empty() {
            textarea.set_placeholder_text(NOTHING_TO_BACKTRACK_HINT);
        }
        return;
    }
    let initial_status = state.status;
    let terminal_notification = terminal_notification_for_event(&tui_event, state);
    if let TuiEvent::ApprovalNeeded {
        key,
        tool,
        target,
        preview,
    } = &tui_event
        && !crate::types::ApprovalDialog::is_schedule_preview(tool, preview.as_deref())
        && state.approval_is_allowlisted(tool, target.as_deref())
    {
        vim_state.flush_pending_insert_escape(textarea);
        vim_state.cancel_pending_command();
        let _ = action_tx.send(UserAction::RespondToInteraction {
            key: key.clone(),
            response: crate::protocol::TuiInteractionResponse::Approval(true),
        });
        state.enter_running();
        return;
    }

    let new_session_started = matches!(&tui_event, TuiEvent::NewSessionStarted);
    let restored_composer = match &tui_event {
        TuiEvent::Backtracked { prompt } => Some(prompt.clone()),
        TuiEvent::RewindCompleted(outcome) => outcome.prompt.clone(),
        _ => None,
    };
    let returned = match &tui_event {
        TuiEvent::SubmissionRejected {
            prompt,
            bindings,
            images,
            ..
        }
        | TuiEvent::RefusedElsewhere {
            prompt: Some(prompt),
            bindings,
            images,
            ..
        } => Some((prompt.clone(), bindings.clone(), images.clone())),
        _ => None,
    };
    if let TuiEvent::QueuedMessagesReturned {
        label, mut entries, ..
    } = tui_event
    {
        entries.retain(|entry| state.returned_queue_entries.insert(entry.id.clone()));
        if entries.is_empty() {
            return;
        }
        vim_state.flush_pending_insert_escape(textarea);
        let mut draft = textarea_text(textarea);
        for entry in entries {
            let input = entry.input;
            let (text, images) = crate::composer_images::ComposerImageState::attach_inputs(
                &input.text,
                input.images,
            );
            state.append_returned(&mut draft, text, input.mention_bindings, images);
        }
        *textarea = make_textarea_with_returned_text(&draft, vim_state, theme);
        let text = format!("Messages queued for {label} came back to the composer.");
        state.returned_queue_notices.push(text.clone());
        state.push_message(crate::transcript_state::ChatMessage::System {
            text,
            expanded: false,
        });
        if state.viewport.auto_scroll {
            state.scroll_to_bottom();
        }
        return;
    }
    let mut draft = returned.as_ref().map(|_| {
        vim_state.flush_pending_insert_escape(textarea);
        textarea_text(textarea)
    });
    let workflow_notification_turn_boundary = is_workflow_notification_turn_boundary(&tui_event);
    let batch_queued_workflow_notification_id = queue_workflow_terminal_notification(
        &tui_event,
        pending_workflow_notifications,
        state.status == AppStatus::Running,
    );

    let previous_status = state.status;
    let previous_thread = match tui_event {
        TuiEvent::SessionProjectionReset(_) => state.surface_session.thread_id(),
        TuiEvent::ReturnedMainProjection(..) if state.side_conversation_active() => {
            state.surface_session.thread_id()
        }
        TuiEvent::NewSessionStarted
        | TuiEvent::ChildProjectionReset { .. }
        | TuiEvent::FinishedChildProjection { .. } => {
            state.side_draft_projection = None;
            None
        }
        _ => None,
    };
    let side_transition = match &tui_event {
        TuiEvent::SideConversationChanged {
            active,
            parent_thread_id,
            ..
        } if *active != state.side_conversation_active() => {
            let parent = if parent_thread_id.is_empty() {
                state
                    .side_conversation
                    .as_ref()
                    .map(|side| side.parent_thread_id.as_str())
            } else {
                Some(parent_thread_id.as_str())
            };
            state
                .side_draft_projection
                .take()
                .filter(|(previous, next)| parent == Some(if *active { previous } else { next }))
        }
        _ => None,
    };
    if let TuiEvent::SideConversationToggleRejected { message, .. } = &tui_event {
        crate::console::review::reject_side_comment(state, message);
    }
    state.update(tui_event);
    if let Some(previous) = previous_thread {
        state.side_draft_projection = state
            .surface_session
            .thread_id()
            .filter(|next| *next != previous)
            .map(|next| (previous, next));
    }
    if let Some((previous, next)) = side_transition
        && state.surface_session.thread_id().as_deref() == Some(&next)
    {
        restore_conversation_draft(state, &previous, &next, textarea, vim_state, theme);
    }
    if let Some(composer) = state.take_ready_queued_composer_state() {
        vim_state.flush_pending_insert_escape(textarea);
        vim_state.reset_insert(textarea, theme);
        sync_vim_mode_label(state, vim_state);
        *textarea = make_textarea_with_text(&composer.visible_text, vim_state, theme);
        state.mention_bindings = composer.mention_bindings;
        state.atomic_skill_tokens.clear();
        state.pending_pastes = composer.pending_pastes;
        state.composer_images.restore(composer.images);
        state.reset_history_navigation();
        if draft.is_some() {
            draft = Some(composer.visible_text);
        }
    }
    if state.status != previous_status {
        vim_state.flush_pending_insert_escape(textarea);
        vim_state.cancel_pending_command();
    }
    if let Some(notification) = terminal_notification {
        presentation.enqueue(notification);
    }

    if let Some(id) = batch_queued_workflow_notification_id {
        remove_pending_workflow_notification_by_id(state, &id);
    }
    if let Some(prompt) = restored_composer {
        vim_state.flush_pending_insert_escape(textarea);
        vim_state.reset_insert(textarea, theme);
        sync_vim_mode_label(state, vim_state);
        *textarea = make_textarea_with_text(&prompt, vim_state, theme);
        state.composer_images.clear_attachments();
    }
    if let (Some((prompt, bindings, images)), Some(mut draft)) = (returned, draft) {
        vim_state.reset_insert(textarea, theme);
        sync_vim_mode_label(state, vim_state);
        state.append_returned(&mut draft, prompt, bindings, images);
        *textarea = make_textarea_with_returned_text(&draft, vim_state, theme);
    }
    if new_session_started {
        vim_state.flush_pending_insert_escape(textarea);
        vim_state.reset_insert(textarea, theme);
        sync_vim_mode_label(state, vim_state);
        *textarea = make_textarea_with_text("", vim_state, theme);
    }
    if let Some(mut composer) = state.returned_child_edit.take() {
        vim_state.flush_pending_insert_escape(textarea);
        let mut draft = textarea_text(textarea);
        let text = expand_pending_pastes_with_bindings(
            &composer.visible_text,
            &composer.pending_pastes,
            &mut composer.mention_bindings,
        );
        state.append_returned(&mut draft, text, composer.mention_bindings, composer.images);
        *textarea = make_textarea_with_returned_text(&draft, vim_state, theme);
    }
    if new_session_started {
        crate::console::review::drop_pending_comment(state);
    }
    if let Some(comment) = crate::console::review::take_returned_comment(state) {
        append_to_draft(state, comment, textarea, vim_state, theme);
    }
    if state.plan_approval_dialog.is_none() {
        if workflow_notification_turn_boundary {
            drain_pending_workflow_notifications(state, pending_workflow_notifications);
            if !state.queued_follow_up_pending_or_in_flight() {
                submit_pending_workflow_notification(state, action_tx, false);
            }
        } else if !state.queued_follow_up_pending_or_in_flight() {
            submit_pending_workflow_notification(state, action_tx, true);
        }
    }
    if state.status != initial_status {
        vim_state.flush_pending_insert_escape(textarea);
        vim_state.cancel_pending_command();
    }
    if state.viewport.auto_scroll {
        state.scroll_to_bottom();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::composer_textarea::textarea_text;
    use crate::idle_submit_actions::handle_idle_submit;
    use crate::protocol::{
        PendingWorkflowNotification, TuiInteractionKey, TuiInteractionKind, TuiMcpElicitationMode,
    };
    use crate::queued_input::QueuedUserMessage;
    use crate::queued_input_actions::{QueuedDispatch, dispatch_next_queued_user_message};
    use crate::terminal_presentation::TerminalNotification;
    use crate::transcript_state::ChatMessage;
    use orca_core::cancel::OperationIdAllocator;
    use orca_core::config::{ThemeName, VimInsertEscapeSequence};
    use orca_runtime::mentions::{MentionBinding, MentionBindings, MentionFileKind, MentionTarget};
    use ratatui_textarea::CursorMove;
    use std::path::PathBuf;
    use std::time::Instant;

    fn vim_insert_input(character: char) -> ratatui_textarea::Input {
        ratatui_textarea::Input {
            key: ratatui_textarea::Key::Char(character),
            ctrl: false,
            alt: false,
            shift: false,
        }
    }

    fn interaction_key(kind: TuiInteractionKind, id: &str) -> TuiInteractionKey {
        TuiInteractionKey::new(OperationIdAllocator::new().allocate(), id, kind)
    }

    #[test]
    fn failed_interaction_response_restores_exact_pending_composer_state() {
        let (action_tx, action_rx) = mpsc::unbounded();
        let key = interaction_key(TuiInteractionKind::UserInput, "retry");
        let mut state = AppState::new(
            action_tx.clone(),
            "test".to_string(),
            "mock".to_string(),
            "/tmp".to_string(),
        );
        state.status = AppStatus::WaitingUserInput;
        state.interaction.pending_input =
            Some(crate::protocol::PendingTuiInput::UserInput(key.clone()));
        let visible = "retry @item.rs [Pasted Content 1001 chars]  ";
        let mention_start = visible.find("@item.rs").unwrap();
        let bindings = MentionBindings::from_bindings(
            visible,
            vec![MentionBinding {
                start: mention_start,
                end: mention_start + "@item.rs".len(),
                visible: "@item.rs".to_string(),
                target: MentionTarget::File {
                    root: std::env::temp_dir(),
                    path: "item.rs".to_string(),
                    kind: MentionFileKind::File,
                },
            }],
        );
        let pending_pastes = vec![(
            "[Pasted Content 1001 chars]".to_string(),
            "exact pasted payload".to_string(),
        )];
        state.mention_bindings = bindings.clone();
        state.atomic_skill_tokens = bindings.clone();
        state.pending_pastes = pending_pastes.clone();
        let mut config = crate::test_support::test_run_config();
        let shared_config = std::sync::Arc::new(std::sync::Mutex::new(config.clone()));
        let theme = Theme::named(ThemeName::Dark);
        let mut vim = VimState::new(false);
        let mut textarea = crate::composer_textarea::make_textarea_with_text(visible, &vim, &theme);

        assert!(handle_idle_submit(
            &mut textarea,
            &mut vim,
            &theme,
            &mut state,
            &mut config,
            &shared_config,
            &action_tx,
            None,
        ));
        assert!(matches!(
            action_rx.try_recv(),
            Ok(UserAction::RespondToInteraction { .. })
        ));
        vim.seed_pending_count_for_test();
        assert!(vim.has_pending_command_for_test());

        handle_interaction_response_ack(
            InteractionResponseAck::Failed {
                key: key.clone(),
                message: "runtime unavailable".to_string(),
            },
            &mut state,
            &mut textarea,
            &mut vim,
            &theme,
        );

        assert_eq!(state.status, AppStatus::WaitingUserInput);
        assert!(matches!(
            state.interaction.pending_input.as_ref(),
            Some(crate::protocol::PendingTuiInput::UserInput(actual)) if actual == &key
        ));
        assert_eq!(textarea_text(&textarea), visible);
        assert_eq!(state.mention_bindings, bindings);
        assert_eq!(state.atomic_skill_tokens, bindings);
        assert_eq!(state.pending_pastes, pending_pastes);
        assert!(state.user_input_dialog.is_none());
        assert!(!vim.has_pending_command_for_test());
        assert!(state.transcript.messages.iter().any(|message| matches!(
            message,
            ChatMessage::Diagnostic(diagnostic)
                if diagnostic.detail() == "runtime unavailable"
        )));
    }

    #[test]
    fn stale_interaction_response_does_not_restore_or_revive_input() {
        let (action_tx, _action_rx) = mpsc::unbounded();
        let key = interaction_key(TuiInteractionKind::UserInput, "stale");
        let mut state = AppState::new(
            action_tx,
            "test".to_string(),
            "mock".to_string(),
            "/tmp".to_string(),
        );
        state.status = AppStatus::WaitingUserInput;
        state.interaction.pending_input =
            Some(crate::protocol::PendingTuiInput::UserInput(key.clone()));
        let theme = Theme::named(ThemeName::Dark);
        let mut vim = VimState::new(false);
        let mut textarea = crate::composer_textarea::make_textarea_with_text("stale", &vim, &theme);

        let (action_tx, action_rx) = mpsc::unbounded();
        let mut config = crate::test_support::test_run_config();
        let shared_config = std::sync::Arc::new(std::sync::Mutex::new(config.clone()));
        assert!(handle_idle_submit(
            &mut textarea,
            &mut vim,
            &theme,
            &mut state,
            &mut config,
            &shared_config,
            &action_tx,
            None,
        ));
        assert!(action_rx.try_recv().is_ok());

        handle_interaction_response_ack(
            InteractionResponseAck::NoLongerPending {
                key,
                message: "runtime-owned interaction is no longer pending".to_string(),
            },
            &mut state,
            &mut textarea,
            &mut vim,
            &theme,
        );

        assert_eq!(state.status, AppStatus::Idle);
        assert!(state.interaction.pending_input.is_none());
    }

    #[test]
    fn committed_interaction_response_cannot_later_restore_the_composer() {
        let (action_tx, action_rx) = mpsc::unbounded();
        let key = interaction_key(TuiInteractionKind::UserInput, "committed");
        let mut state = AppState::new(
            action_tx.clone(),
            "test".to_string(),
            "mock".to_string(),
            "/tmp".to_string(),
        );
        state.status = AppStatus::WaitingUserInput;
        state.interaction.pending_input =
            Some(crate::protocol::PendingTuiInput::UserInput(key.clone()));
        let mut config = crate::test_support::test_run_config();
        let shared_config = std::sync::Arc::new(std::sync::Mutex::new(config.clone()));
        let theme = Theme::named(ThemeName::Dark);
        let mut vim = VimState::new(false);
        let mut textarea =
            crate::composer_textarea::make_textarea_with_text("committed answer", &vim, &theme);

        assert!(handle_idle_submit(
            &mut textarea,
            &mut vim,
            &theme,
            &mut state,
            &mut config,
            &shared_config,
            &action_tx,
            None,
        ));
        assert!(action_rx.try_recv().is_ok());
        assert!(state.interaction.pending_submission.is_some());

        handle_interaction_response_ack(
            InteractionResponseAck::Committed { key: key.clone() },
            &mut state,
            &mut textarea,
            &mut vim,
            &theme,
        );
        handle_interaction_response_ack(
            InteractionResponseAck::Failed {
                key,
                message: "late failure".to_string(),
            },
            &mut state,
            &mut textarea,
            &mut vim,
            &theme,
        );

        assert_eq!(state.status, AppStatus::Running);
        assert!(state.interaction.pending_submission.is_none());
        assert!(state.interaction.pending_input.is_none());
        assert_eq!(textarea_text(&textarea), "");
        assert!(!state.transcript.messages.iter().any(|message| matches!(
            message,
            ChatMessage::Diagnostic(diagnostic) if diagnostic.detail() == "late failure"
        )));
    }

    #[test]
    fn newer_interaction_retires_older_submission_before_late_failure() {
        let (action_tx, _action_rx) = mpsc::unbounded();
        let old_key = interaction_key(TuiInteractionKind::UserInput, "old");
        let new_key = interaction_key(TuiInteractionKind::UserInput, "new");
        let mut state = AppState::new(
            action_tx,
            "test".to_string(),
            "mock".to_string(),
            "/tmp".to_string(),
        );
        state.status = AppStatus::WaitingUserInput;
        state.interaction.pending_input =
            Some(crate::protocol::PendingTuiInput::UserInput(old_key.clone()));
        state.stage_pending_interaction_submission("old answer".to_string());
        state.interaction.pending_input = None;
        state.enter_running();
        state.update(TuiEvent::UserInputRequested {
            key: new_key.clone(),
            questionnaire: crate::protocol::TuiUserInputQuestionnaire::single(
                "new question",
                Vec::new(),
            ),
        });
        let theme = Theme::named(ThemeName::Dark);
        let mut vim = VimState::new(false);
        let mut textarea = TextArea::default();

        handle_interaction_response_ack(
            InteractionResponseAck::Failed {
                key: old_key,
                message: "late old failure".to_string(),
            },
            &mut state,
            &mut textarea,
            &mut vim,
            &theme,
        );

        assert_eq!(state.status, AppStatus::WaitingUserInput);
        assert!(matches!(
            state.interaction.pending_input.as_ref(),
            Some(crate::protocol::PendingTuiInput::UserInput(actual)) if actual == &new_key
        ));
        assert!(state.interaction.pending_submission.is_none());
        assert!(!state.transcript.messages.iter().any(|message| matches!(
            message,
            ChatMessage::Diagnostic(diagnostic) if diagnostic.detail() == "late old failure"
        )));
    }

    #[test]
    fn failed_approval_response_preserves_generic_rejection_behavior() {
        let (action_tx, _action_rx) = mpsc::unbounded();
        let key = interaction_key(TuiInteractionKind::Approval, "approval");
        let mut state = AppState::new(
            action_tx,
            "test".to_string(),
            "mock".to_string(),
            "/tmp".to_string(),
        );
        state.update(TuiEvent::ApprovalNeeded {
            key: key.clone(),
            tool: "bash".to_string(),
            target: Some("cargo test".to_string()),
            preview: None,
        });
        let theme = Theme::named(ThemeName::Dark);
        let mut vim = VimState::new(false);
        let mut textarea = TextArea::default();

        handle_interaction_response_ack(
            InteractionResponseAck::Failed {
                key,
                message: "approval failed".to_string(),
            },
            &mut state,
            &mut textarea,
            &mut vim,
            &theme,
        );

        assert_eq!(state.status, AppStatus::Idle);
        assert!(state.transcript.messages.iter().any(|message| matches!(
            message,
            ChatMessage::Diagnostic(diagnostic) if diagnostic.detail() == "approval failed"
        )));
    }

    fn notification_message(event: &TuiEvent, state: &AppState) -> Option<TerminalNotification> {
        terminal_notification_for_event(event, state)
    }

    fn test_presentation() -> TerminalPresentation {
        TerminalPresentation::new(
            false,
            crate::terminal_presentation::TerminalPresentationProfile {
                osc9_supported: false,
                tmux_passthrough: false,
            },
        )
    }

    fn queue_text(state: &mut AppState, text: &str) {
        state
            .enqueue_user_message(
                QueuedUserMessage::from_composer(
                    text.to_string(),
                    Vec::new(),
                    MentionBindings::default(),
                )
                .unwrap(),
            )
            .unwrap();
    }

    #[test]
    #[ignore = "terminal events no longer promote a TUI-owned queue"]
    fn terminal_boundary_promotes_user_follow_up_before_workflow_notification() {
        let (action_tx, action_rx) = mpsc::unbounded();
        let mut state = AppState::new(
            action_tx.clone(),
            "test".to_string(),
            "mock".to_string(),
            "/tmp".to_string(),
        );
        queue_text(&mut state, "first");
        state
            .pending_workflow_notifications
            .push_back(PendingWorkflowNotification {
                id: "workflow-1".to_string(),
                prompt: "internal workflow".to_string(),
            });
        state.enter_running();
        let pending = bridge::PendingWorkflowNotifications::new();
        let theme = Theme::named(ThemeName::Dark);
        let mut textarea = TextArea::default();
        let mut vim = VimState::new(false);
        let mut presentation = test_presentation();

        handle_runtime_event(
            TuiEvent::SessionCompleted {
                status: "success".to_string(),
            },
            &mut state,
            &action_tx,
            &pending,
            &mut textarea,
            &mut vim,
            &theme,
            &mut presentation,
        );

        assert!(matches!(
            action_rx.try_recv(),
            Ok(UserAction::SubmitQueued { prompt, .. }) if prompt == "first"
        ));
        assert_eq!(state.pending_workflow_notifications.len(), 1);
    }

    #[test]
    fn idle_workflow_notification_waits_behind_held_user_follow_up() {
        let (action_tx, action_rx) = mpsc::unbounded();
        let mut state = AppState::new(
            action_tx.clone(),
            "test".to_string(),
            "mock".to_string(),
            "/tmp".to_string(),
        );
        queue_text(&mut state, "user first");
        state.suspend_queued_follow_up_autosend();
        let pending = bridge::PendingWorkflowNotifications::new();
        let theme = Theme::named(ThemeName::Dark);
        let mut textarea = TextArea::default();
        let mut vim = VimState::new(false);
        let mut presentation = test_presentation();

        handle_runtime_event(
            TuiEvent::WorkflowNotification {
                id: "workflow-1".to_string(),
                prompt: "internal workflow".to_string(),
                status: "completed".to_string(),
                summary: "done".to_string(),
            },
            &mut state,
            &action_tx,
            &pending,
            &mut textarea,
            &mut vim,
            &theme,
            &mut presentation,
        );

        assert!(action_rx.try_recv().is_err());
        assert_eq!(state.queued_pending_visible_text().len(), 1);
        assert_eq!(state.pending_workflow_notifications.len(), 1);
    }

    #[test]
    fn terminal_workflow_notification_waits_behind_interrupted_user_follow_up() {
        let (action_tx, action_rx) = mpsc::unbounded();
        let mut state = AppState::new(
            action_tx.clone(),
            "test".to_string(),
            "mock".to_string(),
            "/tmp".to_string(),
        );
        queue_text(&mut state, "user first");
        state.suspend_queued_follow_up_autosend();
        state
            .pending_workflow_notifications
            .push_back(PendingWorkflowNotification {
                id: "workflow-1".to_string(),
                prompt: "internal workflow".to_string(),
            });
        state.enter_running();
        let pending = bridge::PendingWorkflowNotifications::new();
        let theme = Theme::named(ThemeName::Dark);
        let mut textarea = TextArea::default();
        let mut vim = VimState::new(false);
        let mut presentation = test_presentation();

        handle_runtime_event(
            TuiEvent::SessionCompleted {
                status: "cancelled".to_string(),
            },
            &mut state,
            &action_tx,
            &pending,
            &mut textarea,
            &mut vim,
            &theme,
            &mut presentation,
        );

        assert!(action_rx.try_recv().is_err());
        assert_eq!(state.queued_pending_visible_text().len(), 1);
        assert_eq!(state.pending_workflow_notifications.len(), 1);
    }

    #[test]
    #[ignore = "terminal events no longer promote a TUI-owned queue"]
    fn every_terminal_status_promotes_one_follow_up() {
        for status in ["success", "failed", "verification_failed", "cancelled"] {
            let (action_tx, action_rx) = mpsc::unbounded();
            let mut state = AppState::new(
                action_tx.clone(),
                "test".to_string(),
                "mock".to_string(),
                "/tmp".to_string(),
            );
            queue_text(&mut state, status);
            state.enter_running();
            let pending = bridge::PendingWorkflowNotifications::new();
            let theme = Theme::named(ThemeName::Dark);
            let mut textarea = TextArea::default();
            let mut vim = VimState::new(false);
            let mut presentation = test_presentation();

            handle_runtime_event(
                TuiEvent::SessionCompleted {
                    status: status.to_string(),
                },
                &mut state,
                &action_tx,
                &pending,
                &mut textarea,
                &mut vim,
                &theme,
                &mut presentation,
            );
            assert!(matches!(
                action_rx.try_recv(),
                Ok(UserAction::SubmitQueued { prompt, .. }) if prompt == status
            ));
        }
    }

    #[test]
    #[ignore = "runtime dispatch fence replaces TUI admission fence"]
    fn occupied_admission_fence_blocks_late_terminal() {
        let (action_tx, action_rx) = mpsc::unbounded();
        let mut state = AppState::new(
            action_tx.clone(),
            "test".to_string(),
            "mock".to_string(),
            "/tmp".to_string(),
        );
        queue_text(&mut state, "first");
        queue_text(&mut state, "second");
        assert_eq!(
            dispatch_next_queued_user_message(&mut state, &action_tx),
            QueuedDispatch::Started
        );
        assert!(matches!(
            action_rx.try_recv(),
            Ok(UserAction::SubmitQueued { prompt, .. }) if prompt == "first"
        ));
        state.set_status(AppStatus::Idle);
        let pending = bridge::PendingWorkflowNotifications::new();
        let theme = Theme::named(ThemeName::Dark);
        let mut textarea = TextArea::default();
        let mut vim = VimState::new(false);
        let mut presentation = test_presentation();

        handle_runtime_event(
            TuiEvent::SessionCompleted {
                status: "backgrounded".to_string(),
            },
            &mut state,
            &action_tx,
            &pending,
            &mut textarea,
            &mut vim,
            &theme,
            &mut presentation,
        );

        assert!(action_rx.try_recv().is_err());
        assert_eq!(state.queued_pending_visible_text(), vec!["second"]);
    }

    #[test]
    #[ignore = "runtime dispatch fence replaces TUI admission fence"]
    fn rejected_promoted_follow_up_restores_visible_paste_and_mentions() {
        let (action_tx, action_rx) = mpsc::unbounded();
        let mut state = AppState::new(
            action_tx.clone(),
            "test".to_string(),
            "mock".to_string(),
            "/workspace".to_string(),
        );
        let visible = "review @item.rs [Pasted Content 1001 chars]";
        let mention_start = visible.find("@item.rs").unwrap();
        let pasted = "payload\n".repeat(150);
        state
            .enqueue_user_message(
                QueuedUserMessage::from_composer(
                    visible.to_string(),
                    vec![("[Pasted Content 1001 chars]".to_string(), pasted.clone())],
                    MentionBindings::from_bindings(
                        visible,
                        vec![MentionBinding {
                            start: mention_start,
                            end: mention_start + "@item.rs".len(),
                            visible: "@item.rs".to_string(),
                            target: MentionTarget::File {
                                root: PathBuf::from("/workspace"),
                                path: "item.rs".to_string(),
                                kind: MentionFileKind::File,
                            },
                        }],
                    ),
                )
                .unwrap(),
            )
            .unwrap();
        assert_eq!(
            dispatch_next_queued_user_message(&mut state, &action_tx),
            QueuedDispatch::Started
        );
        let prompt = match action_rx.try_recv().unwrap() {
            UserAction::SubmitQueued { prompt, .. } => prompt,
            other => panic!("unexpected action: {other:?}"),
        };
        let pending = bridge::PendingWorkflowNotifications::new();
        let theme = Theme::named(ThemeName::Dark);
        let mut textarea = TextArea::default();
        let mut vim = VimState::new(false);
        let mut presentation = test_presentation();

        handle_runtime_event(
            TuiEvent::SubmissionRejected {
                routing_refusal: false,
                token: None,
                reset_turn: true,
                queued_id: state.queued_in_flight_id(),
                prompt,
                bindings: MentionBindings::default(),
                images: Vec::new(),
                message: "rejected".to_string(),
            },
            &mut state,
            &action_tx,
            &pending,
            &mut textarea,
            &mut vim,
            &theme,
            &mut presentation,
        );

        assert_eq!(textarea_text(&textarea), visible);
        assert_eq!(state.pending_pastes[0].1, pasted);
        assert_eq!(state.mention_bindings.bindings().len(), 1);
        assert!(!state.queued_submission_in_flight());
        assert!(
            !state
                .transcript
                .messages
                .iter()
                .any(|message| matches!(message, ChatMessage::User(text) if text == visible))
        );
    }

    #[test]
    #[ignore = "runtime dispatch fence replaces TUI admission fence"]
    fn unrelated_submission_rejection_does_not_restore_queued_fence() {
        let (action_tx, action_rx) = mpsc::unbounded();
        let mut state = AppState::new(
            action_tx.clone(),
            "test".to_string(),
            "mock".to_string(),
            "/tmp".to_string(),
        );
        queue_text(&mut state, "queued prompt");
        assert_eq!(
            dispatch_next_queued_user_message(&mut state, &action_tx),
            QueuedDispatch::Started
        );
        assert!(matches!(
            action_rx.try_recv(),
            Ok(UserAction::SubmitQueued { prompt, .. })
                if prompt == "queued prompt"
        ));
        let pending = bridge::PendingWorkflowNotifications::new();
        let theme = Theme::named(ThemeName::Dark);
        let mut textarea = TextArea::default();
        let mut vim = VimState::new(false);
        let mut presentation = test_presentation();

        handle_runtime_event(
            TuiEvent::SubmissionRejected {
                routing_refusal: false,
                token: None,
                reset_turn: true,
                queued_id: Some(u64::MAX),
                prompt: "other prompt".to_string(),
                bindings: MentionBindings::default(),
                images: Vec::new(),
                message: "other rejection".to_string(),
            },
            &mut state,
            &action_tx,
            &pending,
            &mut textarea,
            &mut vim,
            &theme,
            &mut presentation,
        );

        assert!(state.queued_submission_in_flight());
        assert_eq!(textarea_text(&textarea), "other prompt");
    }

    #[test]
    fn a_shared_draft_keeps_its_metadata_until_a_new_session() {
        use crate::composer_images::ComposerImageState;
        use crate::surface_projection::{SurfaceProjectionState, test_surface_cursor};
        use orca_core::conversation::{ImageDetail, ImageInput, ImageSource};

        let (actions, _sent) = mpsc::unbounded();
        let root = std::env::temp_dir();
        let mut state = AppState::new(
            actions.clone(),
            "test".into(),
            "mock".into(),
            root.display().to_string(),
        );
        let theme = Theme::named(ThemeName::Dark);
        let mut vim = VimState::new(false);
        let pending = bridge::PendingWorkflowNotifications::new();
        let mut presentation = test_presentation();
        let mention = "@draft.txt";
        let paste = "[Pasted Content 1001 chars]";
        let image = ImageInput {
            source: ImageSource::Url {
                url: "https://example.com/draft.png".into(),
            },
            detail: ImageDetail::High,
        };
        let (draft, images) =
            ComposerImageState::attach_inputs(&format!("{mention} {paste}"), vec![image.clone()]);
        let bindings = MentionBindings::from_bindings(
            &draft,
            vec![MentionBinding {
                start: 0,
                end: mention.len(),
                visible: mention.into(),
                target: MentionTarget::File {
                    root,
                    path: "draft.txt".into(),
                    kind: MentionFileKind::File,
                },
            }],
        );
        let pastes = vec![(paste.into(), "draft paste".into())];
        state.mention_bindings = bindings.clone();
        state.pending_pastes = pastes.clone();
        state.composer_images.restore(images);
        let mut textarea = make_textarea_with_text(&draft, &vim, &theme);
        let projection = |seq, session: &str, title: &str| {
            Box::new(SurfaceProjectionState {
                cursor: test_surface_cursor(seq),
                session_id: Some(session.into()),
                title: title.into(),
                usage_revision: 1,
                usage: Default::default(),
                context_revision: 1,
                context_used_tokens: 0,
                context_limit_tokens: 0,
                workflow_tasks: Vec::new(),
                current_goal: None,
                foreground_operation_id: None,
                recoverable_operation_id: None,
                goal_presentation: None,
                session_presentation: None,
                mcp_catalog: Default::default(),
            })
        };
        let mut handle = |event, state: &mut AppState, textarea: &mut TextArea| {
            handle_runtime_event(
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

        for (event, task, title) in [
            (
                TuiEvent::ChildProjectionReset {
                    task_id: "agent".into(),
                    main_status: None,
                    projection: projection(1, "agent-session", "Agent"),
                    input_context: None,
                },
                Some("agent"),
                "Agent",
            ),
            (
                TuiEvent::ReturnedMainProjection(projection(2, "main-session", "Main"), None),
                None,
                "Main",
            ),
            (
                TuiEvent::SessionProjectionReset(projection(3, "main-session", "Rebuilt main")),
                None,
                "Rebuilt main",
            ),
        ] {
            handle(event, &mut state, &mut textarea);
            assert_eq!(state.conversation_target().task_id(), task);
            assert_eq!(state.surface_session.title(), Some(title));
            assert_eq!(textarea_text(&textarea), draft, "{title}");
            assert_eq!(state.mention_bindings, bindings, "{title}");
            assert_eq!(state.pending_pastes, pastes, "{title}");
            assert_eq!(
                ComposerImageState::image_inputs(
                    &state.composer_images.attachments_for_text(&draft)
                ),
                [image.clone()],
                "{title}"
            );
        }

        handle(TuiEvent::NewSessionStarted, &mut state, &mut textarea);
        assert!(textarea_text(&textarea).is_empty());
        assert!(state.mention_bindings.is_empty());
        assert!(state.pending_pastes.is_empty());
        assert!(
            state
                .composer_images
                .attachments_for_text(&draft)
                .is_empty()
        );
    }

    #[test]
    fn a_late_refusal_is_added_after_a_newer_draft() {
        use crate::composer_images::ComposerImageState;
        use orca_core::conversation::{ImageDetail, ImageInput, ImageSource};

        let (actions, sent) = mpsc::unbounded();
        let mut state = AppState::new(actions.clone(), "test".into(), "mock".into(), "/tmp".into());
        let theme = Theme::named(ThemeName::Dark);
        let mut vim = VimState::new(false);
        let newer = "@newer 猫 [Pasted Content 1001 chars]";
        let older = "@older";
        let binding = |text: &str, name: &str| {
            MentionBindings::from_bindings(
                text,
                vec![MentionBinding {
                    start: 0,
                    end: name.len(),
                    visible: name.into(),
                    target: MentionTarget::File {
                        root: std::env::temp_dir(),
                        path: name[1..].into(),
                        kind: MentionFileKind::File,
                    },
                }],
            )
        };
        let image = |name: &str| ImageInput {
            source: ImageSource::Url {
                url: format!("https://example.com/{name}.png"),
            },
            detail: ImageDetail::High,
        };
        let (visible, images) = ComposerImageState::attach_inputs(newer, vec![image("newer")]);
        let (_, returned) = ComposerImageState::attach_inputs(older, vec![image("older")]);
        let mut textarea = make_textarea_with_text(&visible, &vim, &theme);
        state.composer_images.restore(images);
        state.mention_bindings = binding(&visible, "@newer");
        state.atomic_skill_tokens = state.mention_bindings.clone();
        let tokens = state.atomic_skill_tokens.clone();
        let pastes = vec![("[Pasted Content 1001 chars]".into(), "long paste".into())];
        state.pending_pastes = pastes.clone();
        state.push_message(ChatMessage::User("a newer submitted turn".into()));
        state.enter_running();
        let older_token = state.new_submit_token();
        let newer_token = state.new_submit_token();
        state.awaited_turn = Some(newer_token);

        handle_runtime_event(
            TuiEvent::SubmissionRejected {
                routing_refusal: false,
                token: Some(older_token),
                reset_turn: true,
                queued_id: None,
                prompt: older.into(),
                bindings: binding(older, older),
                images: returned,
                message: "late rejection".into(),
            },
            &mut state,
            &actions,
            &bridge::PendingWorkflowNotifications::new(),
            &mut textarea,
            &mut vim,
            &theme,
            &mut test_presentation(),
        );

        let combined = textarea_text(&textarea);
        assert_eq!(combined, format!("{visible}\n\n{older} [Image #2] "));
        assert_eq!(
            ComposerImageState::image_inputs(
                &state.composer_images.attachments_for_text(&combined)
            ),
            vec![image("newer"), image("older")]
        );
        let bindings = state.mention_bindings.bindings();
        assert_eq!(bindings.len(), 2);
        assert_eq!(bindings[0].start, 0);
        assert_eq!(bindings[1].start, visible.len() + 2);
        assert_eq!(state.atomic_skill_tokens, tokens);
        assert_eq!(state.pending_pastes, pastes);
        assert_eq!(state.status, AppStatus::Running);
        assert_eq!(state.awaited_turn, Some(newer_token));
        assert!(
            matches!(&state.transcript.messages[0], ChatMessage::User(text) if text == "a newer submitted turn")
        );
        assert!(sent.is_empty());
    }

    #[test]
    fn a_hand_back_is_a_notice_not_an_invalid_input_card() {
        let (actions, sent) = mpsc::unbounded();
        let mut state = AppState::new(actions.clone(), "test".into(), "mock".into(), "/tmp".into());
        let theme = Theme::named(ThemeName::Dark);
        let mut vim = VimState::new(false);
        let mut textarea = TextArea::default();
        let reason = crate::hosted_view::FINISHED_AGENT;
        handle_runtime_event(
            TuiEvent::RefusedElsewhere {
                prompt: Some("send to an ended agent".into()),
                bindings: MentionBindings::default(),
                images: Vec::new(),
                message: reason.into(),
            },
            &mut state,
            &actions,
            &bridge::PendingWorkflowNotifications::new(),
            &mut textarea,
            &mut vim,
            &theme,
            &mut test_presentation(),
        );
        assert_eq!(textarea_text(&textarea), "send to an ended agent");
        assert!(
            matches!(state.transcript.messages.as_slice(), [ChatMessage::System {text, ..}] if text == reason)
        );
        let frame = crate::test_support::frame_string(&mut state, 120, 40);
        assert!(frame.contains(reason), "{frame}");
        assert!(
            !frame.contains("Input was not accepted")
                && !frame.contains("Correct the input and submit it again."),
            "{frame}"
        );
        assert!(sent.is_empty());
    }

    #[test]
    fn submission_rejection_restores_prompt_to_composer() {
        let (action_tx, _action_rx) = mpsc::unbounded();
        let visible_prompt = "review @gone.txt [Image #1] ";
        let rejected_prompt = "review @gone.txt";
        let mut state = AppState::new(
            action_tx.clone(),
            "0.0.0-test".to_string(),
            "mock".to_string(),
            "/tmp".to_string(),
        );
        let bindings = MentionBindings::from_bindings(
            rejected_prompt,
            vec![MentionBinding {
                start: 7,
                end: 16,
                visible: "@gone.txt".to_string(),
                target: MentionTarget::File {
                    root: std::env::temp_dir(),
                    path: "gone.txt".to_string(),
                    kind: MentionFileKind::File,
                },
            }],
        );
        let mut images = crate::composer_images::ComposerImageState::default();
        let request = images.begin_paste().unwrap();
        let _ = images
            .complete_paste(
                request,
                "review @gone.txt",
                "review @gone.txt".len(),
                vec![crate::clipboard_image::ClipboardImagePayload {
                    media_type: "image/png".to_string(),
                    data: b"\x89PNG\r\n\x1a\nfixture".to_vec(),
                    width: 2,
                    height: 1,
                    source_name: None,
                }],
            )
            .unwrap();
        let attachments = images.attachments_for_text(visible_prompt);
        state.push_message(crate::transcript_state::ChatMessage::User(
            visible_prompt.to_string(),
        ));
        state.enter_running();
        let pending = bridge::PendingWorkflowNotifications::new();
        let theme = Theme::named(ThemeName::Dark);
        let mut vim_state = VimState::new(false);
        let mut textarea = TextArea::default();
        let mut presentation = TerminalPresentation::new(
            false,
            crate::terminal_presentation::TerminalPresentationProfile {
                osc9_supported: false,
                tmux_passthrough: false,
            },
        );

        handle_runtime_event(
            TuiEvent::SubmissionRejected {
                routing_refusal: false,
                token: None,
                reset_turn: true,
                queued_id: None,
                prompt: rejected_prompt.to_string(),
                bindings,
                images: attachments,
                message: "bound file is no longer available".to_string(),
            },
            &mut state,
            &action_tx,
            &pending,
            &mut textarea,
            &mut vim_state,
            &theme,
            &mut presentation,
        );

        assert_eq!(textarea_text(&textarea), visible_prompt);
        assert_eq!(state.mention_bindings.bindings().len(), 1);
        assert_eq!(
            state
                .composer_images
                .attachments_for_text(visible_prompt)
                .len(),
            1
        );
        assert_eq!(state.status, AppStatus::Idle);
    }

    #[test]
    fn a_follow_up_refused_elsewhere_comes_back_to_the_composer() {
        let (action_tx, _action_rx) = mpsc::unbounded();
        let mut state = AppState::new(
            action_tx.clone(),
            "test".to_string(),
            "mock".to_string(),
            "/tmp".to_string(),
        );
        state.enter_running();
        let pending = bridge::PendingWorkflowNotifications::new();
        let theme = Theme::named(ThemeName::Dark);
        let mut vim_state = VimState::new(false);
        let mut textarea = TextArea::default();
        let mut presentation = test_presentation();

        handle_runtime_event(
            TuiEvent::RefusedElsewhere {
                prompt: Some("more".to_string()),
                bindings: MentionBindings::default(),
                images: Vec::new(),
                message: "why".to_string(),
            },
            &mut state,
            &action_tx,
            &pending,
            &mut textarea,
            &mut vim_state,
            &theme,
            &mut presentation,
        );

        assert_eq!(textarea_text(&textarea), "more");
        assert_eq!(state.status, AppStatus::Running);
    }

    #[test]
    fn alarm_limit_notifies_the_terminal_on_a_visible_transition() {
        use orca_runtime::{AlarmHold, AlarmsView};
        let mut state = crate::test_support::test_state();
        let limit = TuiEvent::AlarmsUpdated(Some(AlarmsView {
            hold: Some(AlarmHold::Limit),
            ..AlarmsView::default()
        }));
        assert!(terminal_notification_for_event(&limit, &state).is_none());
        state.update(limit);
        let reached = TuiEvent::AlarmLimitReached;
        assert_eq!(
            terminal_notification_for_event(&reached, &state)
                .unwrap()
                .message(),
            "Alarms are held after 20 wakes without you."
        );
        state.panel_mode = crate::types::PanelMode::Agents;
        assert!(terminal_notification_for_event(&reached, &state).is_none());
        state.panel_mode = crate::types::PanelMode::Conversation;
        state.set_conversation_target(orca_core::conversation::ConversationTarget::subagent(
            "agent",
        ));
        assert!(terminal_notification_for_event(&reached, &state).is_none());
    }

    #[test]
    fn terminal_notification_for_event_matches_fixed_safe_matrix() {
        let (action_tx, _action_rx) = mpsc::unbounded();
        let state = AppState::new(
            action_tx,
            "test".to_string(),
            "mock".to_string(),
            "/tmp".to_string(),
        );

        let cases = [
            (
                TuiEvent::ApprovalNeeded {
                    key: interaction_key(TuiInteractionKind::Approval, "approval"),
                    tool: "secret-tool".to_string(),
                    target: Some("secret-target".to_string()),
                    preview: Some("secret-preview".to_string()),
                },
                "Approval required",
            ),
            (
                TuiEvent::PermissionApprovalNeeded {
                    key: interaction_key(TuiInteractionKind::Permission, "permission"),
                    tool: "secret-tool".to_string(),
                    target: Some("secret-target".to_string()),
                    preview: Some("secret-preview".to_string()),
                    permission_kind:
                        orca_runtime::runtime_permission::RuntimePermissionRequestKind::CapabilityBoundary,
                },
                "Permission approval required",
            ),
            (
                TuiEvent::UserInputRequested {
                    key: interaction_key(TuiInteractionKind::UserInput, "input"),
                    questionnaire: crate::protocol::TuiUserInputQuestionnaire::single(
                        "secret-question",
                        vec!["secret-choice".to_string()],
                    ),
                },
                "Input required",
            ),
            (
                TuiEvent::McpElicitationRequested {
                    key: interaction_key(TuiInteractionKind::McpElicitation, "mcp"),
                    server_name: "secret-server".to_string(),
                    mode: TuiMcpElicitationMode::Form,
                    message: "secret-message".to_string(),
                    url: Some("secret-url".to_string()),
                    requested_schema_json: Some("secret-schema".to_string()),
                },
                "MCP input required",
            ),
            (
                TuiEvent::SessionCompleted {
                    status: "success".to_string(),
                },
                "Task completed",
            ),
            (
                TuiEvent::SessionCompleted {
                    status: "verification_failed".to_string(),
                },
                "Task verification_failed",
            ),
            (
                TuiEvent::WorkflowNotification {
                    id: "secret-id".to_string(),
                    prompt: "secret-prompt".to_string(),
                    status: "completed".to_string(),
                    summary: "secret-summary".to_string(),
                },
                "Workflow completed",
            ),
            (
                TuiEvent::WorkflowNotification {
                    id: "secret-id".to_string(),
                    prompt: "secret-prompt".to_string(),
                    status: "failed".to_string(),
                    summary: "secret-summary".to_string(),
                },
                "Workflow failed",
            ),
        ];

        for (event, expected) in cases {
            let notification = notification_message(&event, &state).expect("notification");
            assert_eq!(notification.message(), expected);
            for secret in [
                "secret-tool",
                "secret-target",
                "secret-preview",
                "secret-question",
                "secret-choice",
                "secret-server",
                "secret-message",
                "secret-url",
                "secret-schema",
                "secret-id",
                "secret-prompt",
                "secret-summary",
            ] {
                assert!(!notification.message().contains(secret));
            }
        }
        assert!(notification_message(&TuiEvent::Notice("ignored".to_string()), &state).is_none());
    }

    #[test]
    fn terminal_notification_for_event_skips_allowlisted_approval() {
        let (action_tx, _action_rx) = mpsc::unbounded();
        let mut state = AppState::new(
            action_tx,
            "test".to_string(),
            "mock".to_string(),
            "/tmp".to_string(),
        );
        state
            .approval_allowlist
            .insert(AppState::approval_key_target("bash", "cargo test"));

        let event = TuiEvent::ApprovalNeeded {
            key: interaction_key(TuiInteractionKind::Approval, "approval"),
            tool: "bash".to_string(),
            target: Some("cargo test".to_string()),
            preview: None,
        };

        assert!(terminal_notification_for_event(&event, &state).is_none());
    }

    #[test]
    fn report_delivery_notifies_an_unfocused_terminal_once_with_its_label() {
        use orca_runtime::schedules::delivery::DeliveryKind;

        let labels = ["Daily report", "Backup · failed", "CI · failed, now paused"];
        for (enabled, focused) in [(true, false), (true, true), (false, false)] {
            let mut state = crate::test_support::test_state();
            let (action_tx, _action_rx) = mpsc::unbounded();
            let pending = bridge::PendingWorkflowNotifications::new();
            let theme = Theme::named(ThemeName::Dark);
            let mut presentation = TerminalPresentation::new(
                enabled,
                crate::terminal_presentation::TerminalPresentationProfile {
                    osc9_supported: true,
                    tmux_passthrough: false,
                },
            );
            presentation.set_focused(focused);
            let mut textarea = TextArea::default();
            let mut vim = VimState::new(false);
            let mut alarm = crate::test_support::delivery("alarm", "Alarm due: check CI", None);
            alarm.kind = DeliveryKind::Alarm;
            let deliveries = labels
                .into_iter()
                .map(|label| crate::test_support::delivery(label, label, Some("Private body")));
            for delivery in deliveries.clone().chain(deliveries).chain([alarm]) {
                handle_runtime_event(
                    TuiEvent::Delivery(delivery),
                    &mut state,
                    &action_tx,
                    &pending,
                    &mut textarea,
                    &mut vim,
                    &theme,
                    &mut presentation,
                );
            }
            let mut bytes = Vec::new();
            presentation
                .write_pending(&mut bytes, AppStatus::Idle)
                .unwrap();
            let output = String::from_utf8(bytes).unwrap();
            for label in labels {
                assert_eq!(
                    output.matches(&format!("\x1b]9;{label}\x1b\\")).count(),
                    usize::from(enabled && !focused),
                    "{output:?}"
                );
            }
            assert!(!output.contains("Alarm due") && !output.contains("Private body"));
        }
    }

    #[test]
    fn handle_runtime_event_enqueues_only_when_presentation_is_unfocused() {
        for (focused, expected_pending) in [(true, 0), (false, 1)] {
            let (action_tx, _action_rx) = mpsc::unbounded();
            let mut state = AppState::new(
                action_tx.clone(),
                "test".to_string(),
                "mock".to_string(),
                "/tmp".to_string(),
            );
            state.enter_running();
            let pending = bridge::PendingWorkflowNotifications::new();
            let theme = Theme::named(ThemeName::Dark);
            let mut vim_state = VimState::new(false);
            let mut textarea = TextArea::default();
            let mut presentation = TerminalPresentation::new(
                true,
                crate::terminal_presentation::TerminalPresentationProfile {
                    osc9_supported: true,
                    tmux_passthrough: false,
                },
            );
            presentation.set_focused(focused);

            handle_runtime_event(
                TuiEvent::SessionCompleted {
                    status: "success".to_string(),
                },
                &mut state,
                &action_tx,
                &pending,
                &mut textarea,
                &mut vim_state,
                &theme,
                &mut presentation,
            );

            assert_eq!(presentation.pending_len_for_test(), expected_pending);
        }
    }

    #[test]
    fn new_session_started_clears_composer_without_resetting_projection() {
        let (action_tx, _action_rx) = mpsc::unbounded();
        let pending = bridge::PendingWorkflowNotifications::new();
        let theme = Theme::named(ThemeName::Dark);
        let mut presentation = test_presentation();
        let mut state = AppState::new(
            action_tx.clone(),
            "test".to_string(),
            "mock".to_string(),
            "/tmp".to_string(),
        );
        state.enter_running();
        let mut textarea = make_textarea_with_text("stale composer", &VimState::new(false), &theme);
        let mut vim = VimState::new(false);

        handle_runtime_event(
            TuiEvent::NewSessionStarted,
            &mut state,
            &action_tx,
            &pending,
            &mut textarea,
            &mut vim,
            &theme,
            &mut presentation,
        );

        assert!(textarea_text(&textarea).is_empty());
        assert_eq!(state.status, AppStatus::Running);
    }

    #[test]
    fn runtime_status_transitions_clear_pending_vim_commands_but_streaming_does_not() {
        let (action_tx, _action_rx) = mpsc::unbounded();
        let pending = bridge::PendingWorkflowNotifications::new();
        let theme = Theme::named(ThemeName::Dark);
        let mut presentation = test_presentation();
        let mut state = AppState::new(
            action_tx.clone(),
            "test".to_string(),
            "mock".to_string(),
            "/tmp".to_string(),
        );
        state.enter_running();
        let mut textarea = TextArea::from(["draft"]);
        let mut vim = VimState::new(true);
        vim.seed_pending_count_for_test();

        handle_runtime_event(
            TuiEvent::MessageDelta("streaming".to_string()),
            &mut state,
            &action_tx,
            &pending,
            &mut textarea,
            &mut vim,
            &theme,
            &mut presentation,
        );

        assert!(vim.has_pending_command_for_test());

        handle_runtime_event(
            TuiEvent::UserInputRequested {
                key: interaction_key(TuiInteractionKind::UserInput, "input"),
                questionnaire: crate::protocol::TuiUserInputQuestionnaire::single(
                    "question",
                    Vec::new(),
                ),
            },
            &mut state,
            &action_tx,
            &pending,
            &mut textarea,
            &mut vim,
            &theme,
            &mut presentation,
        );

        assert_eq!(state.status, AppStatus::WaitingUserInput);
        assert!(!vim.has_pending_command_for_test());
        vim.handle(
            ratatui_textarea::Input {
                key: ratatui_textarea::Key::Char('i'),
                ctrl: false,
                alt: false,
                shift: false,
            },
            &mut textarea,
            &theme,
        );
        assert_eq!(vim.mode, crate::vim::VimMode::Insert);
    }

    #[test]
    fn runtime_status_transition_flushes_pending_insert_escape_before_new_owner() {
        let (action_tx, _action_rx) = mpsc::unbounded();
        let pending = bridge::PendingWorkflowNotifications::new();
        let theme = Theme::named(ThemeName::Dark);
        let mut presentation = test_presentation();
        let mut state = AppState::new(
            action_tx.clone(),
            "test".to_string(),
            "mock".to_string(),
            "/tmp".to_string(),
        );
        state.enter_running();
        let started = Instant::now();
        let mut vim =
            VimState::with_insert_escape(true, Some(VimInsertEscapeSequence::parse("jj").unwrap()));
        vim.mode = crate::vim::VimMode::Insert;
        let mut textarea = TextArea::from(["draft"]);
        textarea.move_cursor(CursorMove::End);
        vim.handle_at(vim_insert_input('j'), &mut textarea, &theme, started);

        handle_runtime_event(
            TuiEvent::UserInputRequested {
                key: interaction_key(TuiInteractionKind::UserInput, "input"),
                questionnaire: crate::protocol::TuiUserInputQuestionnaire::single(
                    "question",
                    Vec::new(),
                ),
            },
            &mut state,
            &action_tx,
            &pending,
            &mut textarea,
            &mut vim,
            &theme,
            &mut presentation,
        );

        assert_eq!(textarea_text(&textarea), "draftj");
        assert!(!vim.has_pending_insert_escape_for_test());
        assert_eq!(state.status, AppStatus::WaitingUserInput);
    }

    #[test]
    fn idle_workflow_auto_submission_clears_pending_vim_command() {
        let (action_tx, action_rx) = mpsc::unbounded();
        let pending = bridge::PendingWorkflowNotifications::new();
        let theme = Theme::named(ThemeName::Dark);
        let mut presentation = test_presentation();
        let mut state = AppState::new(
            action_tx.clone(),
            "test".to_string(),
            "mock".to_string(),
            "/tmp".to_string(),
        );
        state
            .pending_workflow_notifications
            .push_back(PendingWorkflowNotification {
                id: "workflow-1".to_string(),
                prompt: "internal workflow".to_string(),
            });
        let mut textarea = TextArea::from(["draft"]);
        let mut vim = VimState::new(true);
        vim.seed_pending_count_for_test();

        handle_runtime_event(
            TuiEvent::Notice("wake".to_string()),
            &mut state,
            &action_tx,
            &pending,
            &mut textarea,
            &mut vim,
            &theme,
            &mut presentation,
        );

        assert_eq!(state.status, AppStatus::Running);
        assert!(!vim.has_pending_command_for_test());
        assert!(matches!(
            action_rx.try_recv(),
            Ok(UserAction::SubmitWorkflowNotification(notification))
                if notification.id == "workflow-1"
        ));
    }
}
