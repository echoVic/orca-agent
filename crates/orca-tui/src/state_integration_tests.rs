use super::*;
use crate::protocol::{
    PendingWorkflowNotification, TuiEvent, TuiInteractionKey, TuiInteractionKind, UserAction,
};
use crate::surface_projection::SurfaceProjectionState;
use crate::transcript_state::ChatMessage;
use crate::viewport_state::CopyNotice;
use orca_core::conversation::ConversationTarget;
use orca_core::plan_types::PlanStatus;
use orca_core::task_types::{TaskLifetime, TaskStatus, TaskType};

fn inserted_source_line<'a>(
    lines: &'a [ratatui::text::Line<'static>],
    source: &str,
) -> &'a ratatui::text::Line<'static> {
    lines
        .iter()
        .find(|line| {
            line.to_string().contains(source)
                // The diff rail (`    │ `) always leads a diff line now, so the
                // "+ " added-line gutter marker can be any later span, not just the first.
                && line.spans.iter().any(|span| span.content.ends_with("+ "))
        })
        .unwrap_or_else(|| panic!("inserted source line containing {source:?}"))
}

fn normalized_source_spans(
    spans: &[ratatui::text::Span<'_>],
) -> crate::syntax_highlight::StyledSourceLine {
    let mut output: crate::syntax_highlight::StyledSourceLine = Vec::new();
    for span in spans {
        let mut style = span.style;
        style.bg = None;
        if let Some(previous) = output.last_mut()
            && previous.style == style
        {
            previous.content.to_mut().push_str(span.content.as_ref());
            continue;
        }
        output.push(ratatui::text::Span::styled(span.content.to_string(), style));
    }
    output
}

fn state() -> AppState {
    let (tx, _rx) = mpsc::unbounded();
    AppState::new(
        tx,
        "0.0.0-test".to_string(),
        "mock".to_string(),
        "/tmp".to_string(),
    )
}

#[test]
fn shift_tab_refusal_preserves_the_running_side_and_agent() {
    for visiting in [false, true] {
        let fixture = crate::hosted_child::live_child_for_test::ViewOnChild::start();
        if !visiting {
            fixture.view.handle(
                crate::hosted_child::HostedChildAction::Return,
                &fixture.control,
            );
            fixture.view.set_side_active(true);
        }
        let (actions, source) = mpsc::unbounded();
        let (sender, events) = mpsc::unbounded();
        let (_dispatcher, _commands) = crate::action_dispatcher::TuiActionDispatcher::spawn(
            source,
            sender,
            fixture.control.clone(),
            4,
            4,
        )
        .unwrap();
        let mut state = state();
        if visiting {
            state.set_conversation_target(ConversationTarget::subagent("agent"));
        }
        state.approval_mode = orca_core::approval_types::ApprovalMode::Suggest;
        state.enter_running();
        state.update(TuiEvent::MessageDelta("still writing\n".into()));
        let tail = state.transcript.assistant_stream_tail.expect("open tail");
        let dialog = crate::user_input_dialog::UserInputDialog::new(
            crate::protocol::TuiUserInputQuestionnaire::single("which?", vec![]),
        );
        crate::key_event_actions::handle_key_event_preflight(
            crossterm::event::KeyEvent::new(
                crossterm::event::KeyCode::BackTab,
                crossterm::event::KeyModifiers::SHIFT,
            ),
            &mut state,
            &crate::test_support::test_run_config(),
            &actions,
            &mut crate::vim::VimState::new(false),
            false,
            || Ok(()),
        )
        .unwrap();
        state.user_input_dialog = Some(dialog.clone());
        state.update(
            events
                .recv_timeout(std::time::Duration::from_secs(2))
                .unwrap(),
        );
        assert_eq!(state.status, AppStatus::Running);
        assert_eq!(state.user_input_dialog, Some(dialog));
        state.update(TuiEvent::MessageDelta("more\n".into()));
        assert!(
            matches!(&state.transcript.messages[tail], ChatMessage::Assistant(text) if text.contains("still writing\nmore"))
        );
        assert_eq!(state.transcript.assistant_stream_tail, Some(tail));
        let place = if visiting {
            "an agent's conversation"
        } else {
            "a side conversation"
        };
        let sentence = format!("this command is unavailable in {place}; return to main first");
        assert!(format!("{:?}", state.transcript.messages.last()).contains(&sentence));
        fixture.shutdown();
    }
}

/// Matches `ui.rs`'s test `tool_call` helper field-for-field.
fn tool_call(
    name: &str,
    target: Option<&str>,
    status: &str,
    output: Option<&str>,
    expanded: bool,
) -> ChatMessage {
    ChatMessage::ToolCall {
        id: "call-1".to_string(),
        name: name.to_string(),
        target: target.map(str::to_string),
        status: status.to_string(),
        output: output.map(str::to_string),
        diff: None,
        kind: None,
        expanded,
    }
}

fn recap_source(next_seq: u64) -> orca_runtime::recap::RecapSourceFence {
    let cursor = crate::surface_projection::test_surface_cursor(next_seq);
    orca_runtime::recap::RecapSourceFence {
        marker: orca_runtime::recap::RecapContentMarker {
            thread_id: cursor.thread_id.clone(),
            incarnation: cursor.incarnation.clone(),
            completed_user_operations: 1,
            evidence_digest: orca_runtime::surface::Sha256Digest::digest(format!("{next_seq}")),
        },
        cursor,
    }
}

#[test]
fn child_focus_is_not_eligible_for_automatic_recap() {
    let mut state = state();
    let now = std::time::Instant::now();
    state.status = AppStatus::Idle;
    state.last_completed_at = Some(now - AppState::AUTO_RECAP_QUIET_PERIOD);
    assert!(state.can_request_auto_recap(now));

    state.set_conversation_target(ConversationTarget::subagent("child-1"));
    assert!(!state.can_request_auto_recap(now));
}

#[test]
fn recap_accepts_only_the_matching_attachment_and_content_marker() {
    let mut state = state();
    let attachment = crate::protocol::SessionAttachmentId::new(1);
    state.active_session_attachment = Some(attachment);
    let source = recap_source(1);
    state.update(TuiEvent::RecapPending {
        request_id: orca_runtime::recap::RecapRequestId(7),
        attachment,
        source: source.clone(),
        trigger: orca_runtime::recap::RecapTrigger::Manual,
    });
    state.update(TuiEvent::RecapReady {
        request_id: orca_runtime::recap::RecapRequestId(7),
        attachment,
        source: source.clone(),
        text: "ready".to_string(),
        usage: orca_runtime::recap::RecapUsage::Cached,
    });
    assert!(matches!(
        state.recap,
        crate::types::RecapState::Ready { .. }
    ));

    state.update(TuiEvent::SettingsUpdated {
        model: "model".to_string(),
        reasoning_effort: orca_core::config::ReasoningEffort::High,
        approval_mode: ApprovalMode::FullAuto,
    });
    assert!(matches!(
        state.recap,
        crate::types::RecapState::Ready { .. }
    ));

    state.update(TuiEvent::RecapPending {
        request_id: orca_runtime::recap::RecapRequestId(8),
        attachment,
        source: source.clone(),
        trigger: orca_runtime::recap::RecapTrigger::Manual,
    });
    let mut stale = source;
    stale.marker.evidence_digest = orca_runtime::surface::Sha256Digest::digest("new");
    state.update(TuiEvent::RecapReady {
        request_id: orca_runtime::recap::RecapRequestId(8),
        attachment,
        source: stale,
        text: "stale".to_string(),
        usage: orca_runtime::recap::RecapUsage::Cached,
    });
    assert!(matches!(
        state.recap,
        crate::types::RecapState::Pending { .. }
    ));
}

#[test]
fn recap_failure_is_visible_only_for_manual_trigger_and_never_enters_transcript() {
    let mut state = state();
    let attachment = crate::protocol::SessionAttachmentId::new(1);
    state.active_session_attachment = Some(attachment);
    let source = recap_source(2);
    state.update(TuiEvent::RecapPending {
        request_id: orca_runtime::recap::RecapRequestId(9),
        attachment,
        source: source.clone(),
        trigger: orca_runtime::recap::RecapTrigger::Automatic,
    });
    state.update(TuiEvent::RecapFailed {
        request_id: orca_runtime::recap::RecapRequestId(9),
        attachment,
        source: source.clone(),
        message: "quiet failure".to_string(),
    });
    assert!(matches!(state.recap, crate::types::RecapState::Hidden));
    assert!(state.transcript.messages.is_empty());

    state.update(TuiEvent::RecapPending {
        request_id: orca_runtime::recap::RecapRequestId(10),
        attachment,
        source: source.clone(),
        trigger: orca_runtime::recap::RecapTrigger::Manual,
    });
    state.update(TuiEvent::RecapFailed {
        request_id: orca_runtime::recap::RecapRequestId(10),
        attachment,
        source,
        message: "manual failure".to_string(),
    });
    assert!(matches!(
        state.recap,
        crate::types::RecapState::Failed { .. }
    ));
    assert!(state.transcript.messages.is_empty());
}

fn pending_recap(
    state: &mut AppState,
    request_id: u64,
    trigger: orca_runtime::recap::RecapTrigger,
) -> orca_runtime::recap::RecapSourceFence {
    let attachment = crate::protocol::SessionAttachmentId::new(1);
    state.active_session_attachment = Some(attachment);
    let source = recap_source(request_id);
    state.update(TuiEvent::RecapPending {
        request_id: orca_runtime::recap::RecapRequestId(request_id),
        attachment,
        source: source.clone(),
        trigger,
    });
    source
}

#[test]
fn a_manual_recap_opens_in_full_and_an_automatic_one_stays_in_the_strip() {
    for (trigger, opened) in [
        (orca_runtime::recap::RecapTrigger::Manual, true),
        (orca_runtime::recap::RecapTrigger::Automatic, false),
    ] {
        let mut state = state();
        let source = pending_recap(&mut state, 3, trigger);
        state.update(TuiEvent::RecapReady {
            request_id: orca_runtime::recap::RecapRequestId(3),
            attachment: crate::protocol::SessionAttachmentId::new(1),
            source,
            text: "done".to_string(),
            usage: orca_runtime::recap::RecapUsage::Cached,
        });
        assert_eq!(
            state.transcript.messages.len(),
            usize::from(opened),
            "{trigger:?}"
        );
    }
}

#[test]
fn a_skipped_manual_recap_says_why_and_a_skipped_automatic_one_goes_away() {
    let skipped = |reason| TuiEvent::RecapSkipped {
        request_id: orca_runtime::recap::RecapRequestId(4),
        attachment: crate::protocol::SessionAttachmentId::new(1),
        reason,
    };

    let mut app = state();
    app.recap = crate::types::RecapState::Requested;
    app.update(skipped(orca_runtime::recap::RecapSkipReason::EmptyEvidence));
    assert_eq!(
        app.recap,
        crate::types::RecapState::Notice("nothing to recap yet".to_string())
    );

    let mut app = state();
    pending_recap(&mut app, 4, orca_runtime::recap::RecapTrigger::Manual);
    app.update(skipped(orca_runtime::recap::RecapSkipReason::Cancelled));
    assert_eq!(app.recap, crate::types::RecapState::Hidden);

    let mut app = state();
    pending_recap(&mut app, 4, orca_runtime::recap::RecapTrigger::Automatic);
    app.update(skipped(orca_runtime::recap::RecapSkipReason::EmptyEvidence));
    assert_eq!(app.recap, crate::types::RecapState::Hidden);

    // A skip for some other request leaves the one in flight alone.
    let mut app = state();
    pending_recap(&mut app, 5, orca_runtime::recap::RecapTrigger::Manual);
    app.update(skipped(orca_runtime::recap::RecapSkipReason::EmptyEvidence));
    assert!(matches!(
        app.recap,
        crate::types::RecapState::Pending { .. }
    ));
    assert!(app.transcript.messages.is_empty());
}

#[test]
fn switching_between_main_and_a_side_conversation_drops_the_recap() {
    let mut state = state();
    pending_recap(&mut state, 6, orca_runtime::recap::RecapTrigger::Manual);
    let side = |active| TuiEvent::SideConversationChanged {
        active,
        available: true,
        parent_thread_id: "main-thread".to_string(),
        parent_title: "Main".to_string(),
        parent_status: crate::types::SideParentStatus::Idle,
    };
    state.update(side(false));
    assert!(matches!(
        state.recap,
        crate::types::RecapState::Pending { .. }
    ));
    state.update(side(true));
    assert_eq!(state.recap, crate::types::RecapState::Hidden);
}

#[test]
fn automatic_recap_waits_for_background_work_and_an_empty_strip() {
    let mut state = state();
    let now = std::time::Instant::now();
    state.status = AppStatus::Idle;
    state.last_completed_at = Some(now - AppState::AUTO_RECAP_QUIET_PERIOD);
    assert!(state.can_request_auto_recap(now));

    state.apply_workflow_tasks_for_test(vec![workflow_task_summary("wf-1", "running")]);
    assert!(!state.can_request_auto_recap(now));
    state.apply_workflow_tasks_for_test(Vec::new());
    assert!(state.can_request_auto_recap(now));

    state.recap = crate::types::RecapState::Notice("shown".to_string());
    assert!(!state.can_request_auto_recap(now));
    state.recap = crate::types::RecapState::Hidden;

    state.side_conversation_visible = true;
    assert!(!state.can_request_auto_recap(now));
}

#[test]
fn startup_warnings_are_announced_once_per_session() {
    let mut state = state();
    let warning = "Shell unavailable in auto-edit mode".to_string();

    state.update(TuiEvent::StartupWarning(warning.clone()));
    state.update(TuiEvent::StartupWarning(warning.clone()));

    assert_eq!(
        state
            .transcript
            .messages
            .iter()
            .filter(
                |message| matches!(message, ChatMessage::System { text, .. } if text == &warning)
            )
            .count(),
        1
    );

    state.reset_session_projection();
    state.update(TuiEvent::StartupWarning(warning.clone()));
    assert!(
        matches!(state.transcript.messages.as_slice(), [ChatMessage::System { text, .. }] if text == &warning)
    );
}

fn queued(text: &str) -> crate::queued_input::QueuedUserMessage {
    crate::queued_input::QueuedUserMessage::from_composer(
        text.to_string(),
        Vec::new(),
        orca_runtime::mentions::MentionBindings::default(),
    )
    .unwrap()
}

#[test]
#[ignore = "runtime queue projection replaces local lifecycle reset"]
fn conversation_replacement_resets_all_queued_follow_up_state() {
    for clear in [false, true] {
        let mut state = state();
        state.enqueue_user_message(queued("in flight")).unwrap();
        state.set_status(AppStatus::Idle);
        state
            .begin_next_queued_message()
            .expect("seed in-flight queued submission");
        state.enqueue_user_message(queued("queued")).unwrap();
        state.suspend_queued_follow_up_autosend();
        state.report_queued_input_error("full".to_string());

        if clear {
            state.clear_messages();
        } else {
            state.replace_messages([ChatMessage::System {
                text: "replacement".to_string(),
                expanded: false,
            }]);
        }

        assert!(state.queued_pending_visible_text().is_empty());
        assert!(!state.queued_submission_in_flight());
        assert!(state.queued_autosend_enabled());
        assert!(state.queued_input_error().is_none());
        assert!(!state.queued_follow_up_pending_or_in_flight());

        state.enqueue_user_message(queued("after reset")).unwrap();
        state.set_status(AppStatus::Idle);
        state.begin_next_queued_message().unwrap();
        assert_eq!(state.queued_in_flight_id(), Some(1));
    }
}

#[test]
fn approval_closes_search_but_preserves_query() {
    let mut state = state();
    state.open_transcript_search();
    state.replace_transcript_search_query("target");
    state.update(TuiEvent::ApprovalNeeded {
        key: interaction_key(TuiInteractionKind::Approval, "approval"),
        tool: "bash".to_string(),
        target: None,
        preview: None,
    });

    assert!(!state.transcript.search.open);
    assert_eq!(state.transcript.search.query(), "target");
}

#[test]
fn fresh_app_state_has_default_syntax_highlight_state() {
    let state = state();

    assert!(state.workspace_git.is_none());
    assert!(state.syntax_workspace_root_for_test().is_none());
    assert_eq!(
        state.syntax_theme_for_test(),
        crate::syntax_highlight::SyntaxTheme::OneHalfDark
    );
    assert_eq!(
        state.syntax_color_level_for_test(),
        crate::terminal_capabilities::TerminalColorLevel::TrueColor
    );
    assert!(!state.edit_highlight_runtime_started_for_test());
    assert!(state.edit_highlights.applied().is_empty());
}

fn interaction_key(kind: TuiInteractionKind, id: &str) -> TuiInteractionKey {
    TuiInteractionKey::new(
        orca_core::cancel::OperationIdAllocator::new().allocate(),
        id,
        kind,
    )
}

fn dummy_selection() -> crate::selection::TranscriptSelection {
    let pos = crate::selection::SelectionPos { row: 0, col: 0 };
    let end = crate::selection::SelectionPos { row: 1, col: 3 };
    crate::selection::TranscriptSelection {
        anchor: pos,
        head: end,
        dragging: false,
        granularity: crate::selection::SelectionGranularity::Cell,
        origin: (pos, end),
    }
}

#[test]
fn transcript_mutations_invalidate_the_selection_only_when_rows_can_shift() {
    let mut state = state();
    state.push_message(ChatMessage::System {
        text: "one".to_string(),
        expanded: false,
    });
    state.push_message(ChatMessage::System {
        text: "two".to_string(),
        expanded: false,
    });
    state.push_message(ChatMessage::System {
        text: "three".to_string(),
        expanded: false,
    });

    // Appending and rewriting the TAIL keep the selection: earlier rows
    // cannot move.
    state.viewport.selection = Some(dummy_selection());
    state.push_message(ChatMessage::System {
        text: "four".to_string(),
        expanded: false,
    });
    assert!(state.viewport.selection.is_some());
    state.touch_message(state.transcript.messages.len() - 1);
    assert!(state.viewport.selection.is_some());

    // Rewriting a non-tail message can change its height: cleared.
    state.touch_message(1);
    assert_eq!(state.viewport.selection, None);

    // Removing messages shifts rows: cleared.
    state.viewport.selection = Some(dummy_selection());
    state.truncate_messages(3);
    assert_eq!(state.viewport.selection, None);

    state.viewport.selection = Some(dummy_selection());
    state.retain_messages(
        |message| !matches!(message, ChatMessage::System { text, .. } if text == "two"),
    );
    assert_eq!(state.viewport.selection, None);

    // A retain that keeps everything moves nothing: selection survives.
    state.viewport.selection = Some(dummy_selection());
    state.retain_messages(|_| true);
    assert!(state.viewport.selection.is_some());

    state.viewport.selection = Some(dummy_selection());
    state.clear_messages();
    assert_eq!(state.viewport.selection, None);
}

#[test]
fn history_loaded_replaces_legacy_prefix_and_freezes_snapshot() {
    let mut state = state();
    state.push_message(ChatMessage::User("legacy".to_string()));

    state.update(TuiEvent::HistoryLoaded {
        agent_lines: Default::default(),
        messages: vec![
            ChatMessage::User("restored".to_string()),
            ChatMessage::Assistant("answer".to_string()),
        ],
        plan: Some((
            Some("resume plan".to_string()),
            vec![PlanItem {
                step: "continue".to_string(),
                status: PlanStatus::InProgress,
            }],
        )),
        label: "Resumed saved conversation.".to_string(),
    });

    assert!(matches!(
        state.transcript.messages.as_slice(),
        [
            ChatMessage::User(prompt),
            ChatMessage::Assistant(answer),
            ChatMessage::System { text: label, .. },
        ] if prompt == "restored"
            && answer == "answer"
            && label == "Resumed saved conversation."
    ));
    assert_eq!(
        state.transcript.finalized_count,
        state.transcript.messages.len()
    );
    // `flushed_count` must stay 0 in the fullscreen TUI: it counts messages
    // omitted from the live renderer, so setting it to the message count made
    // `live_start` skip the whole transcript and blanked the pane on switch.
    assert_eq!(state.transcript.flushed_count, 0);
    assert_eq!(
        state.current_plan().unwrap().0.as_deref(),
        Some("resume plan")
    );
    assert_eq!(state.status, AppStatus::Idle);
}

#[test]
fn new_session_started_resets_conversation_state_and_preserves_runtime_settings() {
    let mut state = state();
    state.push_message(ChatMessage::User("old prompt".to_string()));
    state.replace_plan_for_test(Some((
        Some("old plan".to_string()),
        vec![PlanItem {
            step: "old step".to_string(),
            status: PlanStatus::InProgress,
        }],
    )));
    state.update(TuiEvent::SurfaceProjectionSynced(Box::new(
        SurfaceProjectionState {
            cursor: crate::surface_projection::test_surface_cursor(1),
            session_id: Some("old-session".to_string()),
            title: "Old session".to_string(),
            usage_revision: 1,
            usage: UsageTotals {
                input_tokens: 42,
                ..UsageTotals::default()
            },
            context_revision: 1,
            context_used_tokens: 21,
            context_limit_tokens: 100,
            workflow_tasks: Vec::new(),
            current_goal: None,
            foreground_operation_id: None,
            recoverable_operation_id: None,
            goal_presentation: None,
            session_presentation: None,
            mcp_catalog: Default::default(),
        },
    )));
    state.approval_allowlist.insert("bash".to_string());
    state.model_name = "deepseek-v4-pro".to_string();
    state.reasoning_effort = orca_core::config::ReasoningEffort::High;
    state.approval_mode = ApprovalMode::FullAuto;
    state.history_cursor = Some(0);
    state.draft_before_history = Some("old draft".to_string());
    state.last_ctrl_c = Some(Instant::now());
    state.viewport.pending_clipboard_copy = Some("old selection".to_string());
    state.viewport.copy_notice = Some(CopyNotice {
        chars: 13,
        at: Instant::now(),
        local_only: false,
    });
    state.viewport.last_left_click = Some((Instant::now(), 1, 1, 1));
    state.viewport.composer_mouse_selecting = true;
    state.enter_running();

    state.update(TuiEvent::SessionProjectionReset(Box::new(
        SurfaceProjectionState {
            cursor: crate::surface_projection::test_surface_cursor(2),
            session_id: Some("019f8a00-0000-7000-8000-000000000123".to_string()),
            title: "New conversation".to_string(),
            usage_revision: 1,
            usage: UsageTotals::default(),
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
        },
    )));
    state.update(TuiEvent::NewSessionStarted);

    assert!(
        matches!(state.transcript.messages.as_slice(), [ChatMessage::System { text, expanded: false }] if text == "Started a new conversation.")
    );
    assert!(state.current_plan().is_none());
    assert_eq!(state.usage(), &UsageTotals::default());
    assert_eq!(state.context_used_tokens(), 0);
    assert_eq!(state.context_limit_tokens(), 0);
    assert!(state.approval_allowlist.is_empty());
    assert_eq!(state.status, AppStatus::Idle);
    assert_eq!(state.model_name, "deepseek-v4-pro");
    assert_eq!(
        state.reasoning_effort,
        orca_core::config::ReasoningEffort::High
    );
    assert_eq!(state.approval_mode, ApprovalMode::FullAuto);
    assert!(state.history_cursor.is_none());
    assert!(state.draft_before_history.is_none());
    assert!(state.last_ctrl_c.is_none());
    assert!(state.viewport.pending_clipboard_copy.is_none());
    assert!(state.viewport.copy_notice.is_none());
    assert!(state.viewport.last_left_click.is_none());
    assert!(!state.viewport.composer_mouse_selecting);
}

#[test]
fn surface_session_projection_updates_current_identity() {
    let mut state = state();

    state.update(TuiEvent::SurfaceProjectionSynced(Box::new(
        SurfaceProjectionState {
            cursor: crate::surface_projection::test_surface_cursor(1),
            session_id: Some("session-1".to_string()),
            title: "Auth investigation".to_string(),
            usage_revision: 1,
            usage: UsageTotals::default(),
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
        },
    )));

    assert_eq!(state.current_session_id(), Some("session-1"));
    assert_eq!(state.current_session_title(), Some("Auth investigation"));
}

fn workflow_task_summary(id: &str, name: &str) -> BackgroundTaskSummary {
    BackgroundTaskSummary {
        id: id.to_string(),
        parent_task_id: None,
        task_type: TaskType::Workflow,
        status: TaskStatus::Running,
        is_backgrounded: false,
        lifetime: TaskLifetime::Task,
        description: name.to_string(),
        created_at_ms: 1_000,
        sequence: 0,
        started_at_ms: Some(1_000),
        completed_at_ms: None,
        command: None,
        agent_type: None,
        server: None,
        tool: None,
        pending_tool_call: None,
        name: Some(name.to_string()),
        workflow_run_id: Some(format!("run-{id}")),
        phase_count: Some(1),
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
        publication_revision: None,
    }
}

mod agent_visit {
    use super::*;
    use crate::hosted_child::tests::{snapshot_with_child, with_streaming_main};
    use orca_runtime::runtime_host::RuntimeThreadHandle;
    use orca_runtime::surface::{SurfaceSnapshot, SurfaceTaskType, UnixMillis};

    fn parent_of_child() -> SurfaceSnapshot {
        let mut snapshot = snapshot_with_child(1, 5);
        snapshot.tasks[0].started_at = Some(UnixMillis::new(
            chrono::Utc::now().timestamp_millis() - 30_000,
        ));
        snapshot
    }

    fn apply_attached(state: &mut AppState, events: mpsc::Receiver<TuiEvent>) -> Option<u64> {
        let mut start = None;
        for event in events.try_iter() {
            let TuiEvent::Attached(attached) = event else {
                panic!("unfenced event")
            };
            if let TuiEvent::TurnStarted { started_at_ms, .. } = &attached.event {
                start = *started_at_ms;
            }
            state.update(attached.event);
        }
        start
    }

    fn focus(state: &mut AppState, id: &str, main: &SurfaceSnapshot, child: &SurfaceSnapshot) {
        let (sender, events) = mpsc::unbounded();
        crate::hosted_child::project_hosted_child_attached(
            id.into(),
            main,
            SurfaceProjectionState::from_surface_snapshot(child),
            crate::hosted_session::HostedConversation::from_snapshot(
                child,
                crate::hosted_session::HistoryTarget::Conversation,
                &SurfaceProjectionState::from_surface_snapshot(child),
            ),
            crate::protocol::SessionAttachmentId::new(2),
            &sender,
            None,
        )
        .unwrap();
        apply_attached(state, events);
        for event in crate::hosted_child::FocusedAgent::from_parent(id, main)
            .projection(child)
            .hydrate_open_streams()
        {
            state.update(event);
        }
    }

    fn return_to_main(
        state: &mut AppState,
        thread: &RuntimeThreadHandle,
        snapshot: &SurfaceSnapshot,
    ) -> Option<u64> {
        let (sender, events) = mpsc::unbounded();
        crate::hosted_child::project_returned_main(
            thread,
            snapshot,
            crate::protocol::SessionAttachmentId::new(1),
            &sender,
            &crate::operation_controller::TuiSurfaceTaskControl::new(),
            &std::sync::Arc::new(std::sync::Mutex::new(Default::default())),
        )
        .unwrap();
        let start = apply_attached(state, events);
        state.update(TuiEvent::ChildFocusChanged { task_id: None });
        start
    }

    fn assert_running_seconds(frame: &str, minimum: u64) {
        let seconds = frame
            .split_once("Running ")
            .and_then(|(_, tail)| tail.split_once('s'))
            .and_then(|(seconds, _)| seconds.parse::<u64>().ok());
        assert!(seconds.is_some_and(|value| value >= minimum), "{frame}");
    }

    fn assert_no_label(state: &AppState) {
        assert!(!state.transcript.messages.iter().any(|message| matches!(message, ChatMessage::System { text, .. } if text == "Inherited conversation context.")));
    }

    fn agent_notes(state: &AppState) -> Vec<&str> {
        state
            .transcript
            .messages
            .iter()
            .filter_map(|message| match message {
                ChatMessage::System { text, .. }
                    if text.starts_with("Delegating to") || text.starts_with("Agent ") =>
                {
                    Some(text.as_str())
                }
                _ => None,
            })
            .collect()
    }

    fn snapshot_update(state: &mut AppState, main: &SurfaceSnapshot) {
        state.update(TuiEvent::SurfaceProjectionSynced(Box::new(
            SurfaceProjectionState::from_surface_snapshot(main),
        )));
    }

    #[test]
    fn the_agent_on_screen_is_marked_in_the_dock() {
        with_streaming_main(|thread, mut main| {
            let mut state = state();
            let fixture = parent_of_child();
            main.tasks.extend(fixture.tasks);
            main.subagents.extend(fixture.subagents);
            snapshot_update(&mut state, &main);
            let mut child = snapshot_with_child(1, 5);
            child.tasks.clear();
            child.subagents.clear();
            focus(&mut state, "child", &main, &child);
            assert!(
                crate::test_support::frame_string(&mut state, 100, 40)
                    .contains("› child · running")
            );
            return_to_main(&mut state, thread, &main);
            assert!(state.agent_dock_selected_task_id.is_none());
            let frame = crate::test_support::frame_string(&mut state, 100, 40);
            assert!(
                frame.contains("child · running") && !frame.contains("› child"),
                "{frame}"
            );
        });
    }

    #[test]
    fn a_read_only_view_marks_its_agent() {
        let mut main = parent_of_child();
        main.tasks[0].status = orca_runtime::surface::SurfaceTaskStatus::Completed;
        main.subagents[0].status = orca_runtime::surface::SurfaceSubagentStatus::Completed;
        let mut child = main.clone();
        child.tasks.clear();
        child.subagents.clear();
        for projection in [
            None,
            Some(Box::new(SurfaceProjectionState::from_surface_snapshot(
                &child,
            ))),
        ] {
            let mut state = state();
            snapshot_update(&mut state, &main);
            assert!(
                !crate::test_support::frame_string(&mut state, 100, 40)
                    .contains("child · completed")
            );
            state.update(TuiEvent::FinishedChildProjection {
                task_id: "child".into(),
                main_status: crate::types::SideParentStatus::Idle,
                projection,
                closed_queue: None,
            });
            let frame = crate::test_support::frame_string(&mut state, 100, 40);
            assert!(
                frame.contains("› child · completed") && frame.contains("Agents 0 active"),
                "{frame}"
            );
            let mut tasks = crate::surface_projection::workflow_task_summaries(&main);
            let mut approval = tasks[0].clone();
            approval.status = orca_core::task_types::TaskStatus::ApprovalRequired;
            for index in 0..5 {
                approval.id = format!("approval-{index}");
                tasks.push(approval.clone());
            }
            state.update(TuiEvent::BackgroundTasksUpdated(tasks));
            let frame = crate::test_support::frame_string(&mut state, 100, 40);
            assert!(
                frame.contains("› child · completed"),
                "attention rows filled the dock: {frame}"
            );
            state.update(TuiEvent::ChildFocusChanged { task_id: None });
            assert!(state.agent_dock_selected_task_id.is_none());
            assert!(
                !crate::test_support::frame_string(&mut state, 100, 40)
                    .contains("child · completed")
            );
        }
    }

    #[test]
    fn an_agent_that_ends_on_screen_adds_nothing_to_its_own_conversation() {
        let mut state = state();
        let mut main = parent_of_child();
        snapshot_update(&mut state, &main);
        let mut child = main.clone();
        child.tasks.clear();
        child.subagents.clear();
        focus(&mut state, "child", &main, &child);
        main.tasks[0].status = orca_runtime::surface::SurfaceTaskStatus::Completed;
        state.update(TuiEvent::BackgroundTasksUpdated(
            crate::surface_projection::workflow_task_summaries(&main),
        ));
        assert!(agent_notes(&state).is_empty(), "{:?}", agent_notes(&state));
    }

    #[test]
    fn the_return_to_main_shows_what_its_agents_did_while_away() {
        with_streaming_main(|thread, mut main| {
            use orca_runtime::surface::{
                DisplayText, SurfaceItem, SurfaceItemId, SurfaceSubagentOwner,
            };
            let mut fixture = parent_of_child();
            let owner = main.foreground_operation.as_ref().unwrap();
            fixture.tasks[0].parent_operation = Some(owner.operation_id.clone());
            fixture.subagents[0].owner = SurfaceSubagentOwner::Generation {
                fence: owner.generations[0].fence.clone(),
            };
            main.items.push(SurfaceItem::AssistantMessage {
                id: SurfaceItemId::new(),
                turn_id: owner.agent_loop_turns[0].turn_id.clone(),
                text: DisplayText::new("owner's last item"),
                pinned: false,
                cut_short: None,
            });
            main.items.push(SurfaceItem::SystemMessage {
                id: SurfaceItemId::new(),
                content: DisplayText::new("after owner"),
                pinned: false,
                origin: orca_runtime::surface::SurfaceItemOrigin::RuntimeContext,
            });
            main.tasks.extend(fixture.tasks.clone());
            main.subagents.extend(fixture.subagents.clone());
            let mut state = state();
            focus(&mut state, "child", &main, &fixture);
            main.tasks.last_mut().unwrap().status =
                orca_runtime::surface::SurfaceTaskStatus::Completed;
            return_to_main(&mut state, thread, &main);
            assert_eq!(
                agent_notes(&state),
                ["Delegating to 1 agent", "Agent completed: child"]
            );
            assert_eq!(state.status, AppStatus::Running);
            assert!(state.transcript.messages.windows(4).any(|rows| matches!(rows, [ChatMessage::Assistant(before),ChatMessage::System{text:launch,..},ChatMessage::System{text:end,..}, ChatMessage::System{text:after,..}] if before == "owner's last item" && launch == "Delegating to 1 agent" && end == "Agent completed: child" && after == "after owner")), "{:?}", state.transcript.messages);
        });
    }

    #[test]
    fn a_visited_agent_shows_its_nested_end_live_and_when_reopened() {
        use orca_runtime::surface::{
            DisplayText, NonEmptyText, SequenceNumber, SurfaceSubagentId, SurfaceTaskId,
            SurfaceTaskStatus,
        };
        with_streaming_main(|thread, _| {
            let mut main = parent_of_child();
            let mut child = parent_of_child();
            let id = SurfaceTaskId::try_new("nested").unwrap();
            let agent = SurfaceSubagentId::try_new("agent-nested").unwrap();
            child.tasks[0].task_id = id.clone();
            child.tasks[0].description = DisplayText::new("nested");
            child.tasks[0].subagent_id = Some(agent.clone());
            child.subagents[0].task_id = id;
            child.subagents[0].subagent_id = agent;
            child.subagents[0].batch_id = NonEmptyText::try_new("nested-batch").unwrap();
            let mut state = state();
            snapshot_update(&mut state, &main);
            state.update(TuiEvent::ChildFocusChanged {
                task_id: Some("child".into()),
            });
            let mut empty = child.clone();
            empty.tasks.clear();
            empty.subagents.clear();
            focus(&mut state, "child", &main, &empty);
            child.cursor.next_seq = SequenceNumber::new(1);
            snapshot_update(&mut state, &child);
            main.tasks[0].status = SurfaceTaskStatus::Completed;
            state.update(TuiEvent::BackgroundTasksUpdated(
                crate::surface_projection::workflow_task_summaries(&main),
            ));
            child.tasks[0].status = SurfaceTaskStatus::Stopped;
            child.cursor.next_seq = SequenceNumber::new(2);
            snapshot_update(&mut state, &child);
            snapshot_update(&mut state, &child);
            let expected = ["Delegating to 1 agent", "Agent stopped: nested"];
            assert_eq!(agent_notes(&state), expected, "live child, not merged dock");
            return_to_main(&mut state, thread, &main);
            assert_eq!(
                agent_notes(&state),
                ["Delegating to 1 agent", "Agent completed: child"]
            );
            child
                .items
                .push(orca_runtime::surface::SurfaceItem::SystemMessage {
                    id: orca_runtime::surface::SurfaceItemId::new(),
                    content: DisplayText::new("child history"),
                    pinned: false,
                    origin: orca_runtime::surface::SurfaceItemOrigin::RuntimeContext,
                });
            focus(&mut state, "child", &main, &child);
            snapshot_update(&mut state, &child);
            assert_eq!(agent_notes(&state), expected, "reopened child");
            assert!(
                matches!(state.transcript.messages.as_slice(), [ChatMessage::System {text: first,..}, ChatMessage::System {text: launch,..}, ChatMessage::System {text: end,..}] if first == "child history" && launch == expected[0] && end == expected[1])
            );
        });
    }

    #[test]
    fn resume_side_close_and_return_seed_only_the_notices_already_shown() {
        use orca_runtime::surface::{SequenceNumber, SurfaceTaskStatus};
        with_streaming_main(|thread, _| {
            for route in ["resume", "side close", "agent return"] {
                let mut main = parent_of_child();
                let mut sibling = main.tasks[0].clone();
                sibling.task_id = orca_runtime::surface::SurfaceTaskId::try_new("ended").unwrap();
                sibling.subagent_id = None;
                sibling.status = SurfaceTaskStatus::Completed;
                sibling.description = orca_runtime::surface::DisplayText::new("earlier");
                main.tasks.push(sibling);
                let mut state = state();
                let projection = SurfaceProjectionState::from_surface_snapshot(&main);
                let (sender, events) = mpsc::unbounded();
                if route == "resume" {
                    state.update(TuiEvent::HistoryLoaded {
                        agent_lines: crate::subagent_lines::AnnouncedAgentLines::from_tasks(
                            &projection.workflow_tasks,
                        ),
                        messages: crate::surface_projection::history_messages_from_surface_snapshot(
                            &main,
                        ),
                        plan: None,
                        label: "Resumed saved conversation.".into(),
                    });
                } else {
                    state.side_conversation_visible = route == "side close";
                    crate::hosted_child::project_returned_main_with_label(
                        thread,
                        &main,
                        crate::protocol::SessionAttachmentId::new(1),
                        &sender,
                        &crate::operation_controller::TuiSurfaceTaskControl::new(),
                        &Default::default(),
                        (route == "side close").then_some("Inherited conversation context."),
                    )
                    .unwrap();
                    for event in events.try_iter() {
                        let event = event.into_test_payload();
                        if matches!(event, TuiEvent::ReturnedMainProjection(..)) {
                            state.update(event);
                            assert!(
                                agent_notes(&state).is_empty(),
                                "{route} wrote discarded rows"
                            );
                        } else {
                            state.update(event);
                        }
                    }
                    state.side_conversation_visible = false;
                }
                let baseline = [
                    "Delegating to 1 agent",
                    "Delegating to 1 agent",
                    "Agent completed: earlier",
                ];
                assert_eq!(agent_notes(&state), baseline, "{route} baseline");
                snapshot_update(&mut state, &main);
                assert_eq!(agent_notes(&state), baseline, "{route} repeated baseline");
                main.tasks[0].status = SurfaceTaskStatus::Stopped;
                main.cursor.next_seq = SequenceNumber::new(2);
                snapshot_update(&mut state, &main);
                assert_eq!(
                    agent_notes(&state),
                    [&baseline[..], &["Agent stopped: child"]].concat(),
                    "{route} new end"
                );
            }
        });
    }

    #[test]
    fn a_stopped_agent_is_announced_in_main() {
        use orca_runtime::surface::{SequenceNumber, SurfaceTaskStatus, TaskRevision};
        let mut main = parent_of_child();
        let mut state = state();
        state.set_status(AppStatus::Running);
        snapshot_update(&mut state, &main);
        main.cursor.next_seq = SequenceNumber::new(2);
        main.tasks[0].revision = TaskRevision::try_new(2).unwrap();
        main.tasks[0].status = SurfaceTaskStatus::Stopped;
        snapshot_update(&mut state, &main);
        assert_eq!(
            agent_notes(&state),
            ["Delegating to 1 agent", "Agent stopped: child"]
        );
        assert_eq!(state.status, AppStatus::Running);
        state.update(TuiEvent::ConversationReprojected {
            agent_lines: crate::subagent_lines::AnnouncedAgentLines::from_tasks(
                &SurfaceProjectionState::from_surface_snapshot(&main).workflow_tasks,
            ),
            messages: crate::surface_projection::history_messages_from_surface_snapshot(&main),
            plan: None,
        });
        assert_eq!(
            agent_notes(&state),
            ["Delegating to 1 agent", "Agent stopped: child"]
        );
        assert_eq!(state.status, AppStatus::Running);
    }

    #[test]
    fn a_rebuild_does_not_repeat_a_line() {
        with_streaming_main(|thread, _| {
            let mut main = parent_of_child();
            main.tasks[0].status = orca_runtime::surface::SurfaceTaskStatus::Completed;
            let mut state = state();
            for _ in 0..2 {
                focus(&mut state, "child", &main, &main);
                return_to_main(&mut state, thread, &main);
                snapshot_update(&mut state, &main);
                assert_eq!(
                    agent_notes(&state),
                    ["Delegating to 1 agent", "Agent completed: child"]
                );
            }
        });
    }

    #[test]
    fn an_agents_mcp_panel_keeps_mains_catalog_after_child_updates() {
        use orca_runtime::surface::{NonEmptyText, SurfaceMcpServer, SurfaceMcpServerStatus};
        let server = |name| SurfaceMcpServer {
            name: NonEmptyText::try_new(name).unwrap(),
            status: SurfaceMcpServerStatus::Disabled,
            prompts_error: None,
        };
        let mut main = parent_of_child();
        main.mcp_catalog.servers.push(server("main_archive"));
        let mut child = snapshot_with_child(1, 2);
        child.mcp_catalog.servers.push(server("child_archive"));
        let mut state = state();
        focus(&mut state, "child", &main, &child);
        state.update(TuiEvent::SurfaceProjectionSynced(Box::new(
            SurfaceProjectionState::from_surface_snapshot(&child),
        )));
        let mut config = crate::test_support::test_run_config();
        let shared = std::sync::Arc::new(std::sync::Mutex::new(config.clone()));
        let actions = state.event_tx.clone();
        for status in [AppStatus::Idle, AppStatus::Running] {
            state.set_status(status);
            crate::slash_command_actions::handle_slash_command(
                "/mcp",
                &mut config,
                &shared,
                &mut state,
                &actions,
            );
            let frame = crate::test_support::frame_string(&mut state, 120, 40);
            assert!(
                frame.contains("main_archive") && !frame.contains("child_archive"),
                "{frame}"
            );
            state.clear_command_surface();
        }
    }

    #[test]
    fn a_rebuilt_agent_view_uses_mains_status_for_quit_and_signals() {
        use crate::global_actions::{handle_global_shortcut, quit_on_termination_signal};
        use crate::shortcuts::GlobalShortcut;
        use orca_runtime::termination_signals::TerminationSignal;
        with_streaming_main(|_, main| {
            let mut state = state();
            let (send, actions) = mpsc::unbounded();
            focus(&mut state, "child", &main, &parent_of_child());
            assert_eq!(state.status, AppStatus::Idle);
            assert_eq!(state.main_behind_child, Some(SideParentStatus::Running));
            assert!(
                crate::test_support::frame_string(&mut state, 120, 40).contains("Main is running")
            );
            for signal in [TerminationSignal::Terminate, TerminationSignal::Hangup] {
                assert_eq!(
                    quit_on_termination_signal(signal, &mut state, &send),
                    signal.exit_code()
                );
                assert!(matches!(actions.try_recv(), Ok(UserAction::Interrupt)));
                assert!(matches!(actions.try_recv(), Ok(UserAction::Cancel)));
            }
            for status in [
                SideParentStatus::NeedsApproval,
                SideParentStatus::NeedsInput,
            ] {
                state.update(TuiEvent::SideParentStatusChanged(status));
                handle_global_shortcut(GlobalShortcut::Cancel, &mut state, &send, || Ok(()))
                    .unwrap();
                assert!(matches!(actions.try_recv(), Ok(UserAction::Interrupt)));
                assert!(state.last_ctrl_c.is_none());
            }
            state.update(TuiEvent::SideParentStatusChanged(SideParentStatus::Idle));
            handle_global_shortcut(GlobalShortcut::Cancel, &mut state, &send, || Ok(())).unwrap();
            assert!(actions.try_recv().is_err());
            assert!(
                crate::test_support::frame_string(&mut state, 120, 40)
                    .contains("Press Ctrl+C again to quit")
            );
        });
    }

    #[test]
    fn returning_from_an_agent_keeps_a_running_main_running() {
        with_streaming_main(|thread, mut snapshot| {
            let mut state = state();
            let mut main = parent_of_child();
            main.foreground_operation = snapshot.foreground_operation.clone();
            state.update(TuiEvent::TurnStarted {
                turn: 0,
                task: None,
                started_at_ms: None,
            });
            state.update(TuiEvent::MessageDelta("before".into()));
            state.update(TuiEvent::SurfaceProjectionSynced(Box::new(
                SurfaceProjectionState::from_surface_snapshot(&main),
            )));
            focus(&mut state, "child", &main, &snapshot);
            let admitted = snapshot
                .foreground_operation
                .as_ref()
                .unwrap()
                .agent_loop_turns[0]
                .admitted_main_task_id
                .clone()
                .unwrap();
            let mut timed_task = snapshot_with_child(1, 2).tasks.remove(0);
            timed_task.task_id = admitted;
            timed_task.task_type = SurfaceTaskType::MainSession;
            timed_task.subagent_id = None;
            timed_task.started_at = Some(UnixMillis::new(
                chrono::Utc::now().timestamp_millis() - 40_000,
            ));
            snapshot.tasks.push(timed_task);
            let stream = snapshot
                .assistant_streams
                .iter_mut()
                .find(|stream| stream.channel == orca_runtime::surface::AssistantChannel::Message)
                .unwrap();
            stream.text = orca_runtime::surface::DisplayText::new("before and during");
            stream.next_offset = orca_runtime::surface::ByteOffset::new(17);
            return_to_main(&mut state, thread, &snapshot);
            assert_eq!(state.status, AppStatus::Running);
            assert!(state.running_started_at.unwrap().elapsed().as_secs() >= 40);
            assert_eq!(state.main_behind_child, None);
            assert_no_label(&state);
            let frame = crate::test_support::frame_string(&mut state, 120, 40);
            assert_running_seconds(&frame, 40);
            assert!(
                frame.contains("before and during") && frame.contains("Esc interrupt"),
                "{frame}"
            );
            state.update(TuiEvent::MessageDelta(" and after\n".into()));
            state.update(TuiEvent::SessionCompleted {
                status: "success".into(),
            });
            let frame = crate::test_support::frame_string(&mut state, 120, 40);
            assert_eq!(
                frame.matches("before and during and after").count(),
                1,
                "{frame}"
            );
            assert_eq!(frame.matches("before and during").count(), 1, "{frame}");
        });
    }

    #[test]
    fn a_late_queue_update_cannot_revive_the_turn_restored_on_return() {
        with_streaming_main(|thread, snapshot| {
            let mut state = state();
            let mut running = crate::test_support::runtime_queue_running_the_first(&["queued"]);
            let turn = &snapshot
                .foreground_operation
                .as_ref()
                .unwrap()
                .generations
                .last()
                .unwrap()
                .logical_turn_id;
            running.items[0].client_user_message_id =
                orca_runtime::prompt_queue::ClientUserMessageId::parse(
                    turn.as_str().strip_prefix("turn_").unwrap(),
                )
                .unwrap();
            return_to_main(&mut state, thread, &snapshot);
            state.update(TuiEvent::SessionCompleted {
                status: "success".into(),
            });
            state.update(TuiEvent::PromptQueueUpdated(running));
            assert_eq!(state.status, AppStatus::Idle);
        });
    }

    #[test]
    fn return_fences_the_stream_delta_already_in_the_snapshot() {
        use crate::attachment_routing::AttachmentRouting;
        with_streaming_main(|thread, snapshot| {
            let parent = crate::protocol::SessionAttachmentId::new(1);
            let routing =
                std::sync::Arc::new(std::sync::Mutex::new(AttachmentRouting::new(parent)));
            let (sender, events) = mpsc::unbounded();
            AttachmentRouting::switch_attachment_deferred(&routing, &sender, parent, None);
            let text = snapshot
                .assistant_streams
                .iter()
                .find(|stream| stream.channel == orca_runtime::surface::AssistantChannel::Message)
                .unwrap()
                .text
                .as_str();
            let delivery = TuiEvent::SurfaceDelivery(Box::new((
                snapshot.cursor.clone(),
                TuiEvent::MessageDelta(text.into()),
                None,
            )));
            routing
                .lock()
                .unwrap()
                .route(&sender, parent, delivery.clone());
            crate::hosted_child::project_returned_main(
                thread,
                &snapshot,
                parent,
                &sender,
                &crate::operation_controller::TuiSurfaceTaskControl::new(),
                &routing,
            )
            .unwrap();
            AttachmentRouting::release_deferred_parent_events(&routing, &sender);
            routing.lock().unwrap().route(&sender, parent, delivery);
            let mut later = snapshot.cursor.clone();
            later.next_seq = orca_runtime::surface::SequenceNumber::new(later.next_seq.get() + 1);
            routing.lock().unwrap().route(
                &sender,
                parent,
                TuiEvent::MessageDelta(" continues".into()).at_surface_cursor(true, &later),
            );
            let mut state = state();
            apply_attached(&mut state, events);
            let frame = crate::test_support::frame_string(&mut state, 120, 40);
            assert_eq!(frame.matches(text).count(), 1, "{frame}");
            assert!(frame.contains(&format!("{text} continues")), "{frame}");
        });
    }

    #[test]
    fn a_same_id_worker_round_restores_running_without_repeating_the_intro() {
        let mut state = state();
        let start = TuiEvent::RuntimeTurnStarted {
            turn_id: "same".into(),
            wake: None,
        };
        state.update(start.clone());
        let count = state.transcript.messages.len();
        state.set_status(AppStatus::WaitingApproval);
        state.update(start);
        assert_eq!(state.status, AppStatus::Running);
        assert_eq!(state.transcript.messages.len(), count);
    }

    #[test]
    fn a_failed_return_read_keeps_delivering_the_childs_events() {
        use crate::attachment_routing::{AttachmentRouting, accept_attached_tui_event};
        let parent = crate::protocol::SessionAttachmentId::new(1);
        let child = parent.next();
        let routing = std::sync::Arc::new(std::sync::Mutex::new(AttachmentRouting::new(parent)));
        let (sender, events) = mpsc::unbounded();
        AttachmentRouting::switch_attachment(&routing, &sender, child, Some(parent), false);
        let result = crate::hosted_child::snapshot_for_return(&routing, &sender, parent, || {
            routing.lock().unwrap().route(
                &sender,
                child,
                TuiEvent::MessageDelta("during read".into()),
            );
            Err("read failed".into())
        });
        assert!(result.is_err());
        let mut state = state();
        let delivered = events
            .try_iter()
            .filter_map(|event| accept_attached_tui_event(&mut state, event).ok().flatten())
            .collect::<Vec<_>>();
        assert!(
            matches!(delivered.as_slice(), [TuiEvent::MessageDelta(text)] if text == "during read")
        );
        assert_eq!(state.active_session_attachment, Some(child));
    }

    #[test]
    fn completion_between_return_snapshot_and_reset_still_ends_the_row() {
        use crate::attachment_routing::AttachmentRouting;
        with_streaming_main(|thread, snapshot| {
            let parent = crate::protocol::SessionAttachmentId::new(1);
            let routing =
                std::sync::Arc::new(std::sync::Mutex::new(AttachmentRouting::new(parent)));
            let (sender, events) = mpsc::unbounded();
            AttachmentRouting::switch_attachment(
                &routing,
                &sender,
                parent.next(),
                Some(parent),
                false,
            );
            let snapshot =
                crate::hosted_child::snapshot_for_return(&routing, &sender, parent, || {
                    let mut terminal_cursor = snapshot.cursor.clone();
                    terminal_cursor.next_seq = orca_runtime::surface::SequenceNumber::new(
                        terminal_cursor.next_seq.get() + 1,
                    );
                    routing.lock().unwrap().route(
                        &sender,
                        parent,
                        TuiEvent::SessionCompleted {
                            status: "success".into(),
                        }
                        .at_surface_cursor(true, &terminal_cursor),
                    );
                    Ok(snapshot)
                })
                .unwrap();
            crate::hosted_child::project_returned_main(
                thread,
                &snapshot,
                parent,
                &sender,
                &crate::operation_controller::TuiSurfaceTaskControl::new(),
                &routing,
            )
            .unwrap();
            AttachmentRouting::release_deferred_parent_events(&routing, &sender);
            let mut state = state();
            for event in events.try_iter() {
                if let Ok(Some(event)) =
                    crate::attachment_routing::accept_attached_tui_event(&mut state, event)
                {
                    state.update(event)
                }
            }
            assert_eq!(state.status, AppStatus::Idle);
        });
    }

    #[test]
    fn main_clock_spans_generations_including_one_not_yet_admitted() {
        use orca_runtime::surface::{SurfaceGenerationId, SurfaceTaskId};
        with_streaming_main(|thread, mut snapshot| {
            let operation = snapshot.foreground_operation.as_mut().unwrap();
            let mut next = operation.generations.last().unwrap().clone();
            next.fence.generation_id = SurfaceGenerationId::new(next.fence.generation_id.get() + 1);
            let mut next_turn = operation.agent_loop_turns[0].clone();
            let mut first = snapshot_with_child(1, 2).tasks.remove(0);
            first.task_type = SurfaceTaskType::MainSession;
            first.task_id = next_turn.admitted_main_task_id.clone().unwrap();
            let start = chrono::Utc::now().timestamp_millis() - 40_000;
            first.started_at = Some(UnixMillis::new(start));
            let mut second = first.clone();
            second.task_id = SurfaceTaskId::try_new("next-main").unwrap();
            second.started_at = Some(UnixMillis::new(start + 30_000));
            next_turn.fence = next.fence.clone();
            next_turn.admitted_main_task_id = Some(second.task_id.clone());
            operation.generations.push(next);
            snapshot.tasks.extend([first, second]);
            for admitted in [false, true] {
                if admitted {
                    snapshot
                        .foreground_operation
                        .as_mut()
                        .unwrap()
                        .agent_loop_turns
                        .push(next_turn.clone());
                }
                let mut state = state();
                assert_eq!(
                    return_to_main(&mut state, thread, &snapshot),
                    Some(start as u64),
                    "admitted={admitted}"
                );
                assert_running_seconds(&crate::test_support::frame_string(&mut state, 120, 40), 40);
            }
            let operation = snapshot.foreground_operation.as_mut().unwrap();
            operation.agent_loop_turns[0].admitted_main_task_id = None;
            let mut unadmitted = operation.generations.last().unwrap().clone();
            unadmitted.fence.generation_id =
                SurfaceGenerationId::new(unadmitted.fence.generation_id.get() + 1);
            operation.generations.push(unadmitted);
            assert_eq!(
                return_to_main(&mut state(), thread, &snapshot),
                Some((start + 30_000) as u64)
            );
        });
    }

    #[test]
    fn return_reseeds_main_queue_before_another_update() {
        with_streaming_main(|thread, snapshot| {
            thread
                .prompt_queue(orca_runtime::prompt_queue::PromptQueueAction::Add {
                    input: "later".into(),
                })
                .unwrap();
            let mut state = state();
            return_to_main(&mut state, thread, &snapshot);
            let frame = crate::test_support::frame_string(&mut state, 120, 40);
            assert!(frame.contains("Queued 1"), "{frame}");
        });
    }

    #[test]
    fn a_terminal_main_return_cannot_be_revived_by_its_queued_start() {
        use orca_runtime::surface::{
            OperationTerminal, OperationTerminalRecord, SurfaceFinalizeIntentId,
        };
        with_streaming_main(|thread, mut snapshot| {
            let operation = snapshot.foreground_operation.as_mut().unwrap();
            let turn = operation
                .generations
                .last()
                .unwrap()
                .logical_turn_id
                .clone();
            operation.terminal = Some(OperationTerminalRecord {
                operation_id: operation.operation_id.clone(),
                finalize_intent_id: SurfaceFinalizeIntentId::try_from_bytes(
                    *operation.operation_id.as_bytes(),
                )
                .unwrap(),
                terminal: OperationTerminal::Succeeded {
                    usage: Default::default(),
                },
                usage: Default::default(),
                source_diagnostic_digest: None,
                settlement_receipts: vec![],
                completion_proof: Default::default(),
                committed_at: UnixMillis::new(1),
            });
            let mut state = state();
            return_to_main(&mut state, thread, &snapshot);
            let mut running = crate::test_support::runtime_queue_running_the_first(&["queued"]);
            running.items[0].client_user_message_id =
                orca_runtime::prompt_queue::ClientUserMessageId::parse(
                    turn.as_str().strip_prefix("turn_").unwrap(),
                )
                .unwrap();
            state.update(TuiEvent::PromptQueueUpdated(running));
            assert_eq!(state.status, AppStatus::Idle);
        });
    }

    #[test]
    fn restored_text_remains_visible_at_response_completion() {
        let mut state = state();
        state.enter_running();
        state.update(TuiEvent::OpenMessageRestored("prefix".into()));
        state.update(TuiEvent::AssistantResponseCompleted(
            Some("prefix and tail".into()),
            None,
        ));
        let frame = crate::test_support::frame_string(&mut state, 120, 40);
        assert_eq!(frame.matches("prefix and tail").count(), 1, "{frame}");
    }

    #[test]
    fn child_focus_does_not_invent_a_parent_status() {
        let mut state = state();
        state.enter_running();
        state.update(TuiEvent::ChildFocusChanged {
            task_id: Some("child".into()),
        });
        assert_eq!(state.main_behind_child, None);
    }

    #[test]
    fn the_live_main_clock_uses_its_admitted_task_even_before_reconciliation() {
        with_streaming_main(|thread, snapshot| {
            let turn = &snapshot
                .foreground_operation
                .as_ref()
                .unwrap()
                .agent_loop_turns[0];
            let admitted = turn.admitted_main_task_id.as_ref().unwrap();
            assert_ne!(admitted, &turn.task_id);
            assert!(!snapshot.tasks.iter().any(|row| &row.task_id == admitted));
            let started = thread
                .task_registry()
                .get_cached(admitted.as_str())
                .unwrap()
                .started_at_ms
                .unwrap();
            let mut state = state();
            let hydrated_start = return_to_main(&mut state, thread, &snapshot);
            assert_eq!(state.status, AppStatus::Running);
            assert_eq!(hydrated_start, Some(started.try_into().unwrap()));
            let until_second = (started + 1000 - chrono::Utc::now().timestamp_millis()).max(0);
            std::thread::sleep(std::time::Duration::from_millis(until_second as u64 + 1));
            assert_running_seconds(&crate::test_support::frame_string(&mut state, 120, 40), 1);
        });
    }

    #[test]
    fn an_agents_view_has_no_inherited_context_line() {
        let mut state = state();
        focus(
            &mut state,
            "child",
            &parent_of_child(),
            &snapshot_with_child(1, 6),
        );
        assert_no_label(&state);
    }

    #[test]
    fn opening_a_sibling_keeps_main_shown_as_running() {
        with_streaming_main(|thread, snapshot| {
            let mut state = state();
            let mut main = parent_of_child();
            main.foreground_operation = snapshot.foreground_operation.clone();
            state.enter_running();
            focus(&mut state, "child", &main, &snapshot);
            return_to_main(&mut state, thread, &snapshot);
            state.set_status(AppStatus::Idle);
            let mut sibling = main.tasks[0].clone();
            sibling.task_id = orca_runtime::surface::SurfaceTaskId::try_new("sibling").unwrap();
            main.tasks.push(sibling);
            focus(&mut state, "sibling", &main, &snapshot);
            assert_eq!(state.main_behind_child, Some(SideParentStatus::Running));
            assert!(
                crate::test_support::frame_string(&mut state, 120, 40)
                    .contains("Main is running · Esc return")
            );
        });
    }

    #[test]
    fn an_agents_timer_counts_from_its_start_however_often_it_is_opened() {
        with_streaming_main(|thread, snapshot| {
            let mut state = state();
            let main = parent_of_child();
            for _ in 0..2 {
                focus(&mut state, "child", &main, &snapshot);
                assert!(state.running_started_at.unwrap().elapsed().as_secs() >= 30);
                assert_running_seconds(&crate::test_support::frame_string(&mut state, 120, 40), 30);
                return_to_main(&mut state, thread, &snapshot);
            }
        });
    }

    #[test]
    fn a_snapshot_clock_in_the_future_starts_now() {
        let mut state = state();
        let before = Instant::now();
        state.update(TuiEvent::TurnStarted {
            turn: 0,
            task: None,
            started_at_ms: Some(u64::MAX),
        });
        let start = state.running_started_at.unwrap();
        assert!((before..=Instant::now()).contains(&start));
    }

    #[test]
    fn a_child_view_reports_the_interaction_main_is_waiting_for() {
        use orca_runtime::surface::{
            DisplayText, InteractionRevision, InteractionUnavailableDisposition, NonEmptyText,
            ResponseRouteEpoch, SurfaceInteractionId, SurfaceInteractionKind,
            SurfaceInteractionLifecycle, SurfaceInteractionRequest, SurfaceInteractionRoute,
            SurfaceInteractionView, SurfaceMcpElicitationRequest,
        };

        with_streaming_main(|thread, mut main| {
            let child = parent_of_child();
            let mut state = state();
            let question = NonEmptyText::try_new("Continue?").unwrap();
            for (kind, request, status) in [
                (
                    SurfaceInteractionKind::McpElicitation,
                    SurfaceInteractionRequest::McpElicitation {
                        server_name: NonEmptyText::try_new("mock").unwrap(),
                        server_request_id: NonEmptyText::try_new("1").unwrap(),
                        message: DisplayText::new("Continue?"),
                        request: SurfaceMcpElicitationRequest::Form {
                            requested_schema: None,
                            supported_schema: None,
                        },
                    },
                    SideParentStatus::NeedsApproval,
                ),
                (
                    SurfaceInteractionKind::UserInput,
                    SurfaceInteractionRequest::UserInput {
                        question,
                        suggestions: vec![],
                    },
                    SideParentStatus::NeedsInput,
                ),
            ] {
                main.interactions = vec![SurfaceInteractionView {
                    interaction_id: SurfaceInteractionId::try_from_bytes([
                        0x01, 0x8f, 0, 0, 0, 0, 0x70, 0, 0x80, 0, 0, 0, 0, 0, 0, 3,
                    ])
                    .unwrap(),
                    revision: InteractionRevision::try_new(1).unwrap(),
                    fence: main
                        .foreground_operation
                        .as_ref()
                        .unwrap()
                        .generations
                        .last()
                        .unwrap()
                        .fence
                        .clone(),
                    kind,
                    request,
                    route: SurfaceInteractionRoute::Unassigned {
                        epoch: ResponseRouteEpoch::try_new(1).unwrap(),
                    },
                    lifecycle: SurfaceInteractionLifecycle::Requested,
                    recovery_disposition: InteractionUnavailableDisposition::FailOperation,
                }];
                focus(&mut state, "child", &main, &child);
                assert_eq!(state.main_behind_child, Some(status));
                use orca_runtime::surface::{
                    AttachResult, FreshAttachRequest, SurfaceAttachmentRole, SurfaceRequestId,
                };
                let control = crate::operation_controller::TuiSurfaceTaskControl::new();
                let AttachResult::FreshAttached { attachment } =
                    thread.surface().attach_fresh(FreshAttachRequest {
                        request_id: SurfaceRequestId::new(),
                        role: SurfaceAttachmentRole::Tui,
                        requested_capabilities: [
                            orca_runtime::surface::SurfaceCapability::ReadSnapshot,
                        ]
                        .into(),
                        interaction_capabilities: Default::default(),
                    })
                else {
                    panic!("attach")
                };
                control
                    .install_surface(
                        attachment.client,
                        main.interactions[0].fence.operation_id.clone(),
                    )
                    .unwrap();
                let parent = crate::protocol::SessionAttachmentId::new(1);
                let (sender, events) = mpsc::unbounded();
                let routing = std::sync::Arc::new(std::sync::Mutex::new(
                    crate::attachment_routing::AttachmentRouting::new(parent),
                ));
                crate::attachment_routing::AttachmentRouting::switch_attachment_deferred(
                    &routing, &sender, parent, None,
                );
                let duplicate = control
                    .register_surface_interaction(&main.interactions[0])
                    .unwrap();
                crate::hosted_child::project_returned_main(
                    thread, &main, parent, &sender, &control, &routing,
                )
                .unwrap();
                apply_attached(&mut state, events.clone());
                assert_eq!(state.status, AppStatus::WaitingUserInput);
                assert!(
                    crate::test_support::frame_string(&mut state, 120, 40).contains("Continue?")
                );
                routing.lock().unwrap().route(&sender, parent, duplicate);
                crate::attachment_routing::AttachmentRouting::release_deferred_parent_events(
                    &routing, &sender,
                );
                assert_eq!(events.try_iter().count(), 0, "request replayed twice");
            }
        });
    }

    #[test]
    fn returning_to_an_idle_main_does_not_keep_the_child_running() {
        with_streaming_main(|thread, child| {
            let main = parent_of_child();
            let mut state = state();
            focus(&mut state, "child", &main, &child);
            assert_eq!(state.status, AppStatus::Running);
            return_to_main(&mut state, thread, &main);
            assert_eq!(state.status, AppStatus::Idle);
            assert!(state.running_started_at.is_none());
            assert_no_label(&state);
        });
    }

    #[test]
    fn reprojection_replaces_the_plan_without_ending_the_turn() {
        let mut state = state();
        state.enter_running();
        for explanation in [Some("current plan"), None] {
            state.update(TuiEvent::ConversationReprojected {
                agent_lines: Default::default(),
                messages: vec![],
                plan: explanation.map(|text| (Some(text.to_owned()), vec![])),
            });
            assert_eq!(
                state.current_plan().and_then(|(text, _)| text.as_deref()),
                explanation
            );
            assert_eq!(state.status, AppStatus::Running);
            assert!(state.transcript.messages.is_empty());
        }
    }

    #[test]
    fn a_side_conversation_keeps_its_label() {
        let mut state = state();
        let (sender, events) = mpsc::unbounded();
        crate::hosted_session::project_hosted_thread_attached(
            SurfaceProjectionState::from_surface_snapshot(&parent_of_child()),
            crate::hosted_session::HostedConversation {
                agent_lines: Default::default(),
                messages: vec![],
                plan: None,
            },
            Some("Inherited conversation context."),
            crate::protocol::SessionAttachmentId::new(3),
            &sender,
        )
        .unwrap();
        apply_attached(&mut state, events);
        assert!(
            matches!(state.transcript.messages.last(), Some(ChatMessage::System { text, .. }) if text == "Inherited conversation context.")
        );
        assert_eq!(state.status, AppStatus::Idle);
    }

    fn open_child_task_transcript(state: &mut AppState) {
        let request = crate::protocol::TaskTranscriptRequest {
            task_id: "child".into(),
            expected_revision: 1,
        };
        state.begin_task_transcript_request(request.clone());
        state.update(TuiEvent::TaskTranscriptResult {
            request,
            result: crate::protocol::TaskTranscriptResult::unavailable("no saved transcript"),
        });
    }

    fn scroll_up_in_long_conversation(state: &mut AppState) {
        state.update(TuiEvent::ConversationReprojected {
            agent_lines: Default::default(),
            messages: (0..40)
                .map(|row| ChatMessage::Assistant(format!("Transcript row {row}")))
                .collect(),
            plan: None,
        });
        crate::test_support::frame_string(state, 100, 30);
        assert!(state.viewport.scroll_offset > 3);
        state.scroll_up(3);
        assert!(!state.viewport.auto_scroll);
    }

    fn assert_conversation_at_end(state: &mut AppState) {
        assert_eq!(state.panel_mode, PanelMode::Conversation);
        assert!(state.task_transcript().is_none());
        assert!(state.viewport.auto_scroll);
        crate::test_support::frame_string(state, 100, 30);
        assert_eq!(
            state.viewport.scroll_offset,
            state
                .viewport
                .total_lines
                .saturating_sub(state.viewport.visible_height)
        );
    }

    fn show_returned_main(state: &mut AppState) {
        let mut main = parent_of_child();
        // An agent without a bound thread opens a transcript in the Agents panel.
        main.subagents[0].child_thread_id = None;
        state.update(TuiEvent::ReturnedMainProjection(
            Box::new(SurfaceProjectionState::from_surface_snapshot(&main)),
            None,
        ));
        assert_eq!(state.conversation_target(), &ConversationTarget::Main);
    }

    fn visiting_child() -> AppState {
        let mut state = state();
        let main = parent_of_child();
        let mut child = main.clone();
        child.tasks.clear();
        child.subagents.clear();
        focus(&mut state, "child", &main, &child);
        state
    }

    #[test]
    fn return_focus_keeps_the_agents_panel_opened_on_main() {
        let mut state = visiting_child();
        show_returned_main(&mut state);
        state.show_agents();

        state.update(TuiEvent::ChildFocusChanged { task_id: None });

        assert_eq!(state.panel_mode, PanelMode::Agents);
        assert!(crate::test_support::frame_string(&mut state, 100, 30).contains("Tasks Workspace"));
        assert!(state.main_behind_child.is_none());
        assert!(state.agent_dock_selected_task_id.is_none());
        assert!(state.focused_workflow_tasks.is_empty());
    }

    #[test]
    fn return_focus_keeps_the_scroll_position_changed_on_main() {
        let mut state = visiting_child();
        show_returned_main(&mut state);
        scroll_up_in_long_conversation(&mut state);
        let offset = state.viewport.scroll_offset;

        state.update(TuiEvent::ChildFocusChanged { task_id: None });

        assert_eq!(state.viewport.scroll_offset, offset);
        assert!(!state.viewport.auto_scroll);
    }

    #[test]
    fn return_focus_keeps_the_task_transcript_opened_on_main() {
        let mut state = visiting_child();
        show_returned_main(&mut state);
        let actions = state.event_tx.clone();
        assert!(crate::agent_workspace_actions::open_agent_task(
            &mut state, &actions, "child"
        ));
        let request = state.task_transcript().unwrap().request.clone();
        state.update(TuiEvent::TaskTranscriptResult {
            request,
            result: crate::protocol::TaskTranscriptResult::unavailable("no saved transcript"),
        });
        state.scroll_task_transcript_down();

        state.update(TuiEvent::ChildFocusChanged { task_id: None });

        let transcript = state
            .task_transcript()
            .expect("the task transcript stayed open");
        assert_eq!(transcript.request.task_id, "child");
        assert!(transcript.result.is_some());
        assert_eq!(transcript.scroll, 1);
    }

    #[test]
    fn return_focus_without_intervening_input_leaves_main_at_the_end() {
        let mut state = visiting_child();
        scroll_up_in_long_conversation(&mut state);
        state.show_agents();
        open_child_task_transcript(&mut state);

        show_returned_main(&mut state);
        assert_conversation_at_end(&mut state);
        state.update(TuiEvent::ChildFocusChanged { task_id: None });

        assert_conversation_at_end(&mut state);
    }

    #[test]
    fn entering_and_switching_agents_starts_each_conversation_at_the_end() {
        let mut state = state();
        let main = parent_of_child();
        let mut child = main.clone();
        child.tasks.clear();
        child.subagents.clear();
        for id in ["child", "sibling"] {
            scroll_up_in_long_conversation(&mut state);
            state.show_agents();
            open_child_task_transcript(&mut state);

            focus(&mut state, id, &main, &child);

            assert_eq!(state.conversation_target().task_id(), Some(id));
            assert_conversation_at_end(&mut state);
        }
    }

    #[test]
    fn retiring_a_finished_agent_starts_its_read_only_conversation_at_the_end() {
        let mut state = visiting_child();
        scroll_up_in_long_conversation(&mut state);
        state.show_agents();
        open_child_task_transcript(&mut state);

        state.update(TuiEvent::FinishedChildProjection {
            task_id: "child".into(),
            main_status: crate::types::SideParentStatus::Idle,
            projection: None,
            closed_queue: None,
        });

        assert_eq!(state.conversation_target().task_id(), Some("child"));
        assert!(state.finished_child);
        assert_conversation_at_end(&mut state);
    }

    #[test]
    fn return_focus_that_switches_to_main_still_resets_the_view() {
        let mut state = visiting_child();
        scroll_up_in_long_conversation(&mut state);
        state.show_agents();
        open_child_task_transcript(&mut state);

        state.update(TuiEvent::ChildFocusChanged { task_id: None });

        assert_eq!(state.conversation_target(), &ConversationTarget::Main);
        assert_conversation_at_end(&mut state);
    }

    #[test]
    fn return_focus_keeps_console_changes_made_after_the_main_projection() {
        use crate::console::{ConsoleFocus, DetailsTab, overview, threads::RowIdentity};

        for open_page in [false, true] {
            let mut state = visiting_child();
            state.set_frame_area(ratatui::layout::Rect::new(0, 0, 160, 40));
            state.toggle_console().unwrap();
            crate::surfaces::help::open(&mut state);

            show_returned_main(&mut state);
            assert!(state.command_surface.is_none());
            scroll_up_in_long_conversation(&mut state);
            let offset = state.viewport.scroll_offset;
            let console = state.console.as_mut().unwrap();
            console.threads.selected_id = Some(RowIdentity::NewThread);
            console.focus = ConsoleFocus::Details;
            assert_eq!(console.details_tab, DetailsTab::Overview);
            // With no plan, Usage follows Review in the Overview.
            overview::move_selection(&mut state, 1);
            if open_page {
                crate::surfaces::help::open(&mut state);
            }

            state.update(TuiEvent::ChildFocusChanged { task_id: None });

            let console = state.console.as_ref().unwrap();
            assert!(matches!(
                console.threads.selected_id,
                Some(RowIdentity::NewThread)
            ));
            let expected_focus = if open_page {
                ConsoleFocus::Center
            } else {
                ConsoleFocus::Details
            };
            assert_eq!(console.focus, expected_focus);
            assert_eq!(console.details_tab, DetailsTab::Overview);
            assert_eq!(
                state.command_surface.as_ref().map(|surface| surface.kind),
                open_page.then_some(crate::command_surface::SurfaceKind::Help)
            );
            assert_eq!(state.viewport.scroll_offset, offset);
            assert!(!state.viewport.auto_scroll);

            state.command_surface = None;
            let (actions, _) = mpsc::unbounded();
            overview::open_selected(&mut state, &actions);
            assert_eq!(
                state.console.as_ref().unwrap().details_tab,
                DetailsTab::Usage
            );
        }
    }
}

#[test]
fn workflow_notification_action_carries_notification_boundary() {
    let expected = PendingWorkflowNotification {
        id: "notice-1".to_string(),
        prompt: "continue the workflow".to_string(),
    };
    let action = UserAction::SubmitWorkflowNotification(expected.clone());

    match action {
        UserAction::SubmitWorkflowNotification(actual) => {
            assert_eq!(actual, expected);
        }
        _ => unreachable!("constructed the workflow notification variant"),
    }
}

#[test]
fn task_snapshot_keeps_running_subagent_out_of_main_conversation() {
    let mut state = state();
    let mut task = workflow_task_summary("agent-1", "backend analysis");
    task.task_type = TaskType::Subagent;
    task.name = None;
    task.subagent_current_activity = Some("bash: cargo test".to_string());
    task.subagent_activity_history = vec![orca_core::task_types::SubagentActivityEntry {
        occurred_at_ms: 1_001,
        activity: "bash: cargo test".to_string(),
        turn: Some(1),
    }];

    state.apply_workflow_tasks_for_test(vec![task]);

    assert!(matches!(
        state.transcript.messages.as_slice(),
        [ChatMessage::System { text, .. }] if text == "Delegating to 1 agent"
    ));
}

#[test]
fn surface_projection_announces_group_once_without_inline_child_messages() {
    let mut state = state();
    let tasks = (1..=4)
        .map(|index| {
            let mut task =
                workflow_task_summary(&format!("agent-{index}"), &format!("analysis {index}"));
            task.task_type = TaskType::Subagent;
            task.status = TaskStatus::Running;
            task.subagent_batch_id = Some("batch-1".to_string());
            task.subagent_batch_size = Some(4);
            task
        })
        .collect::<Vec<_>>();
    let projection = SurfaceProjectionState {
        cursor: crate::surface_projection::test_surface_cursor(1),
        session_id: Some("root".to_string()),
        title: "Root".to_string(),
        usage_revision: 1,
        usage: UsageTotals::default(),
        context_revision: 1,
        context_used_tokens: 0,
        context_limit_tokens: 128_000,
        workflow_tasks: tasks,
        current_goal: None,
        foreground_operation_id: None,
        recoverable_operation_id: None,
        goal_presentation: None,
        session_presentation: None,
        mcp_catalog: Default::default(),
    };

    state.update(TuiEvent::SurfaceProjectionSynced(Box::new(
        projection.clone(),
    )));
    state.update(TuiEvent::SurfaceProjectionSynced(Box::new(projection)));

    assert_eq!(state.transcript.messages.len(), 1);
    assert!(matches!(
        &state.transcript.messages[0],
        ChatMessage::System { text, .. } if text == "Delegating to 4 agents in parallel"
    ));
    assert!(
        state
            .transcript
            .messages
            .iter()
            .all(|message| matches!(message, ChatMessage::System { .. }))
    );
    assert_eq!(state.workflow_tasks().len(), 4);
}

#[test]
fn approval_options_have_numeric_primary_keys_and_legacy_shortcuts() {
    assert_eq!(ApprovalOption::Once.key(), '1');
    assert_eq!(ApprovalOption::AlwaysTarget.key(), '2');
    assert_eq!(ApprovalOption::AlwaysTool.key(), '3');
    assert_eq!(ApprovalOption::Deny.key(), '4');

    assert!(ApprovalOption::Once.matches_key('1'));
    assert!(ApprovalOption::Once.matches_key('y'));
    assert!(ApprovalOption::AlwaysTarget.matches_key('2'));
    assert!(ApprovalOption::AlwaysTarget.matches_key('A'));
    assert!(ApprovalOption::AlwaysTool.matches_key('3'));
    assert!(ApprovalOption::AlwaysTool.matches_key('a'));
    assert!(ApprovalOption::Deny.matches_key('4'));
    assert!(ApprovalOption::Deny.matches_key('n'));

    assert!(!ApprovalOption::AlwaysTarget.matches_key('a'));
    assert!(!ApprovalOption::AlwaysTool.matches_key('A'));
}

#[test]
fn approval_dialog_resolves_numeric_and_legacy_keys_by_visible_options() {
    let dialog = ApprovalDialog {
        id: "approval-1".to_string(),
        interaction: None,
        tool: "edit".to_string(),
        target: Some("src/main.rs".to_string()),
        permission_kind: None,
        background_task_id: None,
        selected: 0,
        options: ApprovalDialog::options_for("edit", Some("src/main.rs")),
        diff: None,
        diff_scroll: 0,
    };

    assert_eq!(dialog.option_for_key('1'), Some(ApprovalOption::Once));
    assert_eq!(
        dialog.option_for_key('2'),
        Some(ApprovalOption::AlwaysTarget)
    );
    assert_eq!(dialog.option_for_key('3'), Some(ApprovalOption::AlwaysTool));
    assert_eq!(dialog.option_for_key('4'), Some(ApprovalOption::Deny));
    assert_eq!(dialog.option_for_key('y'), Some(ApprovalOption::Once));
    assert_eq!(
        dialog.option_for_key('A'),
        Some(ApprovalOption::AlwaysTarget)
    );
    assert_eq!(dialog.option_for_key('a'), Some(ApprovalOption::AlwaysTool));
    assert_eq!(dialog.option_for_key('n'), Some(ApprovalOption::Deny));

    let dynamic = ApprovalDialog {
        id: "approval-2".to_string(),
        interaction: None,
        tool: "web_search".to_string(),
        target: Some("query".to_string()),
        permission_kind: None,
        background_task_id: None,
        selected: 0,
        options: ApprovalDialog::options_for("web_search", Some("query")),
        diff: None,
        diff_scroll: 0,
    };
    assert_eq!(dynamic.option_for_key('2'), None);
    assert_eq!(
        dynamic.option_for_key('3'),
        Some(ApprovalOption::AlwaysTool)
    );
}

#[test]
fn a_computer_approval_without_an_app_cannot_grant_session_access() {
    let dialog = ApprovalDialog {
        id: "computer-no-app".into(),
        interaction: None,
        tool: "computer".into(),
        target: None,
        permission_kind: None,
        background_task_id: None,
        selected: 0,
        options: ApprovalDialog::options_for("computer", None),
        diff: None,
        diff_scroll: 0,
    };

    assert_eq!(
        dialog.options,
        vec![ApprovalOption::Once, ApprovalOption::Deny]
    );
    for key in ['2', '3', '5', '6', '7', 'a', 'A'] {
        assert_eq!(
            dialog.option_for_key(key),
            None,
            "unexpected grant on {key}"
        );
    }
    assert_eq!(dialog.option_for_key('1'), Some(ApprovalOption::Once));
    assert_eq!(dialog.option_for_key('4'), Some(ApprovalOption::Deny));
}

#[test]
fn command_running_app_approvals_only_offer_grants_for_that_app() {
    for app in [
        "com.apple.Terminal",
        "com.microsoft.VSCode",
        "COM.APPLE.TERMINAL",
        "COM.JETBRAINS.INTELLIJ",
        "com.todesktop.cursor",
    ] {
        assert_eq!(
            ApprovalDialog::options_for("computer", Some(app)),
            vec![
                ApprovalOption::Once,
                ApprovalOption::AlwaysTarget,
                ApprovalOption::AlwaysTargetSaved,
                ApprovalOption::Deny,
            ],
            "{app}"
        );
        assert_eq!(
            ApprovalDialog::options_for("computer", Some(&format!("{app}#secure"))),
            vec![ApprovalOption::Once, ApprovalOption::Deny]
        );
    }
}

#[test]
fn a_computer_approval_offers_this_app_or_every_app_for_the_session_or_saved() {
    assert_eq!(
        ApprovalDialog::options_for("computer", Some("com.apple.Safari")),
        vec![
            ApprovalOption::Once,
            ApprovalOption::AlwaysTarget,
            ApprovalOption::AlwaysTool,
            ApprovalOption::AlwaysTargetSaved,
            ApprovalOption::AlwaysToolSaved,
            ApprovalOption::Deny,
        ]
    );
    assert_eq!(
        ApprovalDialog::options_for("computer", Some("com.apple.Safari#secure")),
        vec![ApprovalOption::Once, ApprovalOption::Deny]
    );
    let dialog = ApprovalDialog {
        id: "computer-approval".into(),
        interaction: None,
        tool: "computer".into(),
        target: Some("com.apple.Safari".into()),
        permission_kind: None,
        background_task_id: None,
        selected: 0,
        options: ApprovalDialog::options_for("computer", Some("com.apple.Safari")),
        diff: None,
        diff_scroll: 0,
    };
    assert_eq!(
        dialog.option_for_key('7'),
        Some(ApprovalOption::AlwaysTargetSaved)
    );
    assert_eq!(ApprovalOption::AlwaysTargetSaved.key(), '7');
    assert_eq!(ApprovalOption::AlwaysTargetSaved.legacy_key(), '7');
    assert_eq!(
        ApprovalOption::AlwaysTargetSaved.label(),
        "always allow this target (saved)"
    );
    assert_eq!(dialog.option_for_key('3'), Some(ApprovalOption::AlwaysTool));
    assert_eq!(
        dialog.option_for_key('5'),
        Some(ApprovalOption::AlwaysToolSaved)
    );
    assert_eq!(dialog.option_for_key('6'), None);
}

#[test]
fn approval_dialog_has_four_options_with_target_and_three_without() {
    // Static-target tool (like read_file) shows AlwaysTarget option.
    let with_target = ApprovalDialog::options_for("read_file", Some("src/auth/token.rs"));
    assert_eq!(
        with_target,
        vec![
            ApprovalOption::Once,
            ApprovalOption::AlwaysTarget,
            ApprovalOption::AlwaysTool,
            ApprovalOption::Deny,
        ]
    );
    // No target — AlwaysTarget is hidden.
    let without = ApprovalDialog::options_for("read_file", None);
    assert_eq!(
        without,
        vec![
            ApprovalOption::Once,
            ApprovalOption::AlwaysTool,
            ApprovalOption::Deny,
        ]
    );
    // Dynamic-target tool (web_search) — AlwaysTarget is hidden even with a target.
    let dynamic = ApprovalDialog::options_for("web_search", Some("some query"));
    assert_eq!(
        dynamic,
        vec![
            ApprovalOption::Once,
            ApprovalOption::AlwaysTool,
            ApprovalOption::Deny,
        ]
    );
}

#[test]
fn mcp_tools_offer_saved_allow_options() {
    // An MCP tool call gets the two extra "(saved)" options instead of
    // `AlwaysTarget` (MCP tool calls have no target to remember exactly).
    let mcp = ApprovalDialog::options_for("mcp__github__create_issue", None);
    assert_eq!(
        mcp,
        vec![
            ApprovalOption::Once,
            ApprovalOption::AlwaysTool,
            ApprovalOption::AlwaysToolSaved,
            ApprovalOption::AlwaysServerSaved,
            ApprovalOption::Deny,
        ]
    );

    // A non-MCP tool never offers the saved options, target or not.
    let bash = ApprovalDialog::options_for("bash", Some("ls"));
    assert!(!bash.contains(&ApprovalOption::AlwaysToolSaved));
    assert!(!bash.contains(&ApprovalOption::AlwaysServerSaved));
}

#[test]
fn approval_allowlist_grants_matching_tool_and_target() {
    let mut tool_scope = state();

    // Initially nothing is allow-listed.
    assert!(!tool_scope.approval_is_allowlisted("edit", Some("src/a.rs")));

    // "Always allow tool" grants every target for that tool.
    tool_scope
        .approval_allowlist
        .insert(AppState::approval_key_tool("edit"));
    assert!(tool_scope.approval_is_allowlisted("edit", Some("src/a.rs")));
    assert!(tool_scope.approval_is_allowlisted("edit", Some("src/b.rs")));
    assert!(!tool_scope.approval_is_allowlisted("bash", Some("ls")));

    // "Always allow tool + target" is scoped to that one target.
    let mut scoped = state();
    scoped
        .approval_allowlist
        .insert(AppState::approval_key_target("bash", "cargo test"));
    assert!(scoped.approval_is_allowlisted("bash", Some("cargo test")));
    assert!(!scoped.approval_is_allowlisted("bash", Some("rm -rf /")));
}

#[test]
fn approval_needed_event_populates_dialog_options_and_diff() {
    let mut state = state();
    state.update(TuiEvent::ApprovalNeeded {
        key: interaction_key(TuiInteractionKind::Approval, "approval-1"),
        tool: "edit".to_string(),
        target: Some("src/auth/token.rs".to_string()),
        preview: Some("@@ token.rs @@\n- a\n+ b".to_string()),
    });
    let dialog = state.approval_dialog.expect("dialog present");
    assert_eq!(dialog.id, "approval-1");
    assert_eq!(dialog.options.len(), 4);
    assert!(dialog.diff.is_some());
    assert_eq!(dialog.current(), ApprovalOption::Once);
}

#[test]
fn schedule_card_ignores_session_grants_and_refuses_always_options() {
    let mut state = state();
    state
        .approval_allowlist
        .insert(AppState::approval_key_tool("schedule"));
    state
        .approval_allowlist
        .insert(AppState::approval_key_target(
            "schedule",
            "Daily commit summary",
        ));
    let ordinary = TuiEvent::ApprovalNeeded {
        key: interaction_key(TuiInteractionKind::Approval, "external-schedule"),
        tool: "schedule".into(),
        target: None,
        preview: None,
    };
    assert!(
        crate::runtime_event_actions::terminal_notification_for_event(&ordinary, &state).is_none()
    );
    state.update(ordinary);
    assert!(
        state
            .approval_dialog
            .as_ref()
            .unwrap()
            .options
            .contains(&ApprovalOption::AlwaysTool)
    );
    state.update(TuiEvent::ApprovalNeeded {
        key: interaction_key(TuiInteractionKind::Approval, "schedule-card"),
        tool: "schedule".into(),
        target: Some("Daily commit summary".into()),
        preview: Some("New recurring task".into()),
    });
    let (tx, rx) = mpsc::unbounded();
    let saved = state.approval_allowlist.clone();
    crate::approval_actions::resolve_approval_option(
        &mut state,
        &tx,
        ApprovalOption::AlwaysTargetSaved,
    );
    assert!(state.approval_dialog.is_some());
    assert_eq!(state.approval_allowlist, saved);
    assert!(rx.try_recv().is_err());
    crate::approval_actions::resolve_approval_option(&mut state, &tx, ApprovalOption::Deny);
    assert!(matches!(
        rx.try_recv(),
        Ok(UserAction::RespondToInteraction {
            response: crate::protocol::TuiInteractionResponse::Approval(false),
            ..
        })
    ));
    assert!(!state.denied_approval_stops_turn);
}

#[test]
fn surface_subagent_projection_updates_dock_without_parent_transcript_materialization() {
    let mut state = state();
    let mut task = workflow_task_summary("agent-1", "inspect repo");
    task.task_type = orca_core::task_types::TaskType::Subagent;
    task.status = orca_core::task_types::TaskStatus::Running;
    task.subagent_current_activity = Some("bash: cargo test".to_string());
    task.subagent_activity_history = vec![
        orca_core::task_types::SubagentActivityEntry {
            occurred_at_ms: 1,
            activity: "read: Cargo.toml".to_string(),
            turn: Some(1),
        },
        orca_core::task_types::SubagentActivityEntry {
            occurred_at_ms: 2,
            activity: "bash: cargo test".to_string(),
            turn: Some(1),
        },
    ];
    state.apply_workflow_tasks_update(vec![task.clone()]);

    assert!(state.transcript.messages.iter().all(|message| {
        !matches!(
            message,
            ChatMessage::Assistant(_) | ChatMessage::ToolCall { .. }
        )
    }));
    assert_eq!(state.workflow_tasks().len(), 1);

    let mut completed = task;
    completed.status = orca_core::task_types::TaskStatus::Completed;
    completed.subagent_current_activity = None;
    completed.result = Some("done".to_string());
    state.apply_workflow_tasks_update(vec![completed]);
    assert!(
        state
            .transcript
            .messages
            .iter()
            .all(|message| matches!(message, ChatMessage::System { .. }))
    );
    assert_eq!(state.workflow_tasks()[0].result.as_deref(), Some("done"));
}

#[test]
fn child_projection_reset_preserves_parent_agent_dock() {
    let mut state = state();
    let parent = workflow_task_summary("parent-agent", "parent work");
    let mut child = workflow_task_summary("child-agent", "child work");
    child.task_type = orca_core::task_types::TaskType::Subagent;
    child.status = orca_core::task_types::TaskStatus::Running;
    state.update(TuiEvent::BackgroundTasksUpdated(vec![parent.clone()]));

    let mut projection = SurfaceProjectionState {
        cursor: crate::surface_projection::test_surface_cursor(2),
        session_id: Some("child-session".to_string()),
        title: "Child session".to_string(),
        usage_revision: 1,
        usage: UsageTotals::default(),
        context_revision: 1,
        context_used_tokens: 0,
        context_limit_tokens: 128_000,
        workflow_tasks: vec![child.clone()],
        current_goal: None,
        foreground_operation_id: None,
        recoverable_operation_id: None,
        goal_presentation: None,
        session_presentation: None,
        mcp_catalog: Default::default(),
    };
    projection.cursor = crate::surface_projection::test_surface_cursor(2);
    state.update(TuiEvent::ChildProjectionReset {
        task_id: child.id.clone(),
        main_status: Some(SideParentStatus::Running),
        projection: Box::new(projection),
        input_context: None,
    });

    assert_eq!(
        state.conversation_target().task_id(),
        Some(child.id.as_str())
    );
    assert!(
        state
            .workflow_tasks()
            .iter()
            .any(|task| task.id == parent.id)
    );
    assert!(
        state
            .workflow_tasks()
            .iter()
            .any(|task| task.id == child.id)
    );
}

#[test]
fn parent_task_updates_refresh_agent_dock_while_child_is_focused() {
    let mut state = state();
    let mut focused_child = workflow_task_summary("child-agent", "focused child");
    focused_child.task_type = TaskType::Subagent;
    focused_child.status = TaskStatus::Running;
    let mut stale_sibling = workflow_task_summary("stale-sibling", "stale sibling");
    stale_sibling.task_type = TaskType::Subagent;
    stale_sibling.status = TaskStatus::Running;
    let removed_sibling = workflow_task_summary("removed-sibling", "removed sibling");
    state.apply_workflow_tasks_for_test(vec![
        focused_child.clone(),
        stale_sibling.clone(),
        removed_sibling,
    ]);

    state.update(TuiEvent::ChildFocusChanged {
        task_id: Some(focused_child.id.clone()),
    });
    let mut child_local_task = workflow_task_summary("child-local", "child local task");
    child_local_task.task_type = TaskType::Subagent;
    child_local_task.status = TaskStatus::Running;
    state.update(TuiEvent::SurfaceProjectionSynced(Box::new(
        SurfaceProjectionState {
            cursor: crate::surface_projection::test_surface_cursor(2),
            session_id: Some("child-session".to_string()),
            title: "Child session".to_string(),
            usage_revision: 1,
            usage: UsageTotals::default(),
            context_revision: 1,
            context_used_tokens: 0,
            context_limit_tokens: 128_000,
            workflow_tasks: vec![child_local_task.clone()],
            current_goal: None,
            foreground_operation_id: None,
            recoverable_operation_id: None,
            goal_presentation: None,
            session_presentation: None,
            mcp_catalog: Default::default(),
        },
    )));

    stale_sibling.status = TaskStatus::Completed;
    stale_sibling.completed_at_ms = Some(2_000);
    let mut new_sibling = workflow_task_summary("new-sibling", "new sibling");
    new_sibling.task_type = TaskType::Subagent;
    new_sibling.status = TaskStatus::Running;
    state.update(TuiEvent::BackgroundTasksUpdated(vec![
        focused_child,
        stale_sibling,
        new_sibling,
    ]));

    assert!(
        state
            .workflow_tasks()
            .iter()
            .any(|task| { task.id == "stale-sibling" && task.status == TaskStatus::Completed })
    );
    assert!(
        state
            .workflow_tasks()
            .iter()
            .any(|task| task.id == "new-sibling")
    );
    assert!(
        state
            .workflow_tasks()
            .iter()
            .any(|task| task.id == child_local_task.id)
    );
    assert!(
        state
            .workflow_tasks()
            .iter()
            .all(|task| task.id != "removed-sibling")
    );
}

#[test]
fn generic_subagent_tool_events_do_not_create_tool_rows() {
    let mut state = state();

    state.update(TuiEvent::ToolRequested {
        id: "tool-subagent".to_string(),
        name: "subagent".to_string(),
        target: Some("inspect repo".to_string()),
    });
    state.update(TuiEvent::ToolCompleted {
        id: "tool-subagent".to_string(),
        name: "subagent".to_string(),
        status: "completed".to_string(),
        output: "Subagent status: success".to_string(),
        diff: None,
        kind: Some("success".to_string()),
    });

    assert!(state.transcript.messages.is_empty());
}

#[test]
fn plan_lives_in_panel_during_turn_and_archives_inline_on_completion() {
    let mut state = state();

    state.update(TuiEvent::ToolRequested {
        id: "tool-plan".to_string(),
        name: "update_plan".to_string(),
        target: Some("2 items".to_string()),
    });
    state.update(TuiEvent::ToolCompleted {
        id: "tool-plan".to_string(),
        name: "update_plan".to_string(),
        status: "completed".to_string(),
        output: "Plan updated".to_string(),
        diff: None,
        kind: Some("success".to_string()),
    });
    state.update(TuiEvent::PlanUpdated {
        explanation: Some("starting".to_string()),
        plan: vec![
            PlanItem {
                step: "Inspect".to_string(),
                status: PlanStatus::Completed,
            },
            PlanItem {
                step: "Patch".to_string(),
                status: PlanStatus::InProgress,
            },
        ],
    });

    // During the turn the plan only lives in the bottom panel, not the scrollback.
    assert!(state.transcript.messages.is_empty());
    assert!(state.current_plan().is_some());

    // When the turn completes the panel clears and the plan is archived inline.
    state.update(TuiEvent::SessionCompleted {
        status: "success".to_string(),
    });
    assert!(state.current_plan().is_none());
    assert_eq!(state.transcript.messages.len(), 1);
    match &state.transcript.messages[0] {
        ChatMessage::PlanUpdate { explanation, plan } => {
            assert_eq!(explanation.as_deref(), Some("starting"));
            assert_eq!(plan.len(), 2);
            assert_eq!(plan[1].step, "Patch");
        }
        other => panic!("expected plan update message, got {other:?}"),
    }
}

#[test]
fn proposed_plan_tags_stream_as_dedicated_tui_message() {
    let mut state = state();

    state.update(TuiEvent::MessageDelta("Intro\n<proposed".to_string()));
    state.update(TuiEvent::MessageDelta(
        "_plan>\n# Plan\n- inspect\n</proposed_plan>\nOutro".to_string(),
    ));
    state.update(TuiEvent::SessionCompleted {
        status: "success".to_string(),
    });

    assert_eq!(state.transcript.messages.len(), 3);
    match &state.transcript.messages[0] {
        ChatMessage::Assistant(text) => assert_eq!(text, "Intro\n"),
        other => panic!("expected assistant preface, got {other:?}"),
    }
    match &state.transcript.messages[1] {
        ChatMessage::ProposedPlan(text) => assert_eq!(text, "# Plan\n- inspect\n"),
        other => panic!("expected proposed plan, got {other:?}"),
    }
    match &state.transcript.messages[2] {
        ChatMessage::Assistant(text) => assert_eq!(text, "\nOutro"),
        other => panic!("expected assistant postscript, got {other:?}"),
    }
}

fn answered(state: &mut AppState, prompt: &str, answer: &str) {
    state.push_message(ChatMessage::User(prompt.to_string()));
    state.update(TuiEvent::MessageDelta(answer.to_string()));
    state.update(TuiEvent::AssistantResponseCompleted(
        Some(answer.to_string()),
        None,
    ));
    state.update(TuiEvent::SessionCompleted {
        status: "success".to_string(),
    });
}

fn transcript_lines(state: &AppState) -> Vec<String> {
    state
        .transcript
        .messages
        .iter()
        .filter_map(|message| match message {
            ChatMessage::User(text) => Some(format!("user: {text}")),
            ChatMessage::Assistant(text) | ChatMessage::AssistantChunk { text, .. } => {
                Some(format!("assistant: {}", text.trim()))
            }
            ChatMessage::System { text, .. } => Some(format!("notice: {text}")),
            ChatMessage::ToolCall { name, .. } => Some(format!("tool: {name}")),
            _ => None,
        })
        .collect()
}

fn queue_with(text: &str) -> orca_runtime::prompt_queue::PromptQueueSnapshot {
    let item = orca_runtime::prompt_queue::QueuedSubmission {
        id: orca_runtime::prompt_queue::QueuedSubmissionId::new(),
        client_user_message_id: orca_runtime::prompt_queue::ClientUserMessageId::new(),
        input: orca_runtime::prompt_queue::PromptQueueInput::text(text),
        created_at_unix_ms: 1,
        updated_at_unix_ms: 1,
    };
    orca_runtime::prompt_queue::PromptQueueSnapshot {
        items: vec![item],
        ..Default::default()
    }
}

fn assert_queue_snapshot_cannot_restart_its_completed_turn(
    control_reply: bool,
    settlement_observed: bool,
) {
    use orca_runtime::prompt_queue::QueueRevision;

    let mut state = state();
    let running = crate::test_support::runtime_queue_running_the_first(&["first", "second"]);
    let first_turn = running.items[0]
        .client_user_message_id
        .turn_id()
        .to_string();
    state.update(TuiEvent::PromptQueueUpdated(running.clone()));
    state.update(TuiEvent::RuntimeTurnStarted {
        turn_id: first_turn,
        wake: None,
    });
    state.update(TuiEvent::SessionCompleted {
        status: "cancelled".to_string(),
    });
    assert_eq!(state.status, AppStatus::Idle);

    let mut settled = running.clone();
    settled.revision = QueueRevision::from_u64(running.revision.get() + 1);
    settled.items.remove(0);
    settled.dispatch = None;
    if settlement_observed {
        state.update(TuiEvent::PromptQueueUpdated(settled.clone()));
    }
    let event = if control_reply {
        TuiEvent::PromptQueueControlUpdated {
            deleted_id: None,
            snapshot: running.clone(),
        }
    } else {
        TuiEvent::PromptQueueUpdated(running.clone())
    };
    state.update(event);

    assert_eq!(
        state.status,
        AppStatus::Idle,
        "a completed turn was revived"
    );
    assert_eq!(
        state.runtime_queue_revision(),
        if settlement_observed {
            settled.revision
        } else {
            running.revision
        },
        "an older ordering domain replaced the current queue"
    );

    // Suppressing the old turn must not suppress a real successor, even
    // when the queue snapshot arrives before RuntimeTurnStarted does.
    let mut successor = crate::test_support::runtime_queue_running_the_first(&["second"]);
    successor.revision = QueueRevision::from_u64(settled.revision.get() + 1);
    let successor_turn = successor.items[0]
        .client_user_message_id
        .turn_id()
        .to_string();
    state.update(TuiEvent::PromptQueueUpdated(successor));
    assert_eq!(state.status, AppStatus::Running);
    state.update(TuiEvent::RuntimeTurnStarted {
        turn_id: successor_turn,
        wake: None,
    });
    assert_eq!(state.status, AppStatus::Running);
}

#[test]
fn late_queue_snapshots_do_not_revive_their_completed_turn() {
    for control_reply in [false, true] {
        assert_queue_snapshot_cannot_restart_its_completed_turn(control_reply, false);
    }
}

#[test]
fn stale_queue_snapshots_cannot_replace_terminal_settlement() {
    for control_reply in [false, true] {
        assert_queue_snapshot_cannot_restart_its_completed_turn(control_reply, true);
    }
}

#[test]
fn a_late_queue_delete_reply_restores_the_editor_without_rolling_back_the_queue() {
    use orca_runtime::prompt_queue::{PromptQueueAction, QueueRevision};

    let mut state = state();
    let running = crate::test_support::runtime_queue_running_the_first(&["sent", "edit me"]);
    state.update(TuiEvent::PromptQueueUpdated(running.clone()));
    let Some(PromptQueueAction::Delete { id, .. }) = state.begin_latest_queued_edit() else {
        panic!("edit removes the latest pending item");
    };
    let mut deleted = running.clone();
    deleted.items.retain(|item| item.id != id);
    deleted.revision = QueueRevision::from_u64(running.revision.get() + 1);
    let mut newest = deleted.clone();
    newest.revision = QueueRevision::from_u64(deleted.revision.get() + 1);
    newest.paused = true;
    state.update(TuiEvent::PromptQueueUpdated(newest.clone()));

    state.update(TuiEvent::PromptQueueControlUpdated {
        deleted_id: Some(id),
        snapshot: deleted,
    });

    assert_eq!(state.runtime_queue_revision(), newest.revision);
    assert_eq!(
        state
            .take_ready_queued_composer_state()
            .expect("the confirmed edit restores its composer")
            .visible_text,
        "edit me"
    );
}

#[test]
fn resetting_the_session_resets_its_queue_revision_and_turn_identity() {
    let mut state = state();
    let mut running = crate::test_support::runtime_queue_running_the_first(&["previous thread"]);
    running.revision = orca_runtime::prompt_queue::QueueRevision::from_u64(100);
    let turn_id = running.items[0]
        .client_user_message_id
        .turn_id()
        .to_string();
    state.update(TuiEvent::PromptQueueUpdated(running));
    state.update(TuiEvent::RuntimeTurnStarted {
        turn_id,
        wake: None,
    });

    state.reset_session_projection();
    let next_thread = crate::test_support::runtime_queue_running_the_first(&["new thread"]);
    state.update(TuiEvent::PromptQueueUpdated(next_thread.clone()));

    assert!(state.runtime_turn_id.is_none());
    assert_eq!(state.runtime_queue_revision(), next_thread.revision);
    assert_eq!(state.status, AppStatus::Running);
}

#[test]
fn a_queued_message_the_runtime_starts_reads_as_its_own_turn() {
    let mut state = state();
    answered(&mut state, "first", "First answer.");
    let queue = queue_with("queued follow-up");
    let turn_id = queue.items[0].client_user_message_id.turn_id().to_string();
    state.update(TuiEvent::PromptQueueUpdated(queue));

    state.update(TuiEvent::RuntimeTurnStarted {
        turn_id,
        wake: None,
    });
    state.update(TuiEvent::MessageDelta("Second answer.".to_string()));
    state.update(TuiEvent::AssistantResponseCompleted(
        Some("Second answer.".to_string()),
        None,
    ));
    state.update(TuiEvent::SessionCompleted {
        status: "success".to_string(),
    });

    assert_eq!(
        transcript_lines(&state),
        [
            "user: first",
            "assistant: First answer.",
            "user: queued follow-up",
            "assistant: Second answer.",
        ]
    );
}

#[test]
fn an_alarm_wake_is_labelled_by_its_reason_live() {
    use orca_runtime::runtime_host::RuntimeWake;

    for (wake, expected) in [
        (Some(RuntimeWake::Alarm), "notice: Alarm due"),
        (
            Some(RuntimeWake::ChildResults),
            "notice: Background agents finished; continuing with their results.",
        ),
        (
            None,
            "notice: Background agents finished; continuing with their results.",
        ),
    ] {
        let mut live = state();
        let start = TuiEvent::RuntimeTurnStarted {
            turn_id: "wake".into(),
            wake,
        };
        live.update(start.clone());
        live.update(start);
        assert_eq!(transcript_lines(&live), [expected]);

        let mut queued = state();
        let queue = queue_with("queued follow-up");
        let turn_id = queue.items[0].client_user_message_id.turn_id().to_string();
        queued.update(TuiEvent::PromptQueueUpdated(queue));
        queued.update(TuiEvent::RuntimeTurnStarted { turn_id, wake });
        assert_eq!(transcript_lines(&queued), ["user: queued follow-up"]);
    }
}

#[test]
fn recurring_schedules_follow_the_main_projection() {
    let mut state = state();
    let view = orca_runtime::schedules::SchedulesView::default();
    let update = || TuiEvent::SchedulesUpdated(Some(view.clone()));
    state.update(update());
    assert_eq!(state.schedules, Some(view.clone()));
    state.set_conversation_target(ConversationTarget::subagent("agent"));
    assert_eq!(state.schedules, None);
    state.update(update());
    assert_eq!(state.schedules, None);
    state.set_conversation_target(ConversationTarget::Main);
    state.update(update());
    state.update(TuiEvent::SideConversationChanged {
        active: true,
        available: true,
        parent_thread_id: "main".into(),
        parent_title: "Main".into(),
        parent_status: crate::types::SideParentStatus::Idle,
    });
    assert_eq!(state.schedules, None);
    state.update(update());
    assert_eq!(state.schedules, None);
    state.side_conversation_visible = false;
    state.update(update());
    state.update(TuiEvent::SchedulesUpdated(None));
    assert_eq!(state.schedules, None);
    state.update(update());
    state.reset_view_projection();
    assert_eq!(state.schedules, None);
}

#[test]
fn alarms_updated_replaces_the_alarm_state() {
    let mut state = state();
    let empty = orca_runtime::AlarmsView::default();
    let held = orca_runtime::AlarmsView {
        hold: Some(orca_runtime::AlarmHold::Interrupted),
        ..empty.clone()
    };
    state.update(TuiEvent::AlarmsUpdated(Some(empty.clone())));
    assert_eq!(state.alarms, Some(empty));
    state.update(TuiEvent::AlarmsUpdated(Some(held.clone())));
    assert_eq!(state.alarms, Some(held));
    state.reset_view_projection();
    assert_eq!(state.alarms, None);
}

#[test]
fn a_wake_for_finished_agents_keeps_the_answer_before_it() {
    let mut state = state();
    answered(&mut state, "first", "First answer.");

    state.update(TuiEvent::RuntimeTurnStarted {
        turn_id: "turn_wake".to_string(),
        wake: None,
    });
    state.update(TuiEvent::MessageDelta("The agents found it.".to_string()));
    state.update(TuiEvent::AssistantResponseCompleted(
        Some("The agents found it.".to_string()),
        None,
    ));
    state.update(TuiEvent::SessionCompleted {
        status: "success".to_string(),
    });

    assert_eq!(
        transcript_lines(&state),
        [
            "user: first",
            "assistant: First answer.",
            "notice: Background agents finished; continuing with their results.",
            "assistant: The agents found it.",
        ]
    );
}

#[test]
fn a_completed_response_replaces_only_the_text_it_streamed() {
    let mut state = state();
    state.push_message(ChatMessage::User("check it".to_string()));
    state.update(TuiEvent::MessageDelta("Let me look.".to_string()));
    state.update(TuiEvent::AssistantResponseCompleted(
        Some("Let me look.".to_string()),
        None,
    ));
    state.update(TuiEvent::ToolRequested {
        id: "tool-1".to_string(),
        name: "read".to_string(),
        target: Some("README.md".to_string()),
    });
    state.update(TuiEvent::MessageDelta("It says hello.".to_string()));
    state.update(TuiEvent::AssistantResponseCompleted(
        Some("It says hello.".to_string()),
        None,
    ));
    state.update(TuiEvent::SessionCompleted {
        status: "success".to_string(),
    });

    assert_eq!(
        transcript_lines(&state),
        [
            "user: check it",
            "assistant: Let me look.",
            "tool: read",
            "assistant: It says hello.",
        ]
    );
}

#[test]
fn a_plan_streamed_apart_from_the_message_opens_the_plan_approval() {
    // The runtime splits a proposed plan out of the reply onto its own
    // channel, so the message deltas never carry the plan's tags.
    let mut state = state();
    state.approval_mode = ApprovalMode::Plan;

    state.update(TuiEvent::MessageDelta("Preface\n".to_string()));
    state.update(TuiEvent::ProposedPlanDelta("# Plan\n- ins".to_string()));
    state.update(TuiEvent::ProposedPlanDelta("pect\n".to_string()));
    state.update(TuiEvent::MessageDelta("Postscript".to_string()));
    state.update(TuiEvent::SessionCompleted {
        status: "success".to_string(),
    });

    assert!(
        state
            .transcript
            .messages
            .iter()
            .any(|message| matches!(message, ChatMessage::ProposedPlan(text) if text == "# Plan\n- inspect\n")),
        "{:?}",
        state.transcript.messages
    );
    assert_eq!(
        state
            .plan_approval_dialog
            .as_ref()
            .map(|dialog| dialog.plan.as_str()),
        Some("# Plan\n- inspect\n")
    );
}

#[test]
fn failed_plan_update_marks_panel_stale_until_next_success() {
    let mut state = state();

    state.update(TuiEvent::PlanUpdated {
        explanation: None,
        plan: vec![PlanItem {
            step: "Inspect".to_string(),
            status: PlanStatus::InProgress,
        }],
    });
    assert!(!state.plan_update_failed());

    state.update(TuiEvent::ToolCompleted {
        id: "tool-plan-2".to_string(),
        name: "update_plan".to_string(),
        status: "failed".to_string(),
        output: "tool arguments failed schema validation".to_string(),
        diff: None,
        kind: Some("error".to_string()),
    });
    assert!(
        state.plan_update_failed(),
        "failed update must mark the panel stale"
    );
    assert!(
        state.current_plan().is_some(),
        "the stale plan stays visible"
    );

    state.update(TuiEvent::PlanUpdated {
        explanation: None,
        plan: vec![PlanItem {
            step: "Inspect".to_string(),
            status: PlanStatus::Completed,
        }],
    });
    assert!(
        !state.plan_update_failed(),
        "a successful update clears the stale marker"
    );
}

#[test]
fn turn_completion_clears_plan_stale_marker() {
    let mut state = state();
    state.update(TuiEvent::PlanUpdated {
        explanation: None,
        plan: vec![PlanItem {
            step: "Inspect".to_string(),
            status: PlanStatus::Pending,
        }],
    });
    state.update(TuiEvent::ToolCompleted {
        id: "tool-plan".to_string(),
        name: "update_plan".to_string(),
        status: "failed".to_string(),
        output: "schema validation".to_string(),
        diff: None,
        kind: Some("error".to_string()),
    });
    assert!(state.plan_update_failed());

    state.update(TuiEvent::SessionCompleted {
        status: "success".to_string(),
    });
    assert!(!state.plan_update_failed());
}

#[test]
fn session_completion_finalizes_the_turn_and_freezes_it() {
    let mut state = state();
    state
        .transcript
        .messages
        .push(ChatMessage::User("hi".to_string()));
    state.update(TuiEvent::MessageDelta("answer".to_string()));

    // Mid-turn nothing is finalized: the whole transcript is still live.
    assert_eq!(state.transcript.finalized_count, 0);

    state.update(TuiEvent::SessionCompleted {
        status: "success".to_string(),
    });

    // After completion every message is frozen.
    assert_eq!(
        state.transcript.finalized_count,
        state.transcript.messages.len()
    );
    assert!(state.transcript.finalized_count > 0);
    assert!(
        state.plan_approval_dialog.is_none(),
        "update_plan is a task checklist, not a proposed plan"
    );
}

#[test]
fn successful_plan_turn_opens_approval_only_for_current_proposed_plan() {
    let mut state = state();
    state.approval_mode = ApprovalMode::Plan;
    state.pre_plan_approval_mode = Some(ApprovalMode::AutoEdit);
    state.enter_running();
    state.update(TuiEvent::MessageDelta(
        "<proposed_plan>\n# Plan\n1. Inspect\n2. Implement\n</proposed_plan>".to_string(),
    ));

    state.update(TuiEvent::SessionCompleted {
        status: "success".to_string(),
    });

    let dialog = state
        .plan_approval_dialog
        .as_ref()
        .expect("completed proposed plan should request approval");
    assert!(dialog.plan.contains("# Plan"));
    assert_eq!(dialog.selected, 0);
    assert_eq!(state.status, AppStatus::Idle);
    assert!(!state.queued_autosend_enabled());

    state.plan_approval_dialog = None;
    state.resume_queued_follow_up_autosend();
    state.enter_running();
    state.update(TuiEvent::MessageDelta(
        "A clarification is still needed.".to_string(),
    ));
    state.update(TuiEvent::SessionCompleted {
        status: "success".to_string(),
    });
    assert!(
        state.plan_approval_dialog.is_none(),
        "a historical plan must not reopen approval"
    );
}

#[test]
fn proposed_plan_outside_plan_mode_or_failed_turn_does_not_open_approval() {
    for (mode, status) in [
        (ApprovalMode::AutoEdit, "success"),
        (ApprovalMode::Plan, "failed"),
    ] {
        let mut state = state();
        state.approval_mode = mode;
        state.enter_running();
        state.update(TuiEvent::MessageDelta(
            "<proposed_plan>\n- inspect\n</proposed_plan>".to_string(),
        ));
        state.update(TuiEvent::SessionCompleted {
            status: status.to_string(),
        });
        assert!(state.plan_approval_dialog.is_none(), "{mode:?} {status}");
    }
}

#[test]
fn settings_transition_remembers_and_restores_pre_plan_mode() {
    let mut state = state();
    state.approval_mode = ApprovalMode::FullAuto;

    state.update(TuiEvent::SettingsUpdated {
        model: "model".to_string(),
        reasoning_effort: orca_core::config::ReasoningEffort::High,
        approval_mode: ApprovalMode::Plan,
    });
    assert_eq!(state.pre_plan_approval_mode, Some(ApprovalMode::FullAuto));

    state.update(TuiEvent::SettingsUpdated {
        model: "model".to_string(),
        reasoning_effort: orca_core::config::ReasoningEffort::High,
        approval_mode: ApprovalMode::FullAuto,
    });
    assert_eq!(state.pre_plan_approval_mode, None);
}

#[test]
fn expand_toggle_only_affects_live_tools_not_flushed_ones() {
    let mut state = state();

    // Turn 1: a tool call that gets completed.
    state.update(TuiEvent::ToolRequested {
        id: "t1".to_string(),
        name: "grep".to_string(),
        target: Some("a".to_string()),
    });
    state.update(TuiEvent::ToolCompleted {
        id: "t1".to_string(),
        name: "grep".to_string(),
        status: "completed".to_string(),
        output: "hit".to_string(),
        diff: None,
        kind: Some("success".to_string()),
    });
    state.update(TuiEvent::SessionCompleted {
        status: "success".to_string(),
    });

    // Simulate the render loop flushing the settled prefix into scrollback: once
    // `flushed_count` covers the tool it is committed to the immutable scrollback.
    state.transcript.flushed_count = state.transcript.messages.len();

    // The flushed tool is frozen: `e` finds nothing in the (empty) live pane.
    assert!(!state.toggle_latest_expandable());
    let ChatMessage::ToolCall { expanded, .. } = &state.transcript.messages[0] else {
        panic!("expected flushed tool call");
    };
    assert!(!expanded, "flushed tool must stay collapsed");

    // Turn 2: a new live tool call (beyond `flushed_count`) can be expanded.
    state.update(TuiEvent::ToolRequested {
        id: "t2".to_string(),
        name: "grep".to_string(),
        target: Some("b".to_string()),
    });
    assert!(state.toggle_latest_expandable());
    let ChatMessage::ToolCall { expanded, .. } = state.transcript.messages.last().unwrap() else {
        panic!("expected live tool call");
    };
    assert!(expanded, "live tool should toggle expanded");
}

#[test]
fn clearing_messages_resets_the_finalized_watermark() {
    let mut state = state();
    state
        .transcript
        .messages
        .push(ChatMessage::User("hi".to_string()));
    state.update(TuiEvent::SessionCompleted {
        status: "success".to_string(),
    });
    assert!(state.transcript.finalized_count > 0);

    state.transcript.messages.clear();
    state.transcript.finalized_count = 0;

    // Watermark must never dangle past the (now empty) message list.
    assert_eq!(state.transcript.finalized_count, 0);
    assert!(state.transcript.messages.is_empty());
}

#[test]
fn backtrack_clamps_watermark_into_remaining_messages() {
    let mut state = state();
    state
        .transcript
        .messages
        .push(ChatMessage::User("first".to_string()));
    state
        .transcript
        .messages
        .push(ChatMessage::Assistant("reply".to_string()));
    state.update(TuiEvent::SessionCompleted {
        status: "success".to_string(),
    });
    let finalized_before = state.transcript.finalized_count;
    assert_eq!(finalized_before, 2);

    // A second user prompt starts a new live turn, then we backtrack it away.
    state
        .transcript
        .messages
        .push(ChatMessage::User("second".to_string()));
    state.remove_after_last_user();

    // Everything from the last user prompt onward is gone, and the watermark is
    // clamped so it can never exceed the remaining message count.
    assert!(state.transcript.finalized_count <= state.transcript.messages.len());
    assert_eq!(state.transcript.messages.len(), 2);
}

#[test]
fn submission_rejection_removes_optimistic_user_and_returns_idle() {
    let mut state = state();
    state.push_message(ChatMessage::Assistant("before".to_string()));
    state.push_message(ChatMessage::User("review @gone.txt".to_string()));
    state.enter_running();
    state.update(TuiEvent::ToolCallProgress {
        id: "receiving".to_string(),
        name: Some("read_file".to_string()),
        arguments_bytes: 128,
    });

    state.update(TuiEvent::SubmissionRejected {
        routing_refusal: false,
        token: None,
        reset_turn: true,
        queued_id: None,
        prompt: "review @gone.txt".to_string(),
        bindings: MentionBindings::default(),
        images: Vec::new(),
        message: "bound file is no longer available".to_string(),
    });

    assert_eq!(state.status, AppStatus::Idle);
    assert!(matches!(
        state.transcript.messages.as_slice(),
        [ChatMessage::Assistant(before), ChatMessage::Diagnostic(diagnostic)]
            if before == "before"
                && diagnostic.detail() == "bound file is no longer available"
    ));
    assert!(state.mention_bindings.is_empty());
    assert_eq!(state.running_started_at, None);
    assert!(state.transcript.messages.iter().all(|message| {
        !matches!(message, ChatMessage::ToolCall { status, .. } if status == "receiving")
    }));
}

#[test]
fn a_follow_up_refused_elsewhere_leaves_the_running_conversation_as_it_is() {
    let (action_tx, _action_rx) = crossbeam_channel::unbounded();
    let mut state = AppState::new(
        action_tx,
        "test".to_string(),
        "mock".to_string(),
        "/tmp".to_string(),
    );
    state.push_message(ChatMessage::User("hi".to_string()));
    state.push_message(ChatMessage::Assistant("working".to_string()));
    state.enter_running();

    state.update(TuiEvent::RefusedElsewhere {
        prompt: Some("more".to_string()),
        bindings: Default::default(),
        images: Vec::new(),
        message: "why".to_string(),
    });

    assert_eq!(state.status, AppStatus::Running);
    assert!(matches!(
        state.transcript.messages.as_slice(),
        [ChatMessage::User(a), ChatMessage::Assistant(b), ChatMessage::System { text, .. }]
            if a == "hi" && b == "working" && text == "why"
    ));
}

#[test]
fn generic_error_does_not_end_a_running_turn() {
    let mut state = state();
    state.enter_running();

    state.update(TuiEvent::Error("recoverable runtime error".to_string()));

    assert_eq!(state.status, AppStatus::Running);
    assert!(state.running_started_at.is_some());
    assert!(matches!(
        state.transcript.messages.last(),
        Some(ChatMessage::Diagnostic(diagnostic))
            if diagnostic.detail() == "recoverable runtime error"
    ));
}

#[test]
fn failed_terminal_keeps_runtime_error_visible_and_returns_idle() {
    let mut state = state();
    state.enter_running();

    state.update(TuiEvent::Error(
        "DeepSeek provider error: 503 Service Unavailable".to_string(),
    ));
    state.update(TuiEvent::SessionCompleted {
        status: "failed".to_string(),
    });

    assert_eq!(state.status, AppStatus::Idle);
    assert_eq!(state.running_started_at, None);
    assert!(matches!(
        state.transcript.messages.last(),
        Some(ChatMessage::Diagnostic(diagnostic))
            if diagnostic.code() == "provider.failed"
                && diagnostic.detail() == "DeepSeek provider error: 503 Service Unavailable"
    ));
    assert_eq!(
        state
            .transcript
            .messages
            .iter()
            .filter(|message| matches!(message, ChatMessage::Diagnostic(_)))
            .count(),
        1,
        "terminal fallback must not duplicate an earlier diagnostic"
    );
}

#[test]
fn failed_terminal_without_an_error_explains_the_missing_diagnostic() {
    let mut state = state();
    state.push_message(ChatMessage::User("run it".to_string()));
    state.enter_running();

    state.update(TuiEvent::SessionCompleted {
        status: "failed".to_string(),
    });

    assert!(matches!(
        state.transcript.messages.last(),
        Some(ChatMessage::Diagnostic(diagnostic))
            if diagnostic.code() == "runtime.missing_diagnostic"
                && diagnostic.detail().contains("without an accompanying cause")
                && diagnostic.action().is_some()
    ));
}

/// Plays a turn the user ends by denying its approval with the events a real
/// run sends, in their order: the mock provider in a terminal, `bash pwd` in
/// suggest mode, answered Deny, each event the reducer received written to a
/// file (the projection syncs between them carry no message and are left
/// out). The runtime ends the turn as failed for want of an approval.
fn end_a_turn_with_your_denial(state: &mut AppState) {
    let (action_tx, _action_rx) = mpsc::unbounded();
    state.push_message(ChatMessage::User("bash pwd".to_string()));
    state.enter_running();
    state.update(TuiEvent::TurnStarted {
        started_at_ms: None,
        turn: 0,
        task: Some(crate::protocol::TuiTaskLifecycle {
            id: "typed-user-turn-1".to_string(),
            kind: "agent".to_string(),
            status: "running".to_string(),
            turn: 0,
        }),
    });
    state.update(TuiEvent::ReasoningDelta(
        "Mock runtime is preserving the DeepSeek reasoning channel.".to_string(),
    ));
    state.update(TuiEvent::ToolRequested {
        id: "mock-tool-1".to_string(),
        name: "bash".to_string(),
        target: Some("pwd".to_string()),
    });
    state.update(TuiEvent::ApprovalNeeded {
        key: interaction_key(TuiInteractionKind::Approval, "approval"),
        tool: "bash".to_string(),
        target: Some("pwd".to_string()),
        preview: Some("bash requested shell".to_string()),
    });
    crate::approval_actions::resolve_approval_option(state, &action_tx, ApprovalOption::Deny);
    state.update(TuiEvent::ToolCompleted {
        id: "mock-tool-1".to_string(),
        name: "bash".to_string(),
        status: "denied".to_string(),
        output: "denied through runtime surface".to_string(),
        diff: None,
        kind: None,
    });
    state.update(TuiEvent::Diagnostic(
        crate::diagnostics::TuiDiagnostic::from_surface_terminal(
            &orca_runtime::surface::OperationTerminal::Failed {
                class: orca_runtime::surface::FailureClass::LegacyApprovalRequired,
                message: orca_runtime::surface::SafeDiagnosticText::try_new(
                    "permission request denied by the client",
                )
                .unwrap(),
            },
        )
        .unwrap(),
    ));
    state.update(TuiEvent::SessionCompleted {
        status: "failed".to_string(),
    });
}

/// After the user's own "no", the turn's failed status is their answer, not a
/// failure without a cause: the turn ends with the notice alone.
#[test]
fn a_turn_ended_by_your_denial_shows_the_notice_and_no_failure_line() {
    let mut state = state();

    end_a_turn_with_your_denial(&mut state);

    assert_eq!(state.status, AppStatus::Idle);
    let notices = state
        .transcript
        .messages
        .iter()
        .filter(|message| {
            matches!(message, ChatMessage::System { text, .. }
                if text == "Denied. Tell Orca what to do instead.")
        })
        .count();
    assert_eq!(notices, 1, "{:?}", state.transcript.messages);
    assert!(
        !state.transcript.messages.iter().any(|message| matches!(
            message,
            ChatMessage::Diagnostic(diagnostic)
                if diagnostic.code() == "runtime.missing_diagnostic"
                    || diagnostic.code() == "permission.approval_unavailable"
        )),
        "{:?}",
        state.transcript.messages
    );
}

/// The notice explains the turn the user denied, not the next one.
#[test]
fn the_turn_after_your_denial_that_fails_without_a_cause_still_says_so() {
    let mut state = state();
    end_a_turn_with_your_denial(&mut state);
    state.push_message(ChatMessage::User("run it".to_string()));
    state.enter_running();

    state.update(TuiEvent::SessionCompleted {
        status: "failed".to_string(),
    });

    assert!(matches!(
        state.transcript.messages.last(),
        Some(ChatMessage::Diagnostic(diagnostic))
            if diagnostic.code() == "runtime.missing_diagnostic"
    ));
}

/// An error the TUI shows for something the user did, such as a command
/// typed while the turn runs, says nothing about how the turn ended.
#[test]
fn a_local_error_during_a_turn_does_not_stand_for_how_it_ended() {
    let mut state = state();
    state.push_message(ChatMessage::User("run it".to_string()));
    state.enter_running();
    state.push_message(ChatMessage::Error("Unknown command: /nope".to_string()));

    state.update(TuiEvent::SessionCompleted {
        status: "cancelled".to_string(),
    });

    assert!(matches!(
        state.transcript.messages.last(),
        Some(ChatMessage::Diagnostic(diagnostic)) if diagnostic.code() == "operation.cancelled"
    ));
}

/// What explained the last turn's end, or an error shown while idle, does
/// not explain a connection lost after it.
#[test]
fn a_disconnect_after_a_turn_ended_says_the_connection_was_lost() {
    let mut state = state();
    state.push_message(ChatMessage::User("run it".to_string()));
    state.enter_running();
    state.update(TuiEvent::Error(
        "DeepSeek provider error: 503 Service Unavailable".to_string(),
    ));
    state.update(TuiEvent::SessionCompleted {
        status: "failed".to_string(),
    });
    state.push_message(ChatMessage::Error("Unknown command: /nope".to_string()));
    state.update(TuiEvent::Error("could not load the goal".to_string()));

    state.update(TuiEvent::SessionCompleted {
        status: "disconnected".to_string(),
    });

    assert!(matches!(
        state.transcript.messages.last(),
        Some(ChatMessage::Diagnostic(diagnostic)) if diagnostic.code() == "connection.disconnected"
    ));
}

#[test]
fn cancelled_terminal_without_an_error_explains_the_stop() {
    let mut state = state();
    state.push_message(ChatMessage::User("run it".to_string()));
    state.enter_running();

    state.update(TuiEvent::SessionCompleted {
        status: "cancelled".to_string(),
    });

    assert!(matches!(
        state.transcript.messages.last(),
        Some(ChatMessage::Diagnostic(diagnostic))
            if diagnostic.code() == "operation.cancelled"
                && diagnostic.level() == crate::diagnostics::DiagnosticLevel::Info
    ));
}

#[test]
fn operation_rejection_reports_error_and_returns_idle() {
    let mut state = state();
    state.enter_running();

    state.update(TuiEvent::OperationRejected(
        "operation could not start".to_string(),
    ));

    assert_eq!(state.status, AppStatus::Idle);
    assert_eq!(state.running_started_at, None);
    assert!(matches!(
        state.transcript.messages.last(),
        Some(ChatMessage::Diagnostic(diagnostic))
            if diagnostic.detail() == "operation could not start"
    ));
}

#[test]
fn recovery_projection_is_not_overwritten_by_lifecycle_events() {
    let mut state = state();
    crate::command_surface::open_surface(
        &mut state,
        crate::command_surface::SurfaceKind::Sessions,
        0,
        "",
        crate::command_surface::SurfaceData::Fixture(vec![]),
    );
    state.confirm = Some(crate::command_surface::ConfirmRequest {
        title: "Old action?".into(),
        body: Vec::new(),
        confirm_label: "Run".into(),
        action: UserAction::GoalShow.into(),
    });
    let operation_id = SurfaceOperationId::try_from_bytes([
        0x01, 0x8f, 0, 0, 0, 0, 0x70, 0, 0x80, 0, 0, 0, 0, 0, 0, 3,
    ])
    .unwrap();

    let projection = |next_seq: u64, recoverable_operation_id: Option<SurfaceOperationId>| {
        SurfaceProjectionState {
            cursor: crate::surface_projection::test_surface_cursor(next_seq),
            session_id: Some("recovery-session".to_string()),
            title: "Recovery session".to_string(),
            usage_revision: next_seq,
            usage: UsageTotals::default(),
            context_revision: next_seq,
            context_used_tokens: 0,
            context_limit_tokens: 128_000,
            workflow_tasks: Vec::new(),
            current_goal: None,
            foreground_operation_id: recoverable_operation_id.clone(),
            recoverable_operation_id,
            goal_presentation: None,
            session_presentation: None,
            mcp_catalog: Default::default(),
        }
    };

    state.update(TuiEvent::SurfaceProjectionSynced(Box::new(projection(
        1,
        Some(operation_id.clone()),
    ))));
    assert_eq!(state.recoverable_operation_id(), Some(&operation_id));
    assert!(state.recovery_prompt_visible);
    assert!(state.command_surface.is_none());
    assert!(state.confirm.is_none());
    assert!(state.surface_geometry.is_none());

    state.update(TuiEvent::TurnStarted {
        started_at_ms: None,
        turn: 2,
        task: None,
    });
    assert_eq!(state.recoverable_operation_id(), Some(&operation_id));

    state.update(TuiEvent::HistoryLoaded {
        agent_lines: Default::default(),
        messages: Vec::new(),
        plan: None,
        label: "Resumed saved conversation.".to_string(),
    });
    state.update(TuiEvent::SessionCompleted {
        status: "cancelled".to_string(),
    });
    assert_eq!(state.recoverable_operation_id(), Some(&operation_id));
    assert!(state.recovery_prompt_visible);

    state.update(TuiEvent::SurfaceProjectionSynced(Box::new(projection(
        2, None,
    ))));
    assert!(state.recoverable_operation_id().is_none());
    assert!(!state.recovery_prompt_visible);
}

#[test]
fn fix5_late_compacted_keeps_only_its_notice() {
    let mut state = state();
    let op = || SurfaceOperationId::try_from_bytes(*uuid::Uuid::now_v7().as_bytes()).unwrap();
    let compact = op();
    let next = op();
    state.update(
        TuiEvent::RuntimeTurnStarted {
            turn_id: "next".into(),
            wake: None,
        }
        .at_operation_cursor(
            true,
            &crate::surface_projection::test_surface_cursor(4),
            &next,
        ),
    );
    state.update(TuiEvent::OpenMessageRestored("still streaming".into()));
    let tail = state.transcript.assistant_stream_tail.unwrap();
    state.update(
        TuiEvent::Compacted {
            reason: "manual".into(),
            strategy: "none".into(),
            before_messages: 3,
            after_messages: 3,
            collapsed_messages: 0,
            status_text: String::new(),
        }
        .at_operation_cursor(
            true,
            &crate::surface_projection::test_surface_cursor(3),
            &compact,
        ),
    );
    assert_eq!(state.status, AppStatus::Running);
    assert_eq!(state.transcript.assistant_stream_tail, Some(tail));
    assert_eq!(state.transcript.messages.iter().filter(|row| matches!(row, ChatMessage::System {text,..} if text.contains("3 messages unchanged"))).count(),1);
}

#[test]
fn fix4_late_failure_keeps_its_line_without_finishing_the_new_stream() {
    let mut state = state();
    let op = || SurfaceOperationId::try_from_bytes(*uuid::Uuid::now_v7().as_bytes()).unwrap();
    let first = op();
    let second = op();
    let send = |state: &mut AppState, seq, owner, event: TuiEvent| {
        state.update(event.at_operation_cursor(
            true,
            &crate::surface_projection::test_surface_cursor(seq),
            owner,
        ))
    };
    send(
        &mut state,
        1,
        &first,
        TuiEvent::TurnStarted {
            turn: 1,
            started_at_ms: None,
            task: None,
        },
    );
    send(
        &mut state,
        3,
        &second,
        TuiEvent::RuntimeTurnStarted {
            turn_id: "next".into(),
            wake: None,
        },
    );
    state.update(TuiEvent::OpenMessageRestored("not finished".into()));
    let tail = state
        .transcript
        .assistant_stream_tail
        .expect("second operation is streaming");
    let failure = TuiDiagnostic::from_message(
        crate::diagnostics::DiagnosticContext::Runtime,
        "first provider failed",
    );
    send(&mut state, 2, &first, TuiEvent::Diagnostic(failure));
    send(
        &mut state,
        2,
        &first,
        TuiEvent::SessionCompleted {
            status: "failed".into(),
        },
    );
    assert_eq!(state.transcript.assistant_stream_tail, Some(tail));
    assert!(!state.current_turn_has_diagnostic());
    assert!(state.last_completed_at.is_none());
    assert_eq!(state.status, AppStatus::Running);
    assert_eq!(state.transcript.messages.iter().filter(|row| matches!(row, ChatMessage::Diagnostic(diag) if diag.detail().contains("first provider failed"))).count(), 1);
}

#[test]
fn fix4_recovery_closes_the_owners_approval() {
    let mut state = state();
    let owner = SurfaceOperationId::try_from_bytes(*uuid::Uuid::now_v7().as_bytes()).unwrap();
    let cursor = crate::surface_projection::test_surface_cursor(3);
    state.update(
        TuiEvent::ApprovalNeeded {
            key: interaction_key(TuiInteractionKind::Approval, "request"),
            tool: "edit".into(),
            target: None,
            preview: None,
        }
        .at_operation_cursor(true, &cursor, &owner),
    );
    assert!(state.approval_dialog.is_some());
    state.update(
        TuiEvent::TerminalRecoveryNeeded("typed TUI terminal commit requires recovery".into())
            .at_operation_cursor(true, &cursor, &owner),
    );
    assert_eq!(state.status, AppStatus::Idle);
    assert!(state.approval_dialog.is_none());
}

#[test]
fn committed_lifecycle_keeps_the_newer_operations_dialog() {
    for submitted in [false, true] {
        let mut state = state();
        let operation =
            || SurfaceOperationId::try_from_bytes(*uuid::Uuid::now_v7().as_bytes()).unwrap();
        let first = operation();
        let second = operation();
        let deliver = |state: &mut AppState, seq, owner, event: TuiEvent| {
            state.update(event.at_operation_cursor(
                true,
                &crate::surface_projection::test_surface_cursor(seq),
                owner,
            ))
        };
        let queued_start = || TuiEvent::RuntimeTurnStarted {
            turn_id: "B".into(),
            wake: None,
        };
        deliver(
            &mut state,
            1,
            &first,
            if submitted {
                TuiEvent::TurnStarted {
                    started_at_ms: None,
                    task: None,
                    turn: 1,
                }
            } else {
                TuiEvent::RuntimeTurnStarted {
                    turn_id: "A".into(),
                    wake: None,
                }
            },
        );
        deliver(&mut state, 3, &second, queued_start());
        deliver(
            &mut state,
            2,
            &first,
            TuiEvent::SessionCompleted {
                status: "success".into(),
            },
        );
        assert_eq!(
            state.status,
            AppStatus::Running,
            "late terminal after B started"
        );
        deliver(
            &mut state,
            4,
            &second,
            TuiEvent::ApprovalNeeded {
                key: interaction_key(TuiInteractionKind::Approval, "B-request"),
                tool: "edit".into(),
                target: None,
                preview: None,
            },
        );
        deliver(
            &mut state,
            2,
            &first,
            TuiEvent::SessionCompleted {
                status: "success".into(),
            },
        );
        assert_eq!(
            state.status,
            AppStatus::WaitingApproval,
            "submitted A: {submitted}"
        );
        deliver(&mut state, 3, &second, queued_start());
        assert_eq!(state.status, AppStatus::WaitingApproval);
        assert_eq!(state.approval_dialog.unwrap().id, "B-request");
        state.approval_dialog = None;
        deliver(
            &mut state,
            5,
            &second,
            TuiEvent::UserInputRequested {
                key: interaction_key(TuiInteractionKind::UserInput, "B-input"),
                questionnaire: crate::protocol::TuiUserInputQuestionnaire::single(
                    "choice?",
                    vec!["yes".into()],
                ),
            },
        );
        deliver(&mut state, 6, &second, queued_start());
        assert_eq!(state.status, AppStatus::WaitingUserInput);
        assert!(state.user_input_dialog.is_some());
    }
}

#[test]
fn surface_operation_projection_fences_conflicts_and_resets() {
    let mut state = state();
    let operation_a = SurfaceOperationId::try_from_bytes([
        0x01, 0x8f, 0, 0, 0, 0, 0x70, 0, 0x80, 0, 0, 0, 0, 0, 0, 4,
    ])
    .unwrap();
    let operation_b = SurfaceOperationId::try_from_bytes([
        0x01, 0x8f, 0, 0, 0, 0, 0x70, 0, 0x80, 0, 0, 0, 0, 0, 0, 5,
    ])
    .unwrap();
    let projection =
        |next_seq: u64, operation: Option<SurfaceOperationId>| SurfaceProjectionState {
            cursor: crate::surface_projection::test_surface_cursor(next_seq),
            session_id: Some("operation-session".to_string()),
            title: "Operation session".to_string(),
            usage_revision: next_seq,
            usage: UsageTotals::default(),
            context_revision: next_seq,
            context_used_tokens: 0,
            context_limit_tokens: 128_000,
            workflow_tasks: Vec::new(),
            current_goal: None,
            foreground_operation_id: operation.clone(),
            recoverable_operation_id: operation,
            goal_presentation: None,
            session_presentation: None,
            mcp_catalog: Default::default(),
        };
    let recovery_notice_count = |state: &AppState| {
        state.transcript.messages
                .iter()
                .filter(|message| {
                    matches!(message, ChatMessage::System { text, .. } if text.starts_with("A recoverable operation is suspended."))
                })
                .count()
    };

    let accepted = projection(1, Some(operation_a.clone()));
    state.update(TuiEvent::SurfaceProjectionSynced(Box::new(
        accepted.clone(),
    )));
    state.update(TuiEvent::SurfaceProjectionSynced(Box::new(accepted)));
    assert_eq!(state.recoverable_operation_id(), Some(&operation_a));
    assert_eq!(recovery_notice_count(&state), 1);

    state.update(TuiEvent::SurfaceProjectionSynced(Box::new(projection(
        1,
        Some(operation_b.clone()),
    ))));
    assert_eq!(state.recoverable_operation_id(), Some(&operation_a));
    assert_eq!(recovery_notice_count(&state), 1);

    let mut mismatched = projection(2, Some(operation_b.clone()));
    mismatched.foreground_operation_id = Some(operation_a.clone());
    state.update(TuiEvent::SurfaceProjectionSynced(Box::new(mismatched)));
    assert_eq!(state.recoverable_operation_id(), Some(&operation_a));
    assert_eq!(recovery_notice_count(&state), 1);

    let mut mismatched_reset = projection(2, Some(operation_b.clone()));
    mismatched_reset.foreground_operation_id = Some(operation_a.clone());
    mismatched_reset.session_id = Some("invalid-reset-session".to_string());
    state.update(TuiEvent::SessionProjectionReset(Box::new(mismatched_reset)));
    assert_eq!(state.current_session_id(), Some("operation-session"));
    assert_eq!(state.recoverable_operation_id(), Some(&operation_a));
    assert_eq!(recovery_notice_count(&state), 1);

    state.update(TuiEvent::SurfaceProjectionSynced(Box::new(projection(
        2,
        Some(operation_b.clone()),
    ))));
    assert_eq!(state.recoverable_operation_id(), Some(&operation_b));
    assert_eq!(recovery_notice_count(&state), 2);

    state.update(TuiEvent::SurfaceProjectionSynced(Box::new(projection(
        3, None,
    ))));
    assert!(state.recoverable_operation_id().is_none());
    assert!(!state.recovery_prompt_visible);

    state.update(TuiEvent::SurfaceProjectionSynced(Box::new(projection(
        2,
        Some(operation_b.clone()),
    ))));
    assert!(state.recoverable_operation_id().is_none());

    let mut other_session = projection(4, Some(operation_b.clone()));
    other_session.cursor.incarnation = orca_runtime::surface::SurfaceIncarnation::try_from_bytes([
        0x02, 0x8f, 0, 0, 0, 0, 0x70, 0, 0x80, 0, 0, 0, 0, 0, 0, 6,
    ])
    .unwrap();
    other_session.session_id = Some("other-operation-session".to_string());
    state.update(TuiEvent::SurfaceProjectionSynced(Box::new(
        other_session.clone(),
    )));
    assert!(state.recoverable_operation_id().is_none());

    state.update(TuiEvent::SessionProjectionReset(Box::new(other_session)));
    assert_eq!(state.current_session_id(), Some("other-operation-session"));
    assert_eq!(state.recoverable_operation_id(), Some(&operation_b));
    assert!(state.recovery_prompt_visible);
}

#[test]
fn workflow_task_projection_fences_contradictory_equal_cursor() {
    let mut state = state();
    state.update(TuiEvent::ChildFocusChanged {
        task_id: Some("child".into()),
    });
    let projection = |tasks| SurfaceProjectionState {
        cursor: crate::surface_projection::test_surface_cursor(1),
        session_id: Some("workflow-task-session".to_string()),
        title: "Workflow task session".to_string(),
        usage_revision: 1,
        usage: UsageTotals::default(),
        context_revision: 1,
        context_used_tokens: 0,
        context_limit_tokens: 128_000,
        workflow_tasks: tasks,
        current_goal: None,
        foreground_operation_id: None,
        recoverable_operation_id: None,
        goal_presentation: None,
        session_presentation: None,
        mcp_catalog: Default::default(),
    };
    let accepted = projection(vec![workflow_task_summary("task-a", "Accepted task")]);
    state.update(TuiEvent::SurfaceProjectionSynced(Box::new(
        accepted.clone(),
    )));

    let contradictory = projection(vec![workflow_task_summary("task-b", "Contradictory task")]);
    state.update(TuiEvent::SurfaceProjectionSynced(Box::new(contradictory)));

    assert_eq!(state.workflow_tasks(), accepted.workflow_tasks);
    assert_eq!(state.focused_workflow_tasks, accepted.workflow_tasks);
}

#[test]
fn usage_projection_allows_compaction_drop_and_rejects_stale_revision() {
    let mut state = state();
    let before_compaction = UsageTotals {
        input_tokens: 50_000,
        output_tokens: 800,
        cache_tokens: 400,
        estimated_cost_usd: 0.03,
        service: Default::default(),
    };
    let after_compaction = UsageTotals {
        input_tokens: 8_000,
        output_tokens: 900,
        cache_tokens: 450,
        estimated_cost_usd: 0.035,
        service: Default::default(),
    };
    let stale = UsageTotals {
        input_tokens: 60_000,
        output_tokens: 700,
        cache_tokens: 350,
        estimated_cost_usd: 0.025,
        service: Default::default(),
    };

    let projection = |usage_revision, usage| SurfaceProjectionState {
        cursor: crate::surface_projection::test_surface_cursor(usage_revision),
        session_id: Some("usage-session".to_string()),
        title: "Usage session".to_string(),
        usage_revision,
        usage,
        context_revision: 1,
        context_used_tokens: 8_000,
        context_limit_tokens: 128_000,
        workflow_tasks: Vec::new(),
        current_goal: None,
        foreground_operation_id: None,
        recoverable_operation_id: None,
        goal_presentation: None,
        session_presentation: None,
        mcp_catalog: Default::default(),
    };

    state.update(TuiEvent::SurfaceProjectionSynced(Box::new(projection(
        10,
        before_compaction,
    ))));
    state.update(TuiEvent::SurfaceProjectionSynced(Box::new(projection(
        11,
        after_compaction.clone(),
    ))));
    state.update(TuiEvent::SurfaceProjectionSynced(Box::new(projection(
        9, stale,
    ))));

    assert_eq!(state.usage(), &after_compaction);
}

#[test]
fn surface_session_projection_fences_stale_and_cross_thread_identity() {
    let mut state = state();
    let projection = |cursor, session_id: &str, title: &str| SurfaceProjectionState {
        cursor,
        session_id: Some(session_id.to_string()),
        title: title.to_string(),
        usage_revision: 1,
        usage: UsageTotals::default(),
        context_revision: 1,
        context_used_tokens: 0,
        context_limit_tokens: 128_000,
        workflow_tasks: Vec::new(),
        current_goal: None,
        foreground_operation_id: None,
        recoverable_operation_id: None,
        goal_presentation: None,
        session_presentation: None,
        mcp_catalog: Default::default(),
    };
    let committed = projection(
        crate::surface_projection::test_surface_cursor(2),
        "session-1",
        "Committed title",
    );
    state.update(TuiEvent::SurfaceProjectionSynced(Box::new(committed)));

    state.update(TuiEvent::SurfaceProjectionSynced(Box::new(projection(
        crate::surface_projection::test_surface_cursor(1),
        "session-1",
        "Stale title",
    ))));
    assert_eq!(
        state.current_session_title(),
        Some("Committed title"),
        "an older cursor must not overwrite the accepted title"
    );

    state.update(TuiEvent::SurfaceProjectionSynced(Box::new(projection(
        crate::surface_projection::test_surface_cursor(2),
        "session-1",
        "Contradictory title",
    ))));
    assert_eq!(
        state.current_session_title(),
        Some("Committed title"),
        "an equal cursor with contradictory identity must be rejected"
    );

    let mut different_cursor = crate::surface_projection::test_surface_cursor(1);
    let mut thread_bytes = [9; 16];
    thread_bytes[6] = 0x79;
    thread_bytes[8] = 0x89;
    different_cursor.thread_id =
        orca_runtime::surface::SurfaceThreadId::try_from_bytes(thread_bytes)
            .expect("different test surface thread id");
    let mut different_projection = projection(different_cursor, "session-2", "Different thread");
    different_projection.usage.input_tokens = 99;
    state.update(TuiEvent::SurfaceProjectionSynced(Box::new(
        different_projection.clone(),
    )));
    assert_eq!(
        state.current_session_id(),
        Some("session-1"),
        "ordinary projection cannot switch threads"
    );
    assert_eq!(
        state.usage().input_tokens,
        0,
        "rejected identity must reject the whole projection envelope"
    );

    state.update(TuiEvent::SessionProjectionReset(Box::new(
        different_projection,
    )));
    assert_eq!(state.current_session_id(), Some("session-2"));
    assert_eq!(state.current_session_title(), Some("Different thread"));
    assert_eq!(state.usage().input_tokens, 99);
}

#[test]
fn surface_session_projection_presents_once_per_cursor() {
    let mut state = state();
    let projection = |next_seq, title: &str, session_presentation| SurfaceProjectionState {
        cursor: crate::surface_projection::test_surface_cursor(next_seq),
        session_id: Some("session-1".to_string()),
        title: title.to_string(),
        usage_revision: 1,
        usage: UsageTotals::default(),
        context_revision: 1,
        context_used_tokens: 0,
        context_limit_tokens: 128_000,
        workflow_tasks: Vec::new(),
        current_goal: None,
        foreground_operation_id: None,
        recoverable_operation_id: None,
        goal_presentation: None,
        session_presentation,
        mcp_catalog: Default::default(),
    };
    state.update(TuiEvent::SurfaceProjectionSynced(Box::new(projection(
        1,
        "Initial title",
        None,
    ))));
    let renamed = projection(
        2,
        "Committed title",
        Some(crate::surface_projection::SessionProjectionPresentation::Renamed),
    );
    state.update(TuiEvent::SurfaceProjectionSynced(Box::new(renamed.clone())));
    state.update(TuiEvent::SurfaceProjectionSynced(Box::new(renamed.clone())));
    let duplicate_directive = SurfaceProjectionState {
        session_presentation: Some(
            crate::surface_projection::SessionProjectionPresentation::Forked,
        ),
        ..renamed
    };
    state.update(TuiEvent::SurfaceProjectionSynced(Box::new(
        duplicate_directive,
    )));

    assert_eq!(state.current_session_title(), Some("Committed title"));
    assert_eq!(
        state
            .transcript
            .messages
            .iter()
            .filter(|message| {
                matches!(
                    message,
                    ChatMessage::System { text, .. }
                        if text == "Renamed conversation to Committed title."
                )
            })
            .count(),
        1
    );
    assert!(!state.transcript.messages.iter().any(|message| {
        matches!(message, ChatMessage::System { text, .. } if text.starts_with("Forked conversation"))
    }));
}

#[test]
fn rejected_reset_preserves_existing_surface_state() {
    let mut state = state();
    state.update(TuiEvent::SurfaceProjectionSynced(Box::new(
        SurfaceProjectionState {
            cursor: crate::surface_projection::test_surface_cursor(1),
            session_id: Some("session-1".to_string()),
            title: "Existing title".to_string(),
            usage_revision: 1,
            usage: UsageTotals {
                input_tokens: 7,
                ..UsageTotals::default()
            },
            context_revision: 1,
            context_used_tokens: 3,
            context_limit_tokens: 100,
            workflow_tasks: Vec::new(),
            current_goal: None,
            foreground_operation_id: None,
            recoverable_operation_id: None,
            goal_presentation: None,
            session_presentation: None,
            mcp_catalog: Default::default(),
        },
    )));
    state.push_message(ChatMessage::User("keep me".to_string()));

    state.update(TuiEvent::SessionProjectionReset(Box::new(
        SurfaceProjectionState {
            cursor: crate::surface_projection::test_surface_cursor(2),
            session_id: None,
            title: "Invalid ephemeral rename".to_string(),
            usage_revision: 2,
            usage: UsageTotals::default(),
            context_revision: 2,
            context_used_tokens: 0,
            context_limit_tokens: 0,
            workflow_tasks: Vec::new(),
            current_goal: None,
            foreground_operation_id: None,
            recoverable_operation_id: None,
            goal_presentation: None,
            session_presentation: Some(
                crate::surface_projection::SessionProjectionPresentation::Renamed,
            ),
            mcp_catalog: Default::default(),
        },
    )));

    assert_eq!(state.current_session_id(), Some("session-1"));
    assert_eq!(state.current_session_title(), Some("Existing title"));
    assert_eq!(state.usage().input_tokens, 7);
    assert!(matches!(
        state.transcript.messages.as_slice(),
        [ChatMessage::User(prompt)] if prompt == "keep me"
    ));
}

#[test]
fn surface_goal_projection_rejects_equal_usage_stale_snapshot() {
    let mut state = state();
    let committed = ThreadGoal {
        session_id: "goal-session".to_string(),
        objective: "new objective".to_string(),
        status: orca_core::goal_types::ThreadGoalStatus::Paused,
        token_budget: Some(10_000),
        tokens_used: 100,
        time_used_seconds: 10,
        created_at: 1,
        updated_at: 3,
    };
    let stale = ThreadGoal {
        objective: "old objective".to_string(),
        status: orca_core::goal_types::ThreadGoalStatus::Active,
        tokens_used: 10,
        time_used_seconds: 1,
        updated_at: 2,
        ..committed.clone()
    };
    let projection = |cursor, goal, goal_presentation| SurfaceProjectionState {
        cursor,
        session_id: Some("goal-session".to_string()),
        title: "Goal session".to_string(),
        usage_revision: 1,
        usage: UsageTotals::default(),
        context_revision: 1,
        context_used_tokens: 0,
        context_limit_tokens: 128_000,
        workflow_tasks: Vec::new(),
        current_goal: goal,
        foreground_operation_id: None,
        recoverable_operation_id: None,
        goal_presentation,
        session_presentation: None,
        mcp_catalog: Default::default(),
    };

    let committed_projection = projection(
        crate::surface_projection::test_surface_cursor(2),
        Some(committed.clone()),
        Some(crate::surface_projection::GoalProjectionPresentation::Updated),
    );
    state.update(TuiEvent::SurfaceProjectionSynced(Box::new(
        committed_projection.clone(),
    )));
    let goal_notice_count = |state: &AppState| {
        state.transcript.messages
                .iter()
                .filter(|message| {
                    matches!(message, ChatMessage::System { text, .. } if text.contains("new objective"))
                })
                .count()
    };
    assert_eq!(goal_notice_count(&state), 1);

    state.update(TuiEvent::SurfaceProjectionSynced(Box::new(
        committed_projection.clone(),
    )));
    assert_eq!(goal_notice_count(&state), 1, "equal replay is silent");

    state.update(TuiEvent::SurfaceProjectionSynced(Box::new(projection(
        crate::surface_projection::test_surface_cursor(2),
        Some(stale.clone()),
        Some(crate::surface_projection::GoalProjectionPresentation::Updated),
    ))));
    state.update(TuiEvent::SurfaceProjectionSynced(Box::new(projection(
        crate::surface_projection::test_surface_cursor(1),
        Some(stale.clone()),
        None,
    ))));

    state.update(TuiEvent::SurfaceProjectionSynced(Box::new(projection(
        crate::surface_projection::test_surface_cursor(3),
        Some(committed.clone()),
        None,
    ))));
    state.update(TuiEvent::SurfaceProjectionSynced(Box::new(projection(
        crate::surface_projection::test_surface_cursor(2),
        Some(stale.clone()),
        Some(crate::surface_projection::GoalProjectionPresentation::Updated),
    ))));

    let mut different_incarnation = crate::surface_projection::test_surface_cursor(4);
    let mut incarnation_bytes = [5; 16];
    incarnation_bytes[6] = 0x75;
    incarnation_bytes[8] = 0x85;
    different_incarnation.incarnation =
        orca_runtime::surface::SurfaceIncarnation::try_from_bytes(incarnation_bytes)
            .expect("different test surface incarnation");
    let after_reset = ThreadGoal {
        objective: "accepted after reset".to_string(),
        updated_at: 4,
        ..stale
    };
    let different_incarnation_projection = projection(
        different_incarnation,
        Some(after_reset.clone()),
        Some(crate::surface_projection::GoalProjectionPresentation::Updated),
    );
    state.update(TuiEvent::SurfaceProjectionSynced(Box::new(
        different_incarnation_projection.clone(),
    )));

    assert_eq!(state.current_goal(), Some(&committed));
    assert_eq!(goal_notice_count(&state), 1);

    state.update(TuiEvent::SessionProjectionReset(Box::new(
        different_incarnation_projection,
    )));
    assert_eq!(state.current_goal(), Some(&after_reset));
}

#[test]
fn surface_goal_projection_hydration_is_silent() {
    let mut state = state();
    let goal = ThreadGoal {
        session_id: "goal-session".to_string(),
        objective: "hydrate without a notice".to_string(),
        status: orca_core::goal_types::ThreadGoalStatus::Paused,
        token_budget: None,
        tokens_used: 10,
        time_used_seconds: 1,
        created_at: 1,
        updated_at: 2,
    };
    state.update(TuiEvent::SurfaceProjectionSynced(Box::new(
        SurfaceProjectionState {
            cursor: crate::surface_projection::test_surface_cursor(1),
            session_id: Some("goal-session".to_string()),
            title: "Goal session".to_string(),
            usage_revision: 1,
            usage: UsageTotals::default(),
            context_revision: 1,
            context_used_tokens: 0,
            context_limit_tokens: 128_000,
            workflow_tasks: Vec::new(),
            current_goal: Some(goal.clone()),
            foreground_operation_id: None,
            recoverable_operation_id: None,
            goal_presentation: None,
            session_presentation: None,
            mcp_catalog: Default::default(),
        },
    )));

    assert_eq!(state.current_goal(), Some(&goal));
    assert!(state.transcript.messages.is_empty());
}

#[test]
fn surface_goal_projection_presents_clear_once_per_cursor() {
    let mut state = state();
    let goal = ThreadGoal {
        session_id: "goal-session".to_string(),
        objective: "clear me".to_string(),
        status: orca_core::goal_types::ThreadGoalStatus::Paused,
        token_budget: None,
        tokens_used: 10,
        time_used_seconds: 1,
        created_at: 1,
        updated_at: 2,
    };
    let projection = |next_seq, goal, goal_presentation| SurfaceProjectionState {
        cursor: crate::surface_projection::test_surface_cursor(next_seq),
        session_id: Some("goal-session".to_string()),
        title: "Goal session".to_string(),
        usage_revision: 1,
        usage: UsageTotals::default(),
        context_revision: 1,
        context_used_tokens: 0,
        context_limit_tokens: 128_000,
        workflow_tasks: Vec::new(),
        current_goal: goal,
        foreground_operation_id: None,
        recoverable_operation_id: None,
        goal_presentation,
        session_presentation: None,
        mcp_catalog: Default::default(),
    };
    state.update(TuiEvent::SurfaceProjectionSynced(Box::new(projection(
        1,
        Some(goal),
        None,
    ))));
    let cleared = projection(
        2,
        None,
        Some(crate::surface_projection::GoalProjectionPresentation::Cleared),
    );
    state.update(TuiEvent::SurfaceProjectionSynced(Box::new(cleared.clone())));
    state.update(TuiEvent::SurfaceProjectionSynced(Box::new(cleared)));

    assert!(state.current_goal().is_none());
    assert_eq!(
        state
            .transcript
            .messages
            .iter()
            .filter(|message| {
                matches!(message, ChatMessage::System { text, .. } if text == "Goal cleared.")
            })
            .count(),
        1
    );
}

#[test]
fn surface_projection_consistency_current_goal_reconciles_session_scoped_state() {
    let mut state = state();
    state.replace_session_identity_for_test(
        Some("stale-session".to_string()),
        Some("stale title".to_string()),
    );
    state.update(TuiEvent::ToolRequested {
        id: "tool-1".to_string(),
        name: "shell".to_string(),
        target: None,
    });

    let operation_id = SurfaceOperationId::try_from_bytes([
        0x01, 0x8f, 0, 0, 0, 0, 0x70, 0, 0x80, 0, 0, 0, 0, 0, 0, 1,
    ])
    .expect("valid surface operation id");
    let goal = ThreadGoal {
        session_id: "canonical-session".to_string(),
        objective: "keep the projection canonical".to_string(),
        status: orca_core::goal_types::ThreadGoalStatus::Active,
        token_budget: Some(10_000),
        tokens_used: 42,
        time_used_seconds: 3,
        created_at: 1,
        updated_at: 2,
    };
    let expected = SurfaceProjectionState {
        cursor: crate::surface_projection::test_surface_cursor(7),
        session_id: Some("canonical-session".to_string()),
        title: "canonical title".to_string(),
        usage_revision: 7,
        usage: UsageTotals {
            input_tokens: 700,
            output_tokens: 70,
            cache_tokens: 7,
            estimated_cost_usd: 0.007,
            service: Default::default(),
        },
        context_revision: 1,
        context_used_tokens: 700,
        context_limit_tokens: 1_000,
        workflow_tasks: vec![workflow_task_summary("task-1", "Canonical task")],
        current_goal: Some(goal),
        foreground_operation_id: Some(operation_id),
        recoverable_operation_id: None,
        goal_presentation: None,
        session_presentation: None,
        mcp_catalog: Default::default(),
    };

    state.update(TuiEvent::SessionProjectionReset(Box::new(expected.clone())));

    assert_eq!(state.current_session_id(), Some("canonical-session"));
    assert_eq!(state.current_session_title(), Some("canonical title"));
    assert_eq!(state.usage(), &expected.usage);
    assert_eq!(state.context_used_tokens(), expected.context_used_tokens);
    assert_eq!(state.context_limit_tokens(), expected.context_limit_tokens);
    assert_eq!(state.workflow_tasks(), expected.workflow_tasks);
    assert_eq!(state.current_goal(), expected.current_goal.as_ref());
    assert_eq!(
        state.foreground_operation_id(),
        expected.foreground_operation_id.as_ref()
    );
    state.assert_surface_projection_consistent(&expected);

    let mut same_context_revision = expected.clone();
    same_context_revision.context_used_tokens = 25_000;
    same_context_revision.context_limit_tokens = 1_000_000;
    state.update(TuiEvent::SurfaceProjectionSynced(Box::new(
        same_context_revision,
    )));
    assert_eq!(state.context_used_tokens(), expected.context_used_tokens);
    assert_eq!(state.context_limit_tokens(), expected.context_limit_tokens);

    let mut compacted = expected.clone();
    compacted.context_revision = 2;
    compacted.context_used_tokens = 10_000;
    compacted.context_limit_tokens = 1_000_000;
    state.update(TuiEvent::SurfaceProjectionSynced(Box::new(
        compacted.clone(),
    )));
    assert_eq!(state.context_used_tokens(), 10_000);
    assert_eq!(state.context_limit_tokens(), 1_000_000);

    let mut newer_usage_with_stale_context = compacted;
    newer_usage_with_stale_context.usage_revision = 8;
    newer_usage_with_stale_context.usage.input_tokens = 800;
    newer_usage_with_stale_context.context_revision = 1;
    newer_usage_with_stale_context.context_used_tokens = 50_000;
    newer_usage_with_stale_context.context_limit_tokens = 128_000;
    state.update(TuiEvent::SurfaceProjectionSynced(Box::new(
        newer_usage_with_stale_context,
    )));
    assert_eq!(state.usage().input_tokens, 800);
    assert_eq!(state.context_used_tokens(), 10_000);
    assert_eq!(state.context_limit_tokens(), 1_000_000);

    let mut stale = expected.clone();
    stale.usage_revision = 6;
    stale.title = "stale projection title".to_string();
    stale.usage.input_tokens = 1;
    stale.foreground_operation_id = None;
    state.update(TuiEvent::SurfaceProjectionSynced(Box::new(stale)));
    assert_eq!(state.current_session_title(), Some("canonical title"));
    assert_eq!(state.usage().input_tokens, 800);
    assert_eq!(
        state.foreground_operation_id(),
        expected.foreground_operation_id.as_ref()
    );

    let mut next_session = expected.clone();
    next_session.session_id = Some("next-session".to_string());
    next_session.title = "next title".to_string();
    next_session.usage_revision = 1;
    next_session.usage.input_tokens = 12;
    next_session.context_revision = 1;
    next_session.context_used_tokens = 12_000;
    next_session.context_limit_tokens = 256_000;
    next_session.workflow_tasks.clear();
    next_session.current_goal = None;
    next_session.foreground_operation_id = None;
    state.update(TuiEvent::SurfaceProjectionSynced(Box::new(next_session)));
    assert_eq!(state.usage().input_tokens, 800);

    let mut empty = expected;
    empty.cursor = crate::surface_projection::test_surface_cursor(9);
    empty.session_id = Some("empty-session".to_string());
    empty.title = "empty title".to_string();
    empty.usage_revision = 1;
    empty.usage = UsageTotals::default();
    empty.context_revision = 1;
    empty.context_used_tokens = 0;
    empty.context_limit_tokens = 0;
    empty.workflow_tasks.clear();
    empty.current_goal = None;
    empty.foreground_operation_id = None;
    state.update(TuiEvent::SessionProjectionReset(Box::new(empty)));
    assert_eq!(state.usage(), &UsageTotals::default());
    assert_eq!(state.context_used_tokens(), 0);
    assert_eq!(state.context_limit_tokens(), 0);
}

#[test]
fn backtrack_clamps_flushed_watermark_too() {
    let mut state = state();
    state
        .transcript
        .messages
        .push(ChatMessage::User("first".to_string()));
    state
        .transcript
        .messages
        .push(ChatMessage::Assistant("reply".to_string()));
    state.transcript.flushed_count = 2;
    state.transcript.finalized_count = 2;

    state
        .transcript
        .messages
        .push(ChatMessage::User("second".to_string()));
    state
        .transcript
        .messages
        .push(ChatMessage::Assistant("reply2".to_string()));
    state.remove_after_last_user();

    assert!(state.transcript.flushed_count <= state.transcript.messages.len());
    assert_eq!(state.transcript.messages.len(), 2);
}

#[test]
fn completed_tool_event_preserves_result_kind() {
    let mut state = state();

    state.update(TuiEvent::ToolRequested {
        id: "grep-1".to_string(),
        name: "grep".to_string(),
        target: Some("needle".to_string()),
    });
    state.update(TuiEvent::ToolCompleted {
        id: "grep-1".to_string(),
        name: "grep".to_string(),
        status: "completed".to_string(),
        output: "(no matches)".to_string(),
        diff: None,
        kind: Some("no_matches".to_string()),
    });

    match &state.transcript.messages[0] {
        ChatMessage::ToolCall { kind, .. } => {
            assert_eq!(kind.as_deref(), Some("no_matches"));
        }
        other => panic!("expected tool call, got {other:?}"),
    }
}

#[test]
fn tool_call_index_matches_canonical_scan_after_mutations() {
    fn tool_call(id: &str) -> ChatMessage {
        ChatMessage::ToolCall {
            id: id.to_string(),
            name: "bash".to_string(),
            target: None,
            status: "completed".to_string(),
            output: None,
            diff: None,
            kind: None,
            expanded: false,
        }
    }

    fn assert_matches_canonical_scan(state: &AppState, ids: &[&str]) {
        state.assert_tool_call_index_consistent();
        for id in ids {
            let canonical = state.transcript.messages.iter().position(|message| {
                    matches!(message, ChatMessage::ToolCall { id: existing_id, .. } if existing_id == id)
                });
            assert_eq!(state.tool_call_message_index(id), canonical, "id={id}");
        }
    }

    let mut state = state();
    state.push_message(tool_call("first"));
    state.push_message(ChatMessage::System {
        text: "between".to_string(),
        expanded: false,
    });
    state.push_message(tool_call("duplicate"));
    state.push_message(tool_call("duplicate"));
    assert_matches_canonical_scan(&state, &["first", "duplicate", "missing"]);

    assert!(state.replace_message(0, tool_call("replacement")));
    assert_matches_canonical_scan(&state, &["first", "replacement", "duplicate", "missing"]);

    state.truncate_messages(3);
    assert_matches_canonical_scan(&state, &["replacement", "duplicate"]);

    state.retain_messages(|message| !matches!(message, ChatMessage::System { .. }));
    assert_matches_canonical_scan(&state, &["replacement", "duplicate"]);

    state.replace_messages([tool_call("history"), tool_call("history")]);
    assert_matches_canonical_scan(&state, &["replacement", "history"]);

    state.clear_messages();
    assert_matches_canonical_scan(&state, &["history"]);
}

#[test]
fn tool_output_delta_updates_matching_tool_id() {
    let mut state = state();

    state.update(TuiEvent::ToolRequested {
        id: "a".to_string(),
        name: "bash".to_string(),
        target: Some("first".to_string()),
    });
    state.update(TuiEvent::ToolRequested {
        id: "b".to_string(),
        name: "bash".to_string(),
        target: Some("second".to_string()),
    });
    state.update(TuiEvent::ToolOutputDelta {
        id: "a".to_string(),
        chunk: "one\n".to_string(),
    });

    match &state.transcript.messages[0] {
        ChatMessage::ToolCall { output, .. } => {
            assert_eq!(output.as_deref(), Some("one\n"));
        }
        other => panic!("expected tool call, got {other:?}"),
    }
    match &state.transcript.messages[1] {
        ChatMessage::ToolCall { output, .. } => assert!(output.is_none()),
        other => panic!("expected tool call, got {other:?}"),
    }
}

fn script_row(state: &AppState) -> (Option<String>, String, Option<String>) {
    state
        .transcript
        .messages
        .iter()
        .rev()
        .find_map(|message| match message {
            ChatMessage::ToolCall {
                target,
                status,
                output,
                ..
            } => Some((target.clone(), status.clone(), output.clone())),
            _ => None,
        })
        .expect("a tool row")
}

fn script_request(state: &mut AppState, id: &str, script: Option<&str>) {
    state.update(TuiEvent::ToolRequested {
        id: id.to_string(),
        name: "run_script".to_string(),
        target: None,
    });
    if let Some(script) = script {
        state.update(TuiEvent::ToolScript {
            id: id.to_string(),
            script: script.to_string(),
        });
    }
}

fn script_chunk(state: &mut AppState, id: &str, chunk: &str) {
    state.update(TuiEvent::ToolOutputDelta {
        id: id.to_string(),
        chunk: chunk.to_string(),
    });
}

fn script_end(state: &mut AppState, id: &str, status: &str, output: &str) {
    state.update(TuiEvent::ToolCompleted {
        id: id.to_string(),
        name: "run_script".to_string(),
        status: status.to_string(),
        output: output.to_string(),
        diff: None,
        kind: None,
    });
}

const SCRIPT_CALL_LINE: &str = "  1   git_status {} · ok · 4ms · 9 B\n";

#[test]
fn a_script_row_keeps_its_script_and_calls_after_it_ends() {
    let mut state = state();
    script_request(&mut state, "s1", Some("return 1;"));
    script_chunk(&mut state, "s1", SCRIPT_CALL_LINE);
    script_chunk(&mut state, "s1", "1 tool call · 5ms\n");
    script_end(&mut state, "s1", "completed", "1");

    assert_eq!(
        script_row(&state),
        (
            Some("1 tool call · 5ms".to_string()),
            "completed".to_string(),
            Some(
                "Script\n 1 │ return 1;\nCalls\n  1   git_status {} · ok · 4ms · 9 B\nReturned to the model · 1 B\n 1"
                    .to_string()
            ),
        )
    );
}

#[test]
fn the_calls_a_scripts_record_holds_are_shown_once() {
    let whole = format!("{SCRIPT_CALL_LINE}1 tool call · 5ms\n");
    let recorded = |state: &mut AppState| {
        state.update(TuiEvent::ToolOutputAt {
            id: "s1".to_string(),
            offset: 0,
            chunk: whole.clone(),
        });
    };
    let expected = (
        Some("1 tool call · 5ms".to_string()),
        "completed".to_string(),
        Some(
            "Script\n 1 │ return 1;\nCalls\n  1   git_status {} · ok · 4ms · 9 B\nReturned to the model · 1 B\n 1"
                .to_string(),
        ),
    );

    // A session that watched the script: the record repeats what it saw.
    let mut watched = state();
    script_request(&mut watched, "s1", Some("return 1;"));
    script_chunk(&mut watched, "s1", SCRIPT_CALL_LINE);
    script_chunk(&mut watched, "s1", "1 tool call · 5ms\n");
    recorded(&mut watched);
    script_end(&mut watched, "s1", "completed", "1");
    recorded(&mut watched);
    assert_eq!(script_row(&watched), expected);

    // A session that joined late and saw only the end of it.
    let mut joined = state();
    script_request(&mut joined, "s1", Some("return 1;"));
    script_chunk(&mut joined, "s1", "1 tool call · 5ms\n");
    recorded(&mut joined);
    script_end(&mut joined, "s1", "completed", "1");
    assert_eq!(script_row(&joined), expected);
}

#[test]
fn a_session_that_joined_after_the_request_shows_the_recorded_calls_with_the_result() {
    let mut state = state();
    state.update(TuiEvent::ToolOutputAt {
        id: "s1".to_string(),
        offset: 0,
        chunk: format!("{SCRIPT_CALL_LINE}1 tool call · 5ms\n"),
    });
    script_end(&mut state, "s1", "completed", "1");

    assert_eq!(
        script_row(&state),
        (
            Some("1 tool call · 5ms".to_string()),
            "completed".to_string(),
            Some(
                "Calls\n  1   git_status {} · ok · 4ms · 9 B\nReturned to the model · 1 B\n 1"
                    .to_string()
            ),
        )
    );

    // Recorded output waits for its own call's result, whatever ends first.
    state.update(TuiEvent::ToolOutputAt {
        id: "s2".to_string(),
        offset: 0,
        chunk: "1 tool call · 5ms\n".to_string(),
    });
    script_end(&mut state, "s3", "completed", "3");
    assert_eq!(script_row(&state).0, None, "not another call's");
    script_end(&mut state, "s2", "completed", "2");
    assert_eq!(
        script_row(&state),
        (
            Some("1 tool call · 5ms".to_string()),
            "completed".to_string(),
            Some("Returned to the model · 1 B\n 2".to_string()),
        )
    );
}

#[test]
fn recorded_output_leaves_a_row_rebuilt_from_the_record_as_it_is() {
    let mut state = state();
    let rebuilt = "Script\n 1 │ return 1;\nReturned to the model · 1 B\n 1";
    state.replace_messages([ChatMessage::ToolCall {
        id: "s1".to_string(),
        name: "run_script".to_string(),
        target: Some("0 tool calls · 2ms".to_string()),
        status: "completed".to_string(),
        output: Some(rebuilt.to_string()),
        diff: None,
        kind: None,
        expanded: false,
    }]);

    state.update(TuiEvent::ToolOutputAt {
        id: "s1".to_string(),
        offset: 0,
        chunk: "0 tool calls · 2ms\n".to_string(),
    });

    assert_eq!(
        script_row(&state),
        (
            Some("0 tool calls · 2ms".to_string()),
            "completed".to_string(),
            Some(rebuilt.to_string()),
        )
    );
}

#[test]
fn recorded_output_of_another_tool_takes_the_place_of_what_the_row_held_from_there() {
    let mut state = state();
    state.update(TuiEvent::ToolRequested {
        id: "a".to_string(),
        name: "bash".to_string(),
        target: None,
    });
    state.update(TuiEvent::ToolOutputDelta {
        id: "a".to_string(),
        chunk: "one\ntw".to_string(),
    });
    state.update(TuiEvent::ToolOutputAt {
        id: "a".to_string(),
        offset: 4,
        chunk: "two\n".to_string(),
    });
    // Past the end of what the row holds, and inside a character of it.
    state.update(TuiEvent::ToolOutputAt {
        id: "a".to_string(),
        offset: 99,
        chunk: "é".to_string(),
    });
    state.update(TuiEvent::ToolOutputAt {
        id: "a".to_string(),
        offset: 9,
        chunk: "!".to_string(),
    });

    assert_eq!(script_row(&state).2.as_deref(), Some("one\ntwo\n!"),);
}

#[test]
fn a_running_script_row_shows_what_has_arrived() {
    let mut state = state();
    script_request(&mut state, "s1", Some("return 1;"));
    script_chunk(&mut state, "s1", SCRIPT_CALL_LINE);

    assert_eq!(
        script_row(&state),
        (
            None,
            "running".to_string(),
            Some("Script\n 1 │ return 1;\nCalls\n  1   git_status {} · ok · 4ms · 9 B".to_string()),
        )
    );
}

#[test]
fn a_failed_script_row_says_failed() {
    let mut state = state();
    script_request(&mut state, "s1", Some("return 1;"));
    script_chunk(&mut state, "s1", SCRIPT_CALL_LINE);
    script_chunk(&mut state, "s1", "1 tool call · 5ms\n");
    script_end(&mut state, "s1", "failed", "Error: boom (script.js:1:7)");

    let (_, status, output) = script_row(&state);
    assert_eq!(status, "failed");
    let output = output.expect("output");
    assert!(
        output.ends_with("Failed\n Error: boom (script.js:1:7)"),
        "{output}"
    );
}

#[test]
fn a_script_row_without_its_script_still_shows_calls_and_result() {
    let mut state = state();
    script_request(&mut state, "s1", None);
    script_chunk(&mut state, "s1", SCRIPT_CALL_LINE);
    script_chunk(&mut state, "s1", "1 tool call · 5ms\n");
    script_end(&mut state, "s1", "completed", "1");

    assert_eq!(
        script_row(&state).2.as_deref(),
        Some("Calls\n  1   git_status {} · ok · 4ms · 9 B\nReturned to the model · 1 B\n 1")
    );
}

#[test]
fn a_script_result_with_no_request_still_gets_its_body() {
    let mut state = state();
    script_end(&mut state, "late", "completed", "1");

    assert_eq!(
        script_row(&state).2.as_deref(),
        Some("Returned to the model · 1 B\n 1")
    );
}

#[test]
fn chunks_of_another_tool_still_go_to_its_output() {
    let mut state = state();
    state.update(TuiEvent::ToolRequested {
        id: "b1".to_string(),
        name: "read_file".to_string(),
        target: Some("a.rs".to_string()),
    });
    script_chunk(&mut state, "b1", "partial");

    let (target, _, output) = script_row(&state);
    assert_eq!(output.as_deref(), Some("partial"));
    assert_eq!(target.as_deref(), Some("a.rs"));
}

#[test]
fn two_script_rows_do_not_share_their_calls() {
    let mut state = state();
    script_request(&mut state, "s1", Some("return 1;"));
    script_request(&mut state, "s2", Some("return 2;"));
    script_chunk(&mut state, "s1", "  1   one {} · ok · 1ms · 1 B\n");
    script_chunk(&mut state, "s2", "  1   two {} · ok · 2ms · 2 B\n");

    let outputs: Vec<String> = state
        .transcript
        .messages
        .iter()
        .filter_map(|message| match message {
            ChatMessage::ToolCall { output, .. } => output.clone(),
            _ => None,
        })
        .collect();
    assert_eq!(
        outputs,
        [
            "Script\n 1 │ return 1;\nCalls\n  1   one {} · ok · 1ms · 1 B",
            "Script\n 1 │ return 2;\nCalls\n  1   two {} · ok · 2ms · 2 B",
        ]
    );
}

#[test]
fn a_reused_call_id_starts_a_new_script_run() {
    let mut state = state();
    script_request(&mut state, "s1", Some("return 1;"));
    script_chunk(&mut state, "s1", "  1   one {} · ok · 1ms · 1 B\n");
    script_chunk(&mut state, "s1", "1 tool call · 2ms\n");
    script_end(&mut state, "s1", "completed", "1");

    script_request(&mut state, "s1", Some("return 2;"));
    let running = script_row(&state);
    script_chunk(&mut state, "s1", "  1   two {} · ok · 3ms · 2 B\n");
    script_chunk(&mut state, "s1", "1 tool call · 4ms\n");
    script_end(&mut state, "s1", "completed", "22");

    assert_eq!(
        running,
        (
            None,
            "running".to_string(),
            Some("Script\n 1 │ return 2;".to_string())
        )
    );
    let outputs: Vec<(Option<String>, Option<String>)> = state
        .transcript
        .messages
        .iter()
        .filter_map(|message| match message {
            ChatMessage::ToolCall { target, output, .. } => Some((target.clone(), output.clone())),
            _ => None,
        })
        .collect();
    assert_eq!(
        outputs,
        [
            (
                Some("1 tool call · 2ms".to_string()),
                Some(
                    "Script\n 1 │ return 1;\nCalls\n  1   one {} · ok · 1ms · 1 B\nReturned to the model · 1 B\n 1"
                        .to_string()
                ),
            ),
            (
                Some("1 tool call · 4ms".to_string()),
                Some(
                    "Script\n 1 │ return 2;\nCalls\n  1   two {} · ok · 3ms · 2 B\nReturned to the model · 2 B\n 22"
                        .to_string()
                ),
            ),
        ]
    );
}

#[test]
fn a_reused_call_id_received_before_its_request_starts_a_new_script_run() {
    let mut state = state();
    script_request(&mut state, "s1", Some("return 1;"));
    script_chunk(&mut state, "s1", "  1   one {} · ok · 1ms · 1 B\n");
    script_chunk(&mut state, "s1", "1 tool call · 2ms\n");
    script_end(&mut state, "s1", "completed", "1");

    state.update(TuiEvent::ToolCallProgress {
        id: "s1".to_string(),
        name: Some("run_script".to_string()),
        arguments_bytes: 30,
    });
    script_request(&mut state, "s1", Some("return 2;"));
    script_chunk(&mut state, "s1", "  1   two {} · ok · 3ms · 2 B\n");
    script_chunk(&mut state, "s1", "1 tool call · 4ms\n");
    script_end(&mut state, "s1", "completed", "22");

    assert_eq!(
        script_row(&state),
        (
            Some("1 tool call · 4ms".to_string()),
            "completed".to_string(),
            Some(
                "Script\n 1 │ return 2;\nCalls\n  1   two {} · ok · 3ms · 2 B\nReturned to the model · 2 B\n 22"
                    .to_string()
            ),
        )
    );
}

#[test]
fn clearing_the_transcript_forgets_script_runs() {
    let mut state = state();
    script_request(&mut state, "s1", Some("return 1;"));
    assert_eq!(state.transcript.script_runs.len(), 1);

    state.clear_messages();
    assert!(state.transcript.script_runs.is_empty());

    script_request(&mut state, "s2", Some("return 2;"));
    state.replace_messages(Vec::new());
    assert!(state.transcript.script_runs.is_empty());
}

#[test]
fn completed_tool_event_replaces_live_preview_with_canonical_output() {
    let mut state = state();

    state.update(TuiEvent::ToolRequested {
        id: "bash-preview".to_string(),
        name: "bash".to_string(),
        target: Some("printf output".to_string()),
    });
    state.update(TuiEvent::ToolOutputDelta {
        id: "bash-preview".to_string(),
        chunk: "live preview".to_string(),
    });
    state.update(TuiEvent::ToolCompleted {
        id: "bash-preview".to_string(),
        name: "bash".to_string(),
        status: "completed".to_string(),
        output: "canonical bounded output".to_string(),
        diff: None,
        kind: None,
    });

    match &state.transcript.messages[0] {
        ChatMessage::ToolCall { output, .. } => {
            assert_eq!(output.as_deref(), Some("canonical bounded output"));
        }
        other => panic!("expected tool call, got {other:?}"),
    }
}

#[test]
fn tool_call_progress_creates_and_updates_running_row() {
    let mut state = state();

    state.update(TuiEvent::ToolCallProgress {
        id: "call_1".to_string(),
        name: Some("write_file".to_string()),
        arguments_bytes: 12_345,
    });
    state.update(TuiEvent::ToolCallProgress {
        id: "call_1".to_string(),
        name: Some("write_file".to_string()),
        arguments_bytes: 24_690,
    });
    state.update(TuiEvent::ToolRequested {
        id: "call_1".to_string(),
        name: "write_file".to_string(),
        target: Some("big.js".to_string()),
    });

    assert_eq!(state.transcript.messages.len(), 1);
    match &state.transcript.messages[0] {
        ChatMessage::ToolCall {
            name,
            target,
            status,
            output,
            ..
        } => {
            assert_eq!(name, "write_file");
            assert_eq!(target.as_deref(), Some("big.js"));
            assert_eq!(status, "running");
            assert_eq!(output.as_deref(), Some("receiving arguments... 24.1 KB"));
        }
        other => panic!("expected tool progress row, got {other:?}"),
    }
}

#[test]
fn tool_call_progress_ignores_panel_owned_tools() {
    let mut state = state();

    state.update(TuiEvent::ToolCallProgress {
        id: "plan-1".to_string(),
        name: Some("update_plan".to_string()),
        arguments_bytes: 1024,
    });
    state.update(TuiEvent::ToolCallProgress {
        id: "subagent-1".to_string(),
        name: Some("subagent".to_string()),
        arguments_bytes: 2048,
    });

    assert!(state.transcript.messages.is_empty());
}

#[test]
fn terminal_events_remove_orphan_receiving_tool_progress() {
    let mut state = state();

    state.update(TuiEvent::ToolCallProgress {
        id: "call_1".to_string(),
        name: Some("write_file".to_string()),
        arguments_bytes: 12_345,
    });
    state.update(TuiEvent::Error("failed to parse tool call".to_string()));

    assert!(
        state.transcript.messages.iter().all(|message| {
            !matches!(message, ChatMessage::ToolCall { status, .. } if status == "receiving")
        }),
        "error should clear orphan receiving rows: {:?}",
        state.transcript.messages
    );

    state.update(TuiEvent::ToolCallProgress {
        id: "call_2".to_string(),
        name: Some("write_file".to_string()),
        arguments_bytes: 24_690,
    });
    state.update(TuiEvent::SessionCompleted {
        status: "cancelled".to_string(),
    });

    assert!(
        state.transcript.messages.iter().all(|message| {
            !matches!(message, ChatMessage::ToolCall { status, .. } if status == "receiving")
        }),
        "completion should clear orphan receiving rows: {:?}",
        state.transcript.messages
    );
}

#[test]
fn clearing_receiving_progress_preserves_finalized_prefix_boundaries() {
    let mut state = state();
    state.transcript.messages.push(ChatMessage::ToolCall {
        id: "frozen".to_string(),
        name: "write_file".to_string(),
        target: None,
        status: "receiving".to_string(),
        output: Some("receiving arguments... 1 KB".to_string()),
        diff: None,
        kind: None,
        expanded: false,
    });
    state.transcript.finalized_count = 1;
    state.transcript.flushed_count = 1;

    state.update(TuiEvent::ToolCallProgress {
        id: "live".to_string(),
        name: Some("write_file".to_string()),
        arguments_bytes: 24_690,
    });
    state.update(TuiEvent::Error("failed".to_string()));

    assert_eq!(state.transcript.finalized_count, 1);
    assert_eq!(state.transcript.flushed_count, 1);
    assert_eq!(state.transcript.messages.len(), 2);
    match &state.transcript.messages[0] {
        ChatMessage::ToolCall { id, status, .. } => {
            assert_eq!(id, "frozen");
            assert_eq!(status, "receiving");
        }
        other => panic!("finalized prefix should be preserved, got {other:?}"),
    }
    assert!(matches!(
        state.transcript.messages[1],
        ChatMessage::Diagnostic(_)
    ));
}

fn expanded_at(state: &AppState, index: usize) -> bool {
    match &state.transcript.messages[index] {
        ChatMessage::ToolCall { expanded, .. }
        | ChatMessage::Reasoning { expanded, .. }
        | ChatMessage::System { expanded, .. } => *expanded,
        other => panic!("not a collapsible message: {other:?}"),
    }
}

#[test]
fn e_expands_the_tool_output_behind_a_one_line_thinking_row() {
    let mut state = state();
    state.push_message(tool_call(
        "bash",
        Some("ls -la"),
        "completed",
        Some("total 8\n.\n..\n.git\nREADME.md\ndone"),
        false,
    ));
    state.push_message(ChatMessage::Reasoning {
        text: "Mock reasoning.".to_string(),
        expanded: false,
    });
    state.push_message(ChatMessage::Assistant("done".to_string()));

    assert!(state.toggle_latest_expandable());
    assert!(
        expanded_at(&state, 0),
        "the output its hint offers to expand"
    );
    assert!(
        !expanded_at(&state, 1),
        "a thinking row with nothing hidden"
    );
}

#[test]
fn e_passes_over_a_later_tool_output_that_has_nothing_hidden() {
    let mut state = state();
    state.push_message(tool_call(
        "bash",
        Some("ls"),
        "completed",
        Some("a\nb\nc\nd\ne"),
        false,
    ));
    state.push_message(tool_call(
        "bash",
        Some("true"),
        "completed",
        Some("ok"),
        false,
    ));

    assert!(state.toggle_latest_expandable());
    assert!(expanded_at(&state, 0));
    assert!(!expanded_at(&state, 1));
}

#[test]
fn e_opens_long_thinking_when_no_tool_output_can_change() {
    let mut state = state();
    state.push_message(tool_call(
        "bash",
        Some("true"),
        "completed",
        Some("ok"),
        false,
    ));
    state.push_message(ChatMessage::Reasoning {
        text: "first thought\nsecond thought\nthird thought".to_string(),
        expanded: false,
    });

    assert!(state.toggle_latest_expandable());
    assert!(!expanded_at(&state, 0));
    assert!(expanded_at(&state, 1));
}

#[test]
fn e_does_nothing_when_nothing_can_change() {
    let mut state = state();
    state.push_message(tool_call(
        "bash",
        Some("true"),
        "completed",
        Some("ok"),
        false,
    ));
    state.push_message(ChatMessage::Reasoning {
        text: "Mock reasoning.".to_string(),
        expanded: false,
    });

    assert!(!state.toggle_latest_expandable());
    assert!(!expanded_at(&state, 0) && !expanded_at(&state, 1));
}

#[test]
fn toggle_latest_expandable_flips_expanded_state() {
    let mut state = state();

    state.update(TuiEvent::ToolRequested {
        id: "tool-1".to_string(),
        name: "grep".to_string(),
        target: None,
    });

    assert!(state.toggle_latest_expandable());
    match &state.transcript.messages[0] {
        ChatMessage::ToolCall { expanded, .. } => assert!(*expanded),
        other => panic!("expected tool call, got {other:?}"),
    }
}

#[test]
fn toggle_expandable_at_flips_the_message_at_that_index_and_reports_the_change() {
    let mut state = state();
    state.push_message(tool_call("bash", None, "completed", Some("a\nb"), false));

    assert!(state.toggle_expandable_at(0));
    assert!(matches!(
        &state.transcript.messages[0],
        ChatMessage::ToolCall { expanded: true, .. }
    ));

    assert!(state.toggle_expandable_at(0));
    assert!(matches!(
        &state.transcript.messages[0],
        ChatMessage::ToolCall {
            expanded: false,
            ..
        }
    ));
}

#[test]
fn toggle_expandable_at_refuses_a_message_already_flushed_to_scrollback() {
    let mut state = state();
    state.push_message(tool_call("bash", None, "completed", Some("a"), false));
    state.push_message(tool_call("bash", None, "completed", Some("b"), false));
    // Simulate the render loop flushing the first tool into scrollback.
    state.transcript.flushed_count = 1;

    assert!(
        !state.toggle_expandable_at(0),
        "a flushed message must stay frozen"
    );
    assert!(matches!(
        &state.transcript.messages[0],
        ChatMessage::ToolCall {
            expanded: false,
            ..
        }
    ));

    assert!(
        state.toggle_expandable_at(1),
        "a live message beyond flushed_count can still toggle"
    );
    assert!(matches!(
        &state.transcript.messages[1],
        ChatMessage::ToolCall { expanded: true, .. }
    ));
}

#[test]
fn toggle_expandable_at_ignores_out_of_range_and_non_collapsible_messages() {
    let mut state = state();
    state.push_message(ChatMessage::Assistant("hi".into()));

    assert!(
        !state.toggle_expandable_at(0),
        "Assistant is not collapsible"
    );
    assert!(!state.toggle_expandable_at(5), "index is out of range");
}

#[test]
fn shift_e_toggles_every_collapsible_message_in_the_live_pane() {
    let mut state = state();
    state.push_message(tool_call("bash", None, "completed", Some("a\nb\nc"), false));
    state.push_message(ChatMessage::Reasoning {
        text: "x\ny".into(),
        expanded: false,
    });

    assert!(state.toggle_all_expandable());
    assert!(matches!(
        &state.transcript.messages[0],
        ChatMessage::ToolCall { expanded: true, .. }
    ));
    assert!(matches!(
        &state.transcript.messages[1],
        ChatMessage::Reasoning { expanded: true, .. }
    ));

    assert!(state.toggle_all_expandable());
    assert!(matches!(
        &state.transcript.messages[0],
        ChatMessage::ToolCall {
            expanded: false,
            ..
        }
    ));
    assert!(matches!(
        &state.transcript.messages[1],
        ChatMessage::Reasoning {
            expanded: false,
            ..
        }
    ));
}

#[test]
fn toggle_all_expandable_treats_a_mixed_pane_as_not_fully_expanded() {
    // If even one collapsible message is closed, the whole pane counts as
    // "not fully expanded", so the first press must expand everything —
    // not, say, collapse the one message that already happened to be open.
    let mut state = state();
    state.push_message(tool_call("bash", None, "completed", Some("a"), true));
    state.push_message(tool_call("bash", None, "completed", Some("b"), false));

    assert!(state.toggle_all_expandable());
    assert!(matches!(
        &state.transcript.messages[0],
        ChatMessage::ToolCall { expanded: true, .. }
    ));
    assert!(matches!(
        &state.transcript.messages[1],
        ChatMessage::ToolCall { expanded: true, .. }
    ));
}

#[test]
fn toggle_all_expandable_only_affects_the_live_pane() {
    let mut state = state();
    state.push_message(tool_call("bash", None, "completed", Some("a"), false));
    state.push_message(tool_call("bash", None, "completed", Some("b"), false));
    state.transcript.flushed_count = 1;

    assert!(state.toggle_all_expandable());
    assert!(
        matches!(
            &state.transcript.messages[0],
            ChatMessage::ToolCall {
                expanded: false,
                ..
            }
        ),
        "flushed tool must stay collapsed"
    );
    assert!(matches!(
        &state.transcript.messages[1],
        ChatMessage::ToolCall { expanded: true, .. }
    ));
}

// `Ctrl+Enter` steers a follow-up into the running turn. Once the runtime
// accepts it, it joins the transcript where the user sent it: the reply
// streamed so far stays above it, and what the model writes next lands
// below, where it can answer the follow-up.
#[test]
fn a_steered_follow_up_joins_the_running_turn_as_the_users_message() {
    let mut state = state();
    state.enter_running();
    // Whole lines: the streaming assembler holds a partial line back until it
    // ends or the stream is finished.
    state.update(TuiEvent::MessageDelta("Reading the crate\n".into()));

    state.update(TuiEvent::PromptSteered {
        prompt: "also check the tests".into(),
    });
    state.update(TuiEvent::MessageDelta("Checking the tests too\n".into()));

    let texts = state
        .transcript
        .messages
        .iter()
        .map(|message| match message {
            ChatMessage::User(text) => format!("user: {text}"),
            ChatMessage::Assistant(text) | ChatMessage::AssistantChunk { text, .. } => {
                format!("assistant: {}", text.trim_end())
            }
            other => format!("{other:?}"),
        })
        .collect::<Vec<_>>();
    assert_eq!(
        texts,
        [
            "assistant: Reading the crate",
            "user: also check the tests",
            "assistant: Checking the tests too",
        ]
    );
    assert_eq!(
        state.status,
        AppStatus::Running,
        "steering does not end the turn"
    );
}

#[test]
fn toggle_all_expandable_returns_false_when_nothing_is_collapsible() {
    let mut state = state();
    state.push_message(ChatMessage::Assistant("hi".into()));

    assert!(!state.toggle_all_expandable());
}

// A notice written as one long line only becomes several rows once the
// transcript wraps it, so whether `e` can expand it follows the width the
// transcript last drew at — the width that decided whether the renderer drew
// its `└ +N lines` row.
#[test]
fn e_expands_a_one_line_notice_only_where_the_transcript_wraps_it() {
    let mut state = state();
    state.push_message(ChatMessage::System {
        text: "word ".repeat(40),
        expanded: false,
    });

    state.viewport.transcript_area = Some(ratatui::layout::Rect::new(0, 0, 400, 20));
    assert!(
        !state.toggle_latest_expandable(),
        "one row at 400 columns has nothing to expand"
    );

    state.viewport.transcript_area = Some(ratatui::layout::Rect::new(0, 0, 60, 20));
    assert!(state.toggle_latest_expandable());
    assert!(matches!(
        &state.transcript.messages[0],
        ChatMessage::System { expanded: true, .. }
    ));
}

// A long system notice (more than two lines) is collapsible through the same
// `transcript_hit::is_collapsible` predicate as a tool call or a reasoning
// block, so it must flip through all three entry points: the `e` key
// (`toggle_latest_expandable`), a mouse click (`toggle_expandable_at`, what
// `input_event_actions` calls when a `collapsible_hit_areas` rect is hit),
// and `Shift+E` (`toggle_all_expandable`). A short (<=2 line) notice must
// refuse all three, exactly like a message that isn't collapsible at all.

#[test]
fn e_toggles_a_long_system_notice() {
    let mut state = state();
    state.push_message(ChatMessage::System {
        text: "one\ntwo\nthree".to_string(),
        expanded: false,
    });

    assert!(state.toggle_latest_expandable());
    assert!(matches!(
        &state.transcript.messages[0],
        ChatMessage::System { expanded: true, .. }
    ));
}

#[test]
fn a_click_toggles_a_long_system_notice_but_not_a_short_one() {
    let mut state = state();
    state.push_message(ChatMessage::System {
        text: "one line only".to_string(),
        expanded: false,
    });
    state.push_message(ChatMessage::System {
        text: "one\ntwo\nthree".to_string(),
        expanded: false,
    });

    assert!(
        !state.toggle_expandable_at(0),
        "a one-line notice has nothing to expand"
    );
    assert!(state.toggle_expandable_at(1));
    assert!(matches!(
        &state.transcript.messages[1],
        ChatMessage::System { expanded: true, .. }
    ));
}

#[test]
fn shift_e_toggles_a_long_system_notice_alongside_a_tool_call() {
    let mut state = state();
    state.push_message(tool_call("bash", None, "completed", Some("a\nb\nc"), false));
    state.push_message(ChatMessage::System {
        text: "one\ntwo\nthree".to_string(),
        expanded: false,
    });

    assert!(state.toggle_all_expandable());
    assert!(matches!(
        &state.transcript.messages[0],
        ChatMessage::ToolCall { expanded: true, .. }
    ));
    assert!(matches!(
        &state.transcript.messages[1],
        ChatMessage::System { expanded: true, .. }
    ));

    assert!(state.toggle_all_expandable());
    assert!(matches!(
        &state.transcript.messages[1],
        ChatMessage::System {
            expanded: false,
            ..
        }
    ));
}

#[test]
fn workflow_panel_state_defaults_to_empty() {
    let state = state();

    assert_eq!(state.panel_mode, PanelMode::Conversation);
    assert_eq!(state.workflow_selected_index(), 0);
    assert!(state.workflow_tasks().is_empty());
}

#[test]
fn show_workflows_preserves_available_selection() {
    let mut state = state();
    state.replace_workflow_tasks_for_test(vec![
        BackgroundTaskSummary {
            id: "task-1".to_string(),
            parent_task_id: None,
            task_type: TaskType::Workflow,
            status: TaskStatus::Running,
            is_backgrounded: false,
            lifetime: TaskLifetime::Task,
            description: "demo".to_string(),
            created_at_ms: 1_000,
            sequence: 0,
            started_at_ms: Some(1_000),
            completed_at_ms: None,
            command: None,
            agent_type: None,
            server: None,
            tool: None,
            pending_tool_call: None,
            name: Some("audit".to_string()),
            workflow_run_id: Some("workflow-run-1".to_string()),
            phase_count: Some(2),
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
            publication_revision: None,
        },
        workflow_task_summary("task-2", "repair"),
    ]);
    state.select_workflow_index_for_test(1);

    crate::surfaces::goals_workflows::open_workflows_for_test(&mut state);

    assert_eq!(state.command_surface.as_ref().unwrap().selected, 1);
    assert_eq!(state.workflow_selected_index(), 1);
}

#[test]
fn workflow_panel_selection_moves_within_available_tasks() {
    let mut state = state();
    state.replace_workflow_tasks_for_test(vec![
        workflow_task_summary("task-1", "audit"),
        workflow_task_summary("task-2", "repair"),
    ]);

    state.select_next_workflow_task();
    assert_eq!(state.workflow_selected_index(), 1);

    state.select_next_workflow_task();
    assert_eq!(state.workflow_selected_index(), 1);

    state.select_previous_workflow_task();
    assert_eq!(state.workflow_selected_index(), 0);

    state.replace_workflow_tasks_for_test(Vec::new());
    state.select_next_workflow_task();
    assert_eq!(state.workflow_selected_index(), 0);
}

#[test]
fn selected_background_approval_task_opens_approval_dialog() {
    let mut state = state();
    let mut task = workflow_task_summary("task-approval", "approval");
    task.task_type = TaskType::MainSession;
    task.status = TaskStatus::ApprovalRequired;
    task.is_backgrounded = true;
    task.pending_tool_call = Some(orca_core::task_types::PendingToolCallSummary {
        id: "mock-tool-1".to_string(),
        name: "task_list".to_string(),
        action: orca_core::approval_types::ActionKind::Read,
        target: Some("background task".to_string()),
        arguments: "{\"limit\":1}".to_string(),
    });
    state.replace_workflow_tasks_for_test(vec![task]);

    assert!(state.open_selected_background_approval_dialog());

    assert_eq!(state.status, AppStatus::WaitingApproval);
    let dialog = state.approval_dialog.as_ref().expect("approval dialog");
    assert_eq!(dialog.tool, "task_list");
    assert_eq!(dialog.target.as_deref(), Some("background task"));
    assert_eq!(dialog.background_task_id.as_deref(), Some("task-approval"));
    assert_eq!(dialog.diff.as_deref(), Some("{\"limit\":1}"));
}

#[test]
fn foreground_claimed_background_approval_can_reopen_dialog() {
    let mut state = state();
    let mut task = workflow_task_summary("task-approval", "approval");
    task.task_type = TaskType::MainSession;
    task.status = TaskStatus::ApprovalRequired;
    task.is_backgrounded = false;
    task.pending_tool_call = Some(orca_core::task_types::PendingToolCallSummary {
        id: "mock-tool-1".to_string(),
        name: "task_list".to_string(),
        action: orca_core::approval_types::ActionKind::Read,
        target: Some("foreground claimed task".to_string()),
        arguments: "{}".to_string(),
    });
    state.replace_workflow_tasks_for_test(vec![task]);

    assert!(state.open_selected_background_approval_dialog());
    assert_eq!(
        state
            .approval_dialog
            .as_ref()
            .and_then(|dialog| dialog.background_task_id.as_deref()),
        Some("task-approval")
    );
}

#[test]
fn show_agents_uses_dedicated_panel_mode() {
    let mut state = state();
    state.show_agents();

    assert_eq!(state.panel_mode, PanelMode::Agents);
    assert_eq!(state.agent_selected_index(), 0);
}

#[test]
fn agent_workspace_selection_tracks_identity_across_task_refresh() {
    let mut state = state();
    let mut first = workflow_task_summary("agent-first", "first");
    first.task_type = TaskType::Subagent;
    first.created_at_ms = 1_000;
    first.started_at_ms = Some(1_000);
    let mut second = workflow_task_summary("agent-second", "second");
    second.task_type = TaskType::Subagent;
    second.created_at_ms = 2_000;
    second.started_at_ms = Some(2_000);
    state.replace_workflow_tasks_for_test(vec![second.clone(), first.clone()]);
    state.show_agents();
    state.select_next_agent();

    assert_eq!(
        state.selected_agent_row().map(|row| row.identity()),
        Some(crate::agent_workspace::AgentWorkspaceIdentity::Task(
            "agent-second".to_string()
        ))
    );

    first.last_activity_at_ms = Some(9_000);
    second.last_activity_at_ms = Some(3_000);
    state.apply_workflow_tasks_for_test(vec![first, second]);

    assert_eq!(state.agent_selected_index(), 1);
    assert_eq!(
        state.selected_agent_row().map(|row| row.identity()),
        Some(crate::agent_workspace::AgentWorkspaceIdentity::Task(
            "agent-second".to_string()
        ))
    );
}

#[test]
fn terminal_surface_task_is_not_selectable_in_conversation_dock() {
    let mut state = state();
    let mut task = workflow_task_summary("agent-child", "child");
    task.task_type = TaskType::Subagent;
    task.status = TaskStatus::Completed;
    task.completed_at_ms = Some(2_000);
    task.publication_revision = Some(3);
    state.apply_workflow_tasks_for_test(vec![task]);

    state.agent_dock_selected_task_id = Some("agent-child".to_string());
    assert!(state.selected_agent_dock_task().is_none());
    assert!(matches!(
        state.selected_agent_row(),
        Some(crate::agent_workspace::AgentWorkspaceRow::Subagent { task, .. })
            if task.status == TaskStatus::Completed
    ));
}

#[test]
fn main_turn_usage_is_recorded_while_reading_an_agent_transcript() {
    use orca_runtime::surface::{SurfaceTaskId, TaskRevision, TaskTranscriptSnapshot};

    for open_before_turn in [false, true] {
        let mut state = state();
        let actions = state.event_tx.clone();
        let mut task = workflow_task_summary("agent-child", "child");
        task.task_type = TaskType::Subagent;
        task.publication_revision = Some(7);
        state.replace_workflow_tasks_for_test(vec![task]);

        let owner = SurfaceOperationId::try_from_bytes(*uuid::Uuid::now_v7().as_bytes()).unwrap();
        let deliver = |state: &mut AppState, seq, event: TuiEvent| {
            state.update(event.at_operation_cursor(
                true,
                &crate::surface_projection::test_surface_cursor(seq),
                &owner,
            ));
        };
        let open_transcript = |state: &mut AppState| {
            assert!(crate::agent_workspace_actions::open_agent_task(
                state,
                &actions,
                "agent-child",
            ));
            let request = state.task_transcript().unwrap().request.clone();
            state.update(TuiEvent::TaskTranscriptResult {
                request,
                result: crate::protocol::TaskTranscriptResult::Found(TaskTranscriptSnapshot {
                    task_id: SurfaceTaskId::try_new("agent-child").unwrap(),
                    task_revision: TaskRevision::try_new(7).unwrap(),
                    checkpoint_revision: 1,
                    turn: 1,
                    usage: Default::default(),
                    complete: false,
                    items: vec![],
                }),
            });
        };
        if open_before_turn {
            open_transcript(&mut state);
        }
        deliver(
            &mut state,
            1,
            TuiEvent::TurnStarted {
                started_at_ms: None,
                turn: 1,
                task: None,
            },
        );
        if !open_before_turn {
            open_transcript(&mut state);
        }
        assert_eq!(state.panel_mode, PanelMode::Agents);
        assert!(state.task_transcript().is_some());
        assert_eq!(state.conversation_target(), &ConversationTarget::Main);
        deliver(
            &mut state,
            2,
            TuiEvent::OperationUsageFinalized(UsageTotals {
                input_tokens: 120,
                output_tokens: 35,
                cache_tokens: 70,
                estimated_cost_usd: 0.125,
                ..Default::default()
            }),
        );
        deliver(
            &mut state,
            2,
            TuiEvent::SessionCompleted {
                status: "success".to_string(),
            },
        );

        assert_eq!(state.panel_mode, PanelMode::Agents);
        let turns = state.surface_metrics.turns();
        assert_eq!(turns.len(), 1, "opened before turn: {open_before_turn}");
        let turn = &turns[0];
        assert_eq!(
            (turn.input_tokens, turn.output_tokens, turn.cache_tokens),
            (120, 35, 70)
        );
        assert!((turn.cost_usd - 0.125).abs() < 1e-9);
    }
}

#[test]
fn open_agent_transcript_refreshes_on_new_publication_and_ignores_stale_reply() {
    let (tx, rx) = mpsc::unbounded();
    let mut state = AppState::new(
        tx,
        "0.0.0-test".to_string(),
        "mock".to_string(),
        "/tmp".to_string(),
    );
    let mut task = workflow_task_summary("agent-child", "child");
    task.task_type = TaskType::Subagent;
    task.publication_revision = Some(7);
    state.replace_workflow_tasks_for_test(vec![task.clone()]);
    let initial_request = crate::protocol::TaskTranscriptRequest {
        task_id: "agent-child".to_string(),
        expected_revision: 7,
    };
    state.begin_task_transcript_request(initial_request.clone());
    state.update(TuiEvent::TaskTranscriptResult {
        request: initial_request,
        result: crate::protocol::TaskTranscriptResult::unavailable("checkpoint 7"),
    });

    task.publication_revision = Some(8);
    state.apply_workflow_tasks_for_test(vec![task]);

    assert!(matches!(
        rx.try_recv(),
        Ok(UserAction::ReadTaskTranscript(crate::protocol::TaskTranscriptRequest {
            task_id,
            expected_revision: 8,
        })) if task_id == "agent-child"
    ));
    assert_eq!(
        state
            .task_transcript()
            .map(|view| view.request.expected_revision),
        Some(8)
    );

    state.update(TuiEvent::TaskTranscriptResult {
        request: crate::protocol::TaskTranscriptRequest {
            task_id: "agent-child".to_string(),
            expected_revision: 7,
        },
        result: crate::protocol::TaskTranscriptResult::unavailable("late checkpoint 7"),
    });

    assert_eq!(
        state
            .task_transcript()
            .map(|view| view.request.expected_revision),
        Some(8)
    );
}

#[test]
fn a_transcript_read_that_loses_to_the_agents_progress_asks_again_and_keeps_its_place() {
    let (tx, rx) = mpsc::unbounded();
    let mut state = AppState::new(
        tx,
        "0.0.0-test".to_string(),
        "mock".to_string(),
        "/tmp".to_string(),
    );
    let mut task = workflow_task_summary("agent-child", "child");
    task.task_type = TaskType::Subagent;
    task.publication_revision = Some(7);
    state.replace_workflow_tasks_for_test(vec![task]);
    let request = crate::protocol::TaskTranscriptRequest {
        task_id: "agent-child".to_string(),
        expected_revision: 7,
    };
    state.begin_task_transcript_request(request.clone());
    state.update(TuiEvent::TaskTranscriptResult {
        request: request.clone(),
        result: crate::protocol::TaskTranscriptResult::unavailable("no checkpoint yet"),
    });
    state.scroll_task_transcript_down();
    state.scroll_task_transcript_down();

    // The agent committed progress between the request and the read.
    state.update(TuiEvent::TaskTranscriptResult {
        request,
        result: crate::protocol::TaskTranscriptResult::Stale(
            crate::protocol::TaskTranscriptError {
                code: orca_runtime::surface::SurfaceReadErrorCode::StaleRevision,
                message: "task transcript revision is stale".to_string(),
                current_revision: Some(9),
            },
        ),
    });

    let retry = crate::protocol::TaskTranscriptRequest {
        task_id: "agent-child".to_string(),
        expected_revision: 9,
    };
    assert!(matches!(
        rx.try_recv(),
        Ok(UserAction::ReadTaskTranscript(request)) if request == retry
    ));
    let view = state.task_transcript().expect("the transcript stays open");
    assert!(
        matches!(
            view.result,
            Some(crate::protocol::TaskTranscriptResult::Unavailable(_))
        ),
        "what was on screen stays until the retry answers"
    );

    state.update(TuiEvent::TaskTranscriptResult {
        request: retry,
        result: crate::protocol::TaskTranscriptResult::unavailable("still no checkpoint"),
    });
    assert_eq!(
        state.task_transcript_scroll(),
        2,
        "a refresh keeps the reader's place"
    );
}

#[test]
fn workflow_events_update_panel_and_queue_model_notification() {
    let mut state = state();
    state.apply_workflow_tasks_for_test(vec![BackgroundTaskSummary {
        id: "task-1".to_string(),
        parent_task_id: None,
        task_type: TaskType::Workflow,
        status: TaskStatus::Completed,
        is_backgrounded: false,
        lifetime: TaskLifetime::Task,
        description: "demo".to_string(),
        created_at_ms: 1_000,
        sequence: 0,
        started_at_ms: Some(1_000),
        completed_at_ms: Some(2_000),
        command: None,
        agent_type: None,
        server: None,
        tool: None,
        pending_tool_call: None,
        name: Some("audit".to_string()),
        workflow_run_id: Some("workflow-run-1".to_string()),
        phase_count: Some(2),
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
        publication_revision: None,
    }]);
    state.update(TuiEvent::WorkflowNotification {
        id: "notification-1".to_string(),
        prompt: "<task-notification>done</task-notification>".to_string(),
        status: "completed".to_string(),
        summary: "audit: done".to_string(),
    });

    assert_eq!(state.workflow_tasks().len(), 1);
    assert_eq!(state.workflow_selected_index(), 0);
    let notification = state
        .pending_workflow_notifications
        .pop_front()
        .expect("pending workflow notification");
    assert_eq!(notification.id, "notification-1");
    assert_eq!(
        notification.prompt,
        "<task-notification>done</task-notification>"
    );
    assert!(matches!(
        state.transcript.messages.last(),
        Some(ChatMessage::System { text: message, .. }) if message.contains("Workflow completed. audit: done")
    ));
}

#[test]
fn duplicate_workflow_notification_id_is_not_queued_twice() {
    let mut state = state();

    state.update(TuiEvent::WorkflowNotification {
        id: "workflow-run-1:task-1:tool-1".to_string(),
        prompt: "<task-notification>done</task-notification>".to_string(),
        status: "completed".to_string(),
        summary: "audit: done".to_string(),
    });
    state.update(TuiEvent::WorkflowNotification {
        id: "workflow-run-1:task-1:tool-1".to_string(),
        prompt: "<task-notification>done again</task-notification>".to_string(),
        status: "completed".to_string(),
        summary: "audit: done again".to_string(),
    });

    assert_eq!(state.pending_workflow_notifications.len(), 1);
    assert_eq!(
        state.pending_workflow_notifications[0].prompt,
        "<task-notification>done</task-notification>"
    );
    let workflow_messages = state
        .transcript
        .messages
        .iter()
        .filter(|message| {
            matches!(
                message,
                ChatMessage::System { text, .. } if text.starts_with("Workflow completed.")
            )
        })
        .count();
    assert_eq!(workflow_messages, 1);
}

#[test]
fn pending_workflow_notification_queue_owns_unique_drain_and_notification_pop() {
    let queue = PendingWorkflowNotificationQueue::new();
    assert!(queue.push_unique(PendingWorkflowNotification {
        id: "notification-1".to_string(),
        prompt: "<task-notification>one</task-notification>".to_string(),
    }));
    assert!(!queue.push_unique(PendingWorkflowNotification {
        id: "notification-1".to_string(),
        prompt: "<task-notification>duplicate</task-notification>".to_string(),
    }));

    let mut pending = VecDeque::new();
    queue.drain_into(&mut pending);
    assert!(queue.is_empty());
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].id, "notification-1");

    assert!(queue.push_unique(PendingWorkflowNotification {
        id: "stale-notification".to_string(),
        prompt: "<task-notification>stale</task-notification>".to_string(),
    }));
    queue.clear();
    assert!(queue.is_empty());

    assert!(queue.push_unique(PendingWorkflowNotification {
        id: "notification-2".to_string(),
        prompt: "<task-notification>two</task-notification>".to_string(),
    }));
    assert_eq!(
        queue
            .pop_notification()
            .as_ref()
            .map(|notification| (notification.id.as_str(), notification.prompt.as_str())),
        Some((
            "notification-2",
            "<task-notification>two</task-notification>"
        ))
    );
    assert!(queue.pop_notification().is_none());
}

#[test]
fn workflow_task_updates_keep_the_order_tasks_were_started_in() {
    let mut state = state();
    let mut completed = workflow_task_summary("task-completed", "completed");
    completed.sequence = 1;
    completed.status = TaskStatus::Completed;
    completed.completed_at_ms = Some(9_000);
    completed.last_activity_at_ms = Some(9_000);

    let mut running = workflow_task_summary("task-running", "running");
    running.status = TaskStatus::Running;
    running.last_activity_at_ms = Some(5_000);
    running.sequence = 2;

    let mut approval = workflow_task_summary("task-approval", "approval");
    approval.sequence = 3;
    approval.task_type = TaskType::MainSession;
    approval.status = TaskStatus::ApprovalRequired;
    approval.is_backgrounded = true;
    approval.last_activity_at_ms = Some(1_000);

    state.apply_workflow_tasks_for_test(vec![completed, running, approval]);

    assert_eq!(
        state
            .workflow_tasks()
            .iter()
            .map(|task| task.id.as_str())
            .collect::<Vec<_>>(),
        vec!["task-completed", "task-running", "task-approval"]
    );
}

#[test]
fn workflow_task_updates_preserve_selected_task_id_after_sorting() {
    let mut state = state();
    let mut running = workflow_task_summary("task-running", "running");
    running.sequence = 1;
    running.status = TaskStatus::Running;
    running.last_activity_at_ms = Some(5_000);
    let mut completed = workflow_task_summary("task-completed", "completed");
    completed.sequence = 2;
    completed.status = TaskStatus::Completed;
    completed.completed_at_ms = Some(9_000);
    completed.last_activity_at_ms = Some(9_000);
    state.replace_workflow_tasks_for_test(vec![running.clone(), completed.clone()]);
    state.select_workflow_index_for_test(1);

    running.last_activity_at_ms = Some(10_000);
    state.apply_workflow_tasks_for_test(vec![completed, running]);

    assert_eq!(
        state.selected_workflow_task().map(|task| task.id.as_str()),
        Some("task-completed")
    );
}

#[test]
fn workflow_task_update_preserves_owner_selection() {
    let mut state = state();
    let mut running = workflow_task_summary("task-running", "running");
    running.sequence = 1;
    running.status = TaskStatus::Running;
    running.last_activity_at_ms = Some(5_000);
    let mut completed = workflow_task_summary("task-completed", "completed");
    completed.sequence = 2;
    completed.status = TaskStatus::Completed;
    completed.completed_at_ms = Some(9_000);
    completed.last_activity_at_ms = Some(9_000);
    state.apply_workflow_tasks_for_test(vec![running.clone(), completed.clone()]);
    crate::surfaces::goals_workflows::open_workflows_for_test(&mut state);
    state.select_next_workflow_task();
    assert_eq!(
        state.selected_workflow_task().map(|task| task.id.as_str()),
        Some("task-completed")
    );

    completed.status = TaskStatus::Failed;
    completed.last_activity_at_ms = Some(10_000);
    state.apply_workflow_tasks_for_test(vec![running.clone(), completed]);

    assert_eq!(
        state
            .workflow_tasks()
            .iter()
            .map(|task| task.id.as_str())
            .collect::<Vec<_>>(),
        vec!["task-running", "task-completed"]
    );
    assert_eq!(
        state
            .selected_workflow_task()
            .map(|task| (task.id.as_str(), task.status)),
        Some(("task-completed", TaskStatus::Failed))
    );
}

#[test]
fn backgrounded_main_session_update_expands_the_dock_and_selects_the_task_once() {
    let mut state = state();
    let mut backgrounded = workflow_task_summary("task-main", "backgrounded");
    backgrounded.task_type = TaskType::MainSession;
    backgrounded.status = TaskStatus::Running;
    backgrounded.is_backgrounded = true;
    backgrounded.last_activity_at_ms = Some(8_000);
    let mut workflow = workflow_task_summary("task-workflow", "workflow");
    workflow.status = TaskStatus::Running;
    workflow.last_activity_at_ms = Some(9_000);

    state.apply_workflow_tasks_for_test(vec![workflow.clone(), backgrounded.clone()]);

    assert!(state.tasks_dock_expanded, "the reveal expands the dock");
    assert_eq!(
        state.panel_mode,
        PanelMode::Conversation,
        "the transcript is not replaced"
    );
    assert_eq!(
        state.selected_workflow_task().map(|task| task.id.as_str()),
        Some("task-main")
    );

    let selected = state
        .workflow_tasks()
        .iter()
        .position(|task| task.id == "task-workflow")
        .expect("workflow task remains visible");
    state.select_workflow_index_for_test(selected);
    backgrounded.last_activity_at_ms = Some(10_000);
    state.apply_workflow_tasks_for_test(vec![workflow, backgrounded]);

    assert_eq!(
        state.selected_workflow_task().map(|task| task.id.as_str()),
        Some("task-workflow")
    );
}

#[test]
fn backgrounded_approval_update_expands_the_dock_and_selects_the_task_once() {
    let mut state = state();
    let mut approval = workflow_task_summary("task-approval", "approval");
    approval.task_type = TaskType::MainSession;
    approval.status = TaskStatus::ApprovalRequired;
    approval.is_backgrounded = true;
    approval.pending_tool_call = Some(orca_core::task_types::PendingToolCallSummary {
        id: "approval-1".to_string(),
        name: "task_list".to_string(),
        action: orca_core::approval_types::ActionKind::Read,
        target: None,
        arguments: "{}".to_string(),
    });
    approval.last_activity_at_ms = Some(8_000);
    let mut workflow = workflow_task_summary("task-workflow", "workflow");
    workflow.status = TaskStatus::Running;
    workflow.last_activity_at_ms = Some(9_000);

    state.apply_workflow_tasks_for_test(vec![workflow.clone(), approval.clone()]);

    assert!(state.tasks_dock_expanded, "the reveal expands the dock");
    assert_eq!(
        state.panel_mode,
        PanelMode::Conversation,
        "the transcript is not replaced"
    );
    assert_eq!(
        state.selected_workflow_task().map(|task| task.id.as_str()),
        Some("task-approval")
    );

    let selected = state
        .workflow_tasks()
        .iter()
        .position(|task| task.id == "task-workflow")
        .expect("workflow task remains visible");
    state.select_workflow_index_for_test(selected);
    approval.last_activity_at_ms = Some(10_000);
    state.apply_workflow_tasks_for_test(vec![workflow, approval]);

    assert_eq!(
        state.selected_workflow_task().map(|task| task.id.as_str()),
        Some("task-workflow")
    );
}

#[test]
fn backgrounded_main_session_suppresses_foreground_output_until_completion() {
    let mut state = state();
    state.apply_workflow_tasks_for_test(vec![BackgroundTaskSummary {
        id: "task-main".to_string(),
        parent_task_id: None,
        task_type: TaskType::MainSession,
        status: TaskStatus::Running,
        is_backgrounded: true,
        lifetime: TaskLifetime::Task,
        description: "long answer".to_string(),
        created_at_ms: 1_000,
        sequence: 0,
        started_at_ms: Some(1_000),
        completed_at_ms: None,
        command: None,
        agent_type: Some("main-session".to_string()),
        server: None,
        tool: None,
        pending_tool_call: None,
        name: None,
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
        publication_revision: None,
    }]);

    state.update(TuiEvent::MessageDelta(
        "hidden background output".to_string(),
    ));
    assert!(state.transcript.messages.is_empty());

    state.update(TuiEvent::SessionCompleted {
        status: "success".to_string(),
    });
    state.update(TuiEvent::TurnStarted {
        started_at_ms: None,
        turn: 2,
        task: None,
    });
    state.update(TuiEvent::MessageDelta(
        "visible foreground output\n".to_string(),
    ));

    assert!(matches!(
        state.transcript.messages.last(),
        Some(ChatMessage::Assistant(text)) if text == "visible foreground output\n"
    ));
}

#[test]
fn foregrounded_main_session_task_update_clears_output_suppression() {
    let mut state = state();
    state.suppress_background_main_session_output = true;

    let mut task = workflow_task_summary("task-main", "foregrounded");
    task.task_type = TaskType::MainSession;
    task.status = TaskStatus::Running;
    task.is_backgrounded = false;
    state.apply_workflow_tasks_for_test(vec![task]);

    assert!(!state.suppress_background_main_session_output);
}

#[test]
fn background_output_attach_clears_suppression_before_replayed_delta() {
    let mut state = state();
    crate::surfaces::goals_workflows::open_workflows_for_test(&mut state);
    state.suppress_background_main_session_output = true;

    state.update(TuiEvent::BackgroundTaskOutputAttached {
        task_id: "task-main".to_string(),
    });
    state.update(TuiEvent::MessageDelta(
        "missing foreground suffix\n".to_string(),
    ));

    assert!(!state.suppress_background_main_session_output);
    assert_eq!(state.panel_mode, PanelMode::Conversation);
    assert!(matches!(
        state.transcript.messages.last(),
        Some(ChatMessage::Assistant(text)) if text == "missing foreground suffix\n"
    ));
}

#[test]
fn foregrounded_selected_main_session_collapses_the_dock() {
    let mut state = state();
    state.tasks_dock_expanded = true;
    state.suppress_background_main_session_output = true;

    let mut selected = workflow_task_summary("task-main", "selected");
    selected.task_type = TaskType::MainSession;
    selected.status = TaskStatus::Running;
    selected.is_backgrounded = true;
    let mut other = workflow_task_summary("task-other", "other");
    other.status = TaskStatus::Running;
    state.replace_workflow_tasks_for_test(vec![selected.clone(), other.clone()]);
    state.select_workflow_index_for_test(0);

    selected.is_backgrounded = false;
    state.apply_workflow_tasks_for_test(vec![selected, other]);

    assert!(!state.tasks_dock_expanded);
    assert_eq!(
        state.panel_mode,
        PanelMode::Conversation,
        "the transcript is not replaced"
    );
    assert!(!state.suppress_background_main_session_output);
}

#[test]
fn backgrounded_main_session_completion_adds_system_notice() {
    let mut state = state();
    state.apply_workflow_tasks_for_test(vec![BackgroundTaskSummary {
        id: "task-main".to_string(),
        parent_task_id: None,
        task_type: TaskType::MainSession,
        status: TaskStatus::Running,
        is_backgrounded: true,
        lifetime: TaskLifetime::Task,
        description: "long answer".to_string(),
        created_at_ms: 1_000,
        sequence: 0,
        started_at_ms: Some(1_000),
        completed_at_ms: None,
        command: None,
        agent_type: Some("main-session".to_string()),
        server: None,
        tool: None,
        pending_tool_call: None,
        name: None,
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
        publication_revision: None,
    }]);

    state.update(TuiEvent::SessionCompleted {
        status: "success".to_string(),
    });

    assert!(matches!(
        state.transcript.messages.last(),
        Some(ChatMessage::System { text: message, .. })
            if message == "Background session completed: success"
    ));
    assert_eq!(state.status, AppStatus::Idle);
}

#[test]
fn active_goal_projection_does_not_mark_running_app_idle() {
    let mut state = state();
    state.status = AppStatus::Running;
    let goal = ThreadGoal {
        session_id: "session-1".to_string(),
        objective: "keep going".to_string(),
        status: orca_core::goal_types::ThreadGoalStatus::Active,
        token_budget: None,
        tokens_used: 10,
        time_used_seconds: 1,
        created_at: 1,
        updated_at: 1,
    };

    state.update(TuiEvent::GoalStatus(Some(goal.clone())));
    assert_eq!(state.status, AppStatus::Running);

    state.update(TuiEvent::SurfaceProjectionSynced(Box::new(
        SurfaceProjectionState {
            cursor: crate::surface_projection::test_surface_cursor(1),
            session_id: Some("session-1".to_string()),
            title: "Goal session".to_string(),
            usage_revision: 1,
            usage: UsageTotals::default(),
            context_revision: 1,
            context_used_tokens: 0,
            context_limit_tokens: 128_000,
            workflow_tasks: Vec::new(),
            current_goal: Some(goal),
            foreground_operation_id: None,
            recoverable_operation_id: None,
            goal_presentation: Some(crate::surface_projection::GoalProjectionPresentation::Updated),
            session_presentation: None,
            mcp_catalog: Default::default(),
        },
    )));
    assert_eq!(state.status, AppStatus::Running);
}

#[test]
fn goal_status_is_presentation_only() {
    let mut state = state();
    let committed = ThreadGoal {
        session_id: "session-1".to_string(),
        objective: "committed objective".to_string(),
        status: orca_core::goal_types::ThreadGoalStatus::Paused,
        token_budget: None,
        tokens_used: 10,
        time_used_seconds: 1,
        created_at: 1,
        updated_at: 2,
    };
    let queried = ThreadGoal {
        objective: "queried objective".to_string(),
        status: orca_core::goal_types::ThreadGoalStatus::Active,
        updated_at: 3,
        ..committed.clone()
    };
    state.replace_current_goal_for_test(Some(committed.clone()));

    state.update(TuiEvent::GoalStatus(Some(queried)));

    assert_eq!(state.current_goal(), Some(&committed));
    assert!(state.transcript.messages.iter().any(
        |message| matches!(message, ChatMessage::System { text, .. } if text.contains("queried objective"))
    ));
}

#[test]
fn goal_status_messages_compact_long_objectives() {
    let mut state = state();
    let objective = "目标内容很长".repeat(100);
    let goal = ThreadGoal {
        session_id: "session-1".to_string(),
        objective: objective.clone(),
        status: orca_core::goal_types::ThreadGoalStatus::Active,
        token_budget: Some(2_000),
        tokens_used: 1_500,
        time_used_seconds: 120,
        created_at: 1,
        updated_at: 1,
    };

    state.update(TuiEvent::GoalStatus(Some(goal)));

    let Some(ChatMessage::System { text: message, .. }) = state.transcript.messages.last() else {
        panic!("goal status should add a system message");
    };
    assert!(message.starts_with("Goal active · 目标内容"));
    assert!(message.contains('…'));
    assert!(message.ends_with("2m · 1.5K/2K tok"));
    assert!(!message.contains(&objective));
}

#[test]
fn running_goal_does_not_repeat_unchanged_status_notice() {
    let mut state = state();
    state.status = AppStatus::Running;
    let goal = ThreadGoal {
        session_id: "session-1".to_string(),
        objective: "keep going".to_string(),
        status: orca_core::goal_types::ThreadGoalStatus::Active,
        token_budget: None,
        tokens_used: 10,
        time_used_seconds: 120,
        created_at: 1,
        updated_at: 1,
    };

    state.update(TuiEvent::GoalStatus(Some(goal.clone())));
    state.update(TuiEvent::GoalStatus(Some(goal)));

    assert_eq!(
            state.transcript.messages
                .iter()
                .filter(|message| matches!(message, ChatMessage::System { text, .. } if text.starts_with("Goal active")))
                .count(),
            1
        );
}

#[test]
fn idle_goal_refreshes_between_turns_do_not_repeat_unchanged_status_notice() {
    // Between auto-continuation turns the goal loop emits several GoalStatus
    // refreshes (pre-turn poll, usage accounting, post-turn poll) while the
    // app has already returned to Idle. They render an identical line, so the
    // transcript must collapse them to a single notice regardless of status.
    let mut state = state();
    state.status = AppStatus::Idle;
    let goal = ThreadGoal {
        session_id: "session-1".to_string(),
        objective: "keep going".to_string(),
        status: orca_core::goal_types::ThreadGoalStatus::Active,
        token_budget: None,
        tokens_used: 10,
        time_used_seconds: 120,
        created_at: 1,
        updated_at: 1,
    };

    state.update(TuiEvent::GoalStatus(Some(goal.clone())));
    state.update(TuiEvent::GoalStatus(Some(goal.clone())));
    state.update(TuiEvent::GoalStatus(Some(goal)));

    assert_eq!(
            state.transcript.messages
                .iter()
                .filter(|message| matches!(message, ChatMessage::System { text, .. } if text.starts_with("Goal active")))
                .count(),
            1
        );
}

#[test]
fn compacted_event_explains_runtime_recovery_reason() {
    let mut state = state();
    state.status = AppStatus::Compacting;

    state.update(TuiEvent::Compacted {
        before_messages: 12,
        after_messages: 5,
        reason: "prompt_too_long_recovery".to_string(),
        strategy: "remote_summary".to_string(),
        collapsed_messages: 7,
        status_text: "compacted context after prompt-too-long".to_string(),
    });

    assert!(matches!(
        state.transcript.messages.last(),
        Some(ChatMessage::System { text: message, .. })
            if message == "Compacted conversation context after prompt-too-long: 12 -> 5 messages (collapsed 7, remote_summary)."
    ));
    assert_eq!(state.status, AppStatus::Idle);
}

#[test]
fn compaction_that_could_not_shrink_does_not_claim_a_compaction() {
    let mut state = state();
    state.update(TuiEvent::CompactionStarted);

    state.update(TuiEvent::Compacted {
        before_messages: 902,
        after_messages: 902,
        reason: "exceeded_context_limit".to_string(),
        strategy: "none".to_string(),
        collapsed_messages: 0,
        status_text: "context compaction could not shrink the conversation".to_string(),
    });

    assert!(matches!(
        state.transcript.messages.last(),
        Some(ChatMessage::System { text: message, .. })
            if message == "Context compaction could not shrink the conversation (902 messages unchanged)."
    ));
    assert_eq!(state.status, AppStatus::Idle);
}

#[test]
fn compaction_lifecycle_sets_compacting_until_completion() {
    let mut state = state();

    state.update(TuiEvent::CompactionStarted);
    assert_eq!(state.status, AppStatus::Compacting);

    state.update(TuiEvent::Compacted {
        before_messages: 12,
        after_messages: 5,
        reason: "manual".to_string(),
        strategy: "manual".to_string(),
        collapsed_messages: 7,
        status_text: "compacted context manually".to_string(),
    });
    assert_eq!(state.status, AppStatus::Idle);
}

#[test]
fn running_timer_starts_and_stops_with_running_status() {
    let mut state = state();
    assert!(state.running_started_at.is_none());

    state.update(TuiEvent::TurnStarted {
        started_at_ms: None,
        turn: 1,
        task: None,
    });
    assert!(state.running_started_at.is_some());

    state.update(TuiEvent::SessionCompleted {
        status: "success".to_string(),
    });
    assert_eq!(state.status, AppStatus::Idle);
    assert!(state.running_started_at.is_none());
}

#[test]
fn approval_round_trip_preserves_running_timer() {
    let mut state = state();
    state.update(TuiEvent::TurnStarted {
        started_at_ms: None,
        turn: 1,
        task: None,
    });
    let started_at = Instant::now() - std::time::Duration::from_secs(65);
    state.running_started_at = Some(started_at);

    state.update(TuiEvent::ApprovalNeeded {
        key: interaction_key(TuiInteractionKind::Approval, "approval-1"),
        tool: "bash".to_string(),
        target: Some("cargo test".to_string()),
        preview: None,
    });
    assert_eq!(state.status, AppStatus::WaitingApproval);
    assert_eq!(state.running_started_at, Some(started_at));

    state.enter_running();
    assert_eq!(state.status, AppStatus::Running);
    assert_eq!(state.running_started_at, Some(started_at));
}

const EDIT_DIFF: &str = "\
--- a/src/item.py
+++ b/src/item.py
@@ -1 +1 @@
-value = 1
+value = 2
";

fn configured_edit_state() -> (tempfile::TempDir, AppState) {
    let directory = tempfile::tempdir().expect("edit workspace");
    std::fs::create_dir_all(directory.path().join("src")).expect("source directory");
    std::fs::write(directory.path().join("src/item.py"), "value = 2\n").expect("post-edit file");
    let mut state = state();
    state.configure_syntax_highlighting(
        directory.path().to_path_buf(),
        crate::syntax_highlight::SyntaxTheme::OneHalfDark,
        crate::terminal_capabilities::TerminalColorLevel::TrueColor,
    );
    (directory, state)
}

fn submit_live_edit(state: &mut AppState, id: &str, target: &str, diff: &str) {
    state.update(TuiEvent::ToolRequested {
        id: id.to_string(),
        name: "edit".to_string(),
        target: Some(target.to_string()),
    });
    state.update(TuiEvent::ToolCompleted {
        id: id.to_string(),
        name: "edit".to_string(),
        status: "completed".to_string(),
        output: format!("edited {target}"),
        diff: Some(diff.to_string()),
        kind: None,
    });
}

fn malformed_structural_diffs() -> Vec<(&'static str, String)> {
    vec![
        (
            "malformed-hunk-candidate",
            "\
--- a/src/item.py
+++ b/src/item.py
@@ malformed coordinates @@
@@ -1 +1 @@ valid function context
-value = 1
+value = 2
"
            .to_string(),
        ),
        (
            "metadata-before-first-hunk",
            "\
--- a/src/item.py
+++ b/src/item.py
arbitrary metadata
@@ -1 +1 @@
-value = 1
+value = 2
"
            .to_string(),
        ),
        (
            "zero-old-start",
            "\
--- a/src/item.py
+++ b/src/item.py
@@ -0 +1 @@
-value = 1
+value = 2
"
            .to_string(),
        ),
        (
            "zero-new-start",
            "\
--- a/src/item.py
+++ b/src/item.py
@@ -1 +0 @@
-value = 1
+value = 2
"
            .to_string(),
        ),
        (
            "zero-width",
            "\
--- a/src/item.py
+++ b/src/item.py
@@ -1,0 +1,0 @@
@@ -1 +1 @@
-value = 1
+value = 2
"
            .to_string(),
        ),
        (
            "overflow",
            format!(
                "--- a/src/item.py\n+++ b/src/item.py\n@@ -{},2 +1,2 @@\n-old = 1\n-old = 2\n+value = 2\n+new = 2\n",
                usize::MAX
            ),
        ),
        (
            "duplicate",
            "\
--- a/src/item.py
+++ b/src/item.py
@@ -1 +1 @@
-value = 1
+value = 2
@@ -1 +1 @@
-value = 1
+value = 2
"
            .to_string(),
        ),
        (
            "backward",
            "\
--- a/src/item.py
+++ b/src/item.py
@@ -3 +3 @@
-old = 3
+new = 3
@@ -1 +1 @@
-value = 1
+value = 2
"
            .to_string(),
        ),
        (
            "old-overlap",
            "\
--- a/src/item.py
+++ b/src/item.py
@@ -1,2 +1 @@
-old = 1
-old = 2
+new = 1
@@ -2 +2 @@
-old = 2
+value = 2
"
            .to_string(),
        ),
        (
            "new-overlap",
            "\
--- a/src/item.py
+++ b/src/item.py
@@ -1 +1,2 @@
-old = 1
+new = 1
+value = 2
@@ -2 +2 @@
-old = 2
+value = 2
"
            .to_string(),
        ),
        (
            "reused-old-anchor",
            "\
--- a/src/item.py
+++ b/src/item.py
@@ -1,0 +1 @@
+first = 1
@@ -1 +3 @@
-value = 1
+value = 2
"
            .to_string(),
        ),
        (
            "reused-new-anchor",
            "\
--- a/src/item.py
+++ b/src/item.py
@@ -1 +1,0 @@
-value = 1
@@ -3 +1 @@
-other = 3
+value = 2
"
            .to_string(),
        ),
        (
            "null-old-range",
            "\
--- /dev/null
+++ b/src/item.py
@@ -1,0 +1 @@
+value = 2
"
            .to_string(),
        ),
        (
            "null-new-range",
            "\
--- a/src/item.py
+++ /dev/null
@@ -1 +1,0 @@
-value = 1
"
            .to_string(),
        ),
        (
            "both-null",
            "\
--- /dev/null
+++ /dev/null
@@ -0,0 +1 @@
+value = 2
"
            .to_string(),
        ),
    ]
}

fn state_with_submitted_edit_job() -> (
    tempfile::TempDir,
    AppState,
    crate::edit_highlight_worker::EditHighlightJob,
) {
    let (directory, mut state) = configured_edit_state();
    submit_live_edit(&mut state, "edit-1", "src/item.py", EDIT_DIFF);
    let job = state
        .pending_edit_highlight_job("edit-1")
        .expect("pending edit highlight job");
    (directory, state, job)
}

fn ready_result(
    job: crate::edit_highlight_worker::EditHighlightJob,
) -> crate::edit_highlight_worker::EditHighlightResult {
    use ratatui::style::{Color, Style};
    use ratatui::text::Span;

    let styles = crate::diff_highlight::RefinedDiffStyles::from([(
        1,
        vec![Span::styled(
            "value = 2".to_string(),
            Style::default().fg(Color::Magenta),
        )],
    )]);
    crate::edit_highlight_worker::EditHighlightResult {
        job,
        outcome: crate::edit_highlight_worker::EditHighlightOutcome::Ready {
            styles: Arc::new(styles),
        },
    }
}

#[cfg(unix)]
fn real_alias_edit_state() -> (
    tempfile::TempDir,
    AppState,
    crate::edit_highlight_worker::EditHighlightJob,
) {
    use std::os::unix::fs::symlink;

    let (directory, mut state) = configured_edit_state();
    let alias = directory.path().join("src/alias.py");
    symlink(directory.path().join("src/item.py"), &alias).expect("initial alias");
    let request = orca_core::tool_types::ToolRequest {
        id: "alias-edit".to_string(),
        name: orca_core::tool_types::ToolName::Edit,
        action: orca_core::approval_types::ActionKind::Write,
        target: Some("src/alias.py".to_string()),
        raw_arguments: Some(
            r#"{"path":"src/alias.py","old_text":"value = 2","new_text":"value = 3"}"#.to_string(),
        ),
    };
    let result = orca_tools::edit::execute(&request, directory.path());
    assert_eq!(
        result.status,
        orca_core::tool_types::ToolStatus::Completed,
        "symlink alias edit failed: {:?}",
        result.error
    );
    let preview = result
        .file_change_preview
        .as_deref()
        .expect("committed alias preview");
    let orca_core::tool_types::FileChangePreview::UnifiedDiff { text: diff, .. } = preview else {
        panic!("alias edit should produce unified diff");
    };
    state.update(TuiEvent::ToolRequested {
        id: request.id.clone(),
        name: "edit".to_string(),
        target: request.target.clone(),
    });
    state.update(TuiEvent::ToolCompleted {
        id: request.id,
        name: "edit".to_string(),
        status: "completed".to_string(),
        output: result.output.unwrap_or_default(),
        diff: Some(diff.clone()),
        kind: None,
    });
    let job = state
        .pending_edit_highlight_job("alias-edit")
        .expect("real alias edit pending job");
    (directory, state, job)
}

#[cfg(unix)]
#[test]
fn real_edit_producer_keeps_symlink_alias_as_job_display_path() {
    let (directory, state, job) = real_alias_edit_state();

    assert_eq!(
        job.absolute_path,
        directory
            .path()
            .join("src/item.py")
            .canonicalize()
            .expect("canonical item path")
    );
    assert_eq!(job.display_path, "src/alias.py");
    assert_eq!(job.parsed.destination_path.as_deref(), Some("src/alias.py"));
    assert_eq!(state.pending_edit_highlight_count(), 1);
}

#[cfg(unix)]
#[test]
fn ready_result_applies_while_symlink_alias_identity_is_unchanged() {
    let (_directory, mut state, job) = real_alias_edit_state();

    assert!(state.apply_edit_highlight_result(ready_result(job.clone())));
    assert!(
        state
            .refined_diff_styles(job.message_index, &job.tool_id)
            .is_some()
    );
}

#[test]
fn successful_live_edit_submits_one_versioned_highlight_job() {
    let (directory, mut state) = configured_edit_state();

    state.update(TuiEvent::ToolRequested {
        id: "edit-1".to_string(),
        name: "edit".to_string(),
        target: Some("src/item.py".to_string()),
    });
    state.update(TuiEvent::ToolCompleted {
        id: "edit-1".to_string(),
        name: "edit".to_string(),
        status: "completed".to_string(),
        output: "edited src/item.py".to_string(),
        diff: Some(EDIT_DIFF.to_string()),
        kind: None,
    });

    let job = state
        .pending_edit_highlight_job("edit-1")
        .expect("pending job");
    assert!(state.edit_highlight_needs_tick());
    assert_eq!(state.pending_edit_highlight_count(), 1);
    assert_eq!(state.successful_edit_highlight_submit_count(), 1);
    assert_eq!(job.tool_id, "edit-1");
    assert_eq!(job.message_index, 0);
    assert_eq!(job.message_revision, state.transcript.message_revisions[0]);
    assert_eq!(
        job.syntax_theme_revision,
        crate::terminal_capabilities::syntax_style_revision(
            crate::syntax_highlight::SyntaxTheme::OneHalfDark,
            crate::terminal_capabilities::TerminalColorLevel::TrueColor,
        )
    );
    assert_eq!(
        job.syntax_theme,
        crate::syntax_highlight::SyntaxTheme::OneHalfDark
    );
    assert_eq!(
        job.syntax_color_level,
        crate::terminal_capabilities::TerminalColorLevel::TrueColor
    );
    assert_eq!(
        job.absolute_path,
        directory
            .path()
            .join("src/item.py")
            .canonicalize()
            .expect("canonical target")
    );
    assert_eq!(job.display_path, "src/item.py");
    assert_eq!(
        job.parsed,
        crate::diff_highlight::parse_unified_diff(EDIT_DIFF)
    );
}

#[test]
fn completion_only_tool_row_has_no_target_and_submits_no_job() {
    let (_directory, mut state) = configured_edit_state();

    state.update(TuiEvent::ToolCompleted {
        id: "edit-1".to_string(),
        name: "edit".to_string(),
        status: "completed".to_string(),
        output: "edited src/item.py".to_string(),
        diff: Some(EDIT_DIFF.to_string()),
        kind: None,
    });

    assert!(matches!(
        state.transcript.messages.first(),
        Some(ChatMessage::ToolCall { target: None, .. })
    ));
    assert_eq!(state.pending_edit_highlight_count(), 0);
    assert!(!state.edit_highlight_runtime_started());
}

#[test]
fn replayed_history_messages_never_submit_jobs() {
    let (_directory, mut state) = configured_edit_state();
    let historical = ChatMessage::ToolCall {
        id: "historical-edit".to_string(),
        name: "edit".to_string(),
        target: Some("src/item.py".to_string()),
        status: "completed".to_string(),
        output: None,
        diff: Some(EDIT_DIFF.to_string()),
        kind: None,
        expanded: false,
    };

    state.push_message(historical.clone());
    assert_eq!(state.pending_edit_highlight_count(), 0);
    assert!(!state.edit_highlight_runtime_started());

    state.replace_messages([historical]);
    assert_eq!(state.pending_edit_highlight_count(), 0);
    assert!(!state.edit_highlight_runtime_started());
}

#[test]
fn ineligible_live_edits_do_not_start_runtime_or_submit_jobs() {
    fn assert_ineligible(
        configure: impl FnOnce(&tempfile::TempDir, &mut AppState) -> (String, String, String),
    ) {
        let (directory, mut state) = configured_edit_state();
        let (status, target, diff) = configure(&directory, &mut state);
        state.update(TuiEvent::ToolRequested {
            id: "edit-ineligible".to_string(),
            name: "edit".to_string(),
            target: Some(target),
        });
        state.update(TuiEvent::ToolCompleted {
            id: "edit-ineligible".to_string(),
            name: "edit".to_string(),
            status,
            output: String::new(),
            diff: Some(diff),
            kind: None,
        });
        assert_eq!(state.pending_edit_highlight_count(), 0);
        assert!(!state.edit_highlight_runtime_started());
    }

    assert_ineligible(|_, _| {
        (
            "failed".to_string(),
            "src/item.py".to_string(),
            EDIT_DIFF.into(),
        )
    });
    assert_ineligible(|_, _| {
        (
            "cancelled".to_string(),
            "src/item.py".to_string(),
            EDIT_DIFF.into(),
        )
    });
    assert_ineligible(|_, _| {
        (
            "completed".to_string(),
            "src/item.py".to_string(),
            " \n".to_string(),
        )
    });
    assert_ineligible(|directory, _| {
        std::fs::write(directory.path().join("src/item.unknown"), "value = 2\n")
            .expect("unknown syntax file");
        (
            "completed".to_string(),
            "src/item.unknown".to_string(),
            EDIT_DIFF.replace("item.py", "item.unknown"),
        )
    });
    assert_ineligible(|_, _| {
        (
            "completed".to_string(),
            "src/item.py".to_string(),
            format!("{EDIT_DIFF}--- a/src/other.py\n+++ b/src/other.py\n@@ -1 +1 @@\n-a\n+b\n"),
        )
    });
    assert_ineligible(|directory, _| {
        std::fs::write(directory.path().join("src/item.py"), "").expect("empty post-edit file");
        (
            "completed".to_string(),
            "src/item.py".to_string(),
            "--- a/src/item.py\n+++ b/src/item.py\n@@ -1 +0,0 @@\n-value = 1\n".to_string(),
        )
    });
    assert_ineligible(|directory, _| {
        let outside = directory.path().parent().unwrap().join("outside-item.py");
        std::fs::write(&outside, "value = 2\n").expect("outside file");
        (
            "completed".to_string(),
            "../outside-item.py".to_string(),
            EDIT_DIFF.replace("src/item.py", "../outside-item.py"),
        )
    });
    assert_ineligible(|directory, _| {
        std::fs::remove_file(directory.path().join("src/item.py")).expect("remove source file");
        std::fs::create_dir(directory.path().join("src/item.py")).expect("file-shaped directory");
        (
            "completed".to_string(),
            "src/item.py".to_string(),
            EDIT_DIFF.into(),
        )
    });
}

#[test]
fn live_edit_without_configured_workspace_submits_no_job() {
    let mut state = state();

    submit_live_edit(&mut state, "no-workspace", "src/item.py", EDIT_DIFF);

    assert_eq!(state.pending_edit_highlight_count(), 0);
    assert!(!state.edit_highlight_runtime_started());
}

#[test]
fn incomplete_unified_diff_is_rejected_before_runtime_spawn() {
    let (_directory, mut state) = configured_edit_state();
    let incomplete = "\
--- a/src/item.py
+++ b/src/item.py
@@ -1,2 +1,2 @@
-value = 1
+value = 2
";

    submit_live_edit(&mut state, "incomplete", "src/item.py", incomplete);

    assert_eq!(state.pending_edit_highlight_count(), 0);
    assert!(!state.edit_highlight_runtime_started());
}

#[test]
fn malformed_structures_fail_closed_across_parser_first_paint_and_app_state() {
    let theme = crate::theme::Theme::named(orca_core::config::ThemeName::Dark);

    for (id, diff) in malformed_structural_diffs() {
        let parsed = crate::diff_highlight::parse_unified_diff(&diff);
        assert!(parsed.has_malformed_hunk, "{id}");
        assert!(!parsed.is_structurally_valid(), "{id}");
        assert_eq!(parsed.raw_fallback.as_deref(), Some(diff.as_str()), "{id}");

        let rendered = crate::diff_highlight::render_parsed_diff(&parsed, &theme, None);
        assert_eq!(rendered.len(), diff.lines().count(), "{id}");
        for (raw_line, rendered_line) in diff.lines().zip(rendered) {
            assert_eq!(
                rendered_line
                    .spans
                    .iter()
                    .map(|span| span.content.as_ref())
                    .collect::<String>(),
                format!("    {raw_line}"),
                "{id}"
            );
            assert_eq!(rendered_line.spans.len(), 1, "{id}: {raw_line:?}");
        }

        let (_directory, mut state) = configured_edit_state();
        submit_live_edit(&mut state, id, "src/item.py", &diff);
        assert_eq!(state.pending_edit_highlight_count(), 0, "{id}");
        assert!(!state.edit_highlight_runtime_started(), "{id}");
    }
}

#[test]
fn headerless_then_headered_diff_is_ambiguous_and_submits_no_job() {
    let (_directory, mut state) = configured_edit_state();
    let diff = "\
@@ -1 +1 @@
-value = 1
+value = 2
--- a/src/item.py
+++ b/src/item.py
@@ -3 +3 @@
-other = 3
+other = 4
";

    let parsed = crate::diff_highlight::parse_unified_diff(diff);
    assert!(parsed.is_structurally_valid());
    assert!(parsed.has_multiple_files);

    submit_live_edit(&mut state, "mixed-sections", "src/item.py", diff);

    assert_eq!(state.pending_edit_highlight_count(), 0);
    assert!(!state.edit_highlight_runtime_started());
}

#[test]
fn extra_source_line_after_completed_hunk_is_rejected_before_runtime_spawn() {
    let (_directory, mut state) = configured_edit_state();
    let malformed = "\
--- a/src/item.py
+++ b/src/item.py
@@ -1 +1 @@
-value = 1
+value = 2
+unexpected = 3
";

    submit_live_edit(&mut state, "malformed", "src/item.py", malformed);

    assert_eq!(state.pending_edit_highlight_count(), 0);
    assert!(!state.edit_highlight_runtime_started());
}

#[test]
fn missing_file_header_pair_is_rejected_before_runtime_spawn() {
    let (_directory, mut state) = configured_edit_state();
    let malformed = "\
+++ b/src/item.py
@@ -1 +1 @@
-value = 1
+value = 2
";

    submit_live_edit(&mut state, "missing-header", "src/item.py", malformed);

    assert_eq!(state.pending_edit_highlight_count(), 0);
    assert!(!state.edit_highlight_runtime_started());
}

#[test]
fn valid_rename_diff_uses_destination_target_and_submits_job() {
    let (_directory, mut state) = configured_edit_state();
    let renamed = "\
--- a/src/old.py
+++ b/src/item.py
@@ -1 +1 @@
-value = 1
+value = 2
";

    submit_live_edit(&mut state, "rename", "src/item.py", renamed);

    let job = state
        .pending_edit_highlight_job("rename")
        .expect("rename destination job");
    assert_eq!(state.pending_edit_highlight_count(), 1);
    assert_eq!(job.display_path, "src/item.py");
}

#[test]
fn valid_added_file_diff_uses_destination_target_and_submits_job() {
    let (_directory, mut state) = configured_edit_state();
    let added = "\
--- /dev/null
+++ b/src/item.py
@@ -0,0 +1 @@
+value = 2
";

    submit_live_edit(&mut state, "add", "src/item.py", added);

    let job = state
        .pending_edit_highlight_job("add")
        .expect("added file destination job");
    assert_eq!(state.pending_edit_highlight_count(), 1);
    assert_eq!(job.display_path, "src/item.py");
}

#[test]
fn dev_null_requires_zero_start_and_zero_count() {
    let (_directory, mut state) = configured_edit_state();
    let invalid_add = "\
--- /dev/null
+++ b/src/item.py
@@ -1,0 +1 @@
+value = 2
";
    let invalid_delete = "\
--- a/src/item.py
+++ /dev/null
@@ -1 +1,0 @@
-value = 1
";

    submit_live_edit(&mut state, "invalid-null-add", "src/item.py", invalid_add);
    assert_eq!(state.pending_edit_highlight_count(), 0);
    assert!(!parsed_diff_structure_matches_target(
        &crate::diff_highlight::parse_unified_diff(invalid_add),
        invalid_add,
        Path::new("src/item.py")
    ));
    assert!(!parsed_diff_structure_matches_target(
        &crate::diff_highlight::parse_unified_diff(invalid_delete),
        invalid_delete,
        Path::new("src/item.py")
    ));
    assert!(!state.edit_highlight_runtime_started());
}

#[test]
fn in_workspace_parent_component_normalizes_and_submits_job() {
    let (directory, mut state) = configured_edit_state();
    std::fs::write(directory.path().join("item.py"), "value = 2\n")
        .expect("normalized post-edit file");
    let diff = "\
--- a/item.py
+++ b/item.py
@@ -1 +1 @@
-value = 1
+value = 2
";

    submit_live_edit(&mut state, "normalized", "src/../item.py", diff);

    let job = state
        .pending_edit_highlight_job("normalized")
        .expect("normalized target job");
    assert_eq!(job.display_path, "item.py");
    assert_eq!(
        job.absolute_path,
        directory
            .path()
            .join("item.py")
            .canonicalize()
            .expect("canonical normalized target")
    );
}

#[cfg(unix)]
#[test]
fn real_edit_producer_lexically_normalizes_symlink_parent_target() {
    use std::os::unix::fs::symlink;

    let (directory, mut state) = configured_edit_state();
    let outside = tempfile::tempdir().expect("outside root");
    symlink(outside.path(), directory.path().join("link")).expect("outside symlink");
    let request = orca_core::tool_types::ToolRequest {
        id: "parent-edit".to_string(),
        name: orca_core::tool_types::ToolName::Edit,
        action: orca_core::approval_types::ActionKind::Write,
        target: Some("link/../src/item.py".to_string()),
        raw_arguments: Some(
            r#"{"path":"link/../src/item.py","old_text":"value = 2","new_text":"value = 3"}"#
                .to_string(),
        ),
    };
    let result = orca_tools::edit::execute(&request, directory.path());
    assert_eq!(result.status, orca_core::tool_types::ToolStatus::Completed);
    let preview = result
        .file_change_preview
        .as_deref()
        .expect("committed parent preview");
    let orca_core::tool_types::FileChangePreview::UnifiedDiff { text: diff, .. } = preview else {
        panic!("parent edit should produce unified diff");
    };
    state.update(TuiEvent::ToolRequested {
        id: request.id.clone(),
        name: "edit".to_string(),
        target: request.target.clone(),
    });
    state.update(TuiEvent::ToolCompleted {
        id: request.id,
        name: "edit".to_string(),
        status: "completed".to_string(),
        output: result.output.unwrap_or_default(),
        diff: Some(diff.clone()),
        kind: None,
    });

    let job = state
        .pending_edit_highlight_job("parent-edit")
        .expect("parent edit pending job");
    assert_eq!(
        job.absolute_path,
        directory
            .path()
            .join("src/item.py")
            .canonicalize()
            .expect("canonical item")
    );
    assert_eq!(job.display_path, "src/item.py");
    assert_eq!(job.parsed.destination_path.as_deref(), Some("src/item.py"));
}

#[test]
fn real_edit_producer_allows_parent_reentry_into_same_workspace() {
    let (directory, mut state) = configured_edit_state();
    let workspace_name = directory
        .path()
        .file_name()
        .and_then(|name| name.to_str())
        .expect("utf-8 workspace name");
    let target = format!("../{workspace_name}/src/item.py");
    let request = orca_core::tool_types::ToolRequest {
        id: "parent-reentry-edit".to_string(),
        name: orca_core::tool_types::ToolName::Edit,
        action: orca_core::approval_types::ActionKind::Write,
        target: Some(target.clone()),
        raw_arguments: Some(format!(
            r#"{{"path":"{target}","old_text":"value = 2","new_text":"value = 3"}}"#
        )),
    };
    let result = orca_tools::edit::execute(&request, directory.path());
    assert_eq!(result.status, orca_core::tool_types::ToolStatus::Completed);
    let preview = result
        .file_change_preview
        .as_deref()
        .expect("committed parent-reentry preview");
    let orca_core::tool_types::FileChangePreview::UnifiedDiff { text: diff, .. } = preview else {
        panic!("parent-reentry edit should produce unified diff");
    };
    let parsed = crate::diff_highlight::parse_unified_diff(diff);
    let expected_relative = PathBuf::from("src")
        .join("item.py")
        .to_string_lossy()
        .into_owned();
    assert_eq!(
        parsed.destination_path.as_deref(),
        Some(expected_relative.as_str())
    );
    state.update(TuiEvent::ToolRequested {
        id: request.id.clone(),
        name: "edit".to_string(),
        target: request.target.clone(),
    });
    state.update(TuiEvent::ToolCompleted {
        id: request.id,
        name: "edit".to_string(),
        status: "completed".to_string(),
        output: result.output.unwrap_or_default(),
        diff: Some(diff.clone()),
        kind: None,
    });

    let job = state
        .pending_edit_highlight_job("parent-reentry-edit")
        .expect("parent-reentry pending job");
    assert_eq!(
        job.absolute_path,
        directory
            .path()
            .join("src/item.py")
            .canonicalize()
            .expect("canonical item")
    );
    assert_eq!(job.display_path, "src/item.py");
    assert_eq!(
        job.parsed.destination_path.as_deref(),
        Some(expected_relative.as_str())
    );
}

#[cfg(unix)]
#[test]
fn app_target_resolution_matches_tool_resolution_table() {
    use std::os::unix::fs::symlink;

    let (directory, state) = configured_edit_state();
    let workspace_root = directory
        .path()
        .canonicalize()
        .expect("canonical workspace");
    std::fs::write(directory.path().join("item.py"), "value = 2\n").expect("root item");
    symlink(
        directory.path().join("src/item.py"),
        directory.path().join("src/alias.py"),
    )
    .expect("alias symlink");
    let outside = tempfile::tempdir().expect("outside root");
    std::fs::create_dir(outside.path().join("child")).expect("outside child");
    std::fs::write(outside.path().join("escaped.py"), "value = 2\n").expect("outside file");
    symlink(
        outside.path().join("child"),
        directory.path().join("linked"),
    )
    .expect("outside child symlink");

    let workspace_name = directory
        .path()
        .file_name()
        .and_then(|name| name.to_str())
        .expect("utf-8 workspace name");
    let parent_reentry = format!("../{workspace_name}/src/item.py");
    let cases = vec![
        ("src/item.py".to_string(), Some("src/item.py")),
        ("src/../item.py".to_string(), Some("item.py")),
        ("src/alias.py".to_string(), Some("src/alias.py")),
        (parent_reentry, Some("src/item.py")),
        ("../escaped.py".to_string(), None),
        ("linked/escaped.py".to_string(), None),
    ];

    for (target, expected_display) in cases {
        let tool_path = orca_tools::resolve_workspace_path(&workspace_root, Some(&target))
            .ok()
            .filter(|path| path.is_file())
            .and_then(|path| path.canonicalize().ok());
        let app_path = state.resolve_edit_target(&target);
        assert_eq!(app_path.is_some(), tool_path.is_some(), "{target}");
        if let (Some((app_absolute, display)), Some(tool_absolute)) = (app_path, tool_path) {
            assert_eq!(app_absolute, tool_absolute, "{target}");
            assert_eq!(
                display,
                expected_display.expect("expected display"),
                "{target}"
            );
        }
    }
}

#[test]
fn reversed_file_headers_are_rejected_before_runtime_spawn() {
    let (_directory, mut state) = configured_edit_state();
    let reversed = "\
+++ b/src/item.py
--- a/src/item.py
@@ -1 +1 @@
-value = 1
+value = 2
";

    submit_live_edit(&mut state, "reversed", "src/item.py", reversed);

    assert_eq!(state.pending_edit_highlight_count(), 0);
    assert!(!state.edit_highlight_runtime_started());
}

#[test]
fn arbitrary_in_hunk_and_trailing_metadata_are_rejected() {
    for (id, diff) in [
        (
            "leading-metadata",
            "\
arbitrary metadata
--- a/src/item.py
+++ b/src/item.py
@@ -1 +1 @@
-value = 1
+value = 2
",
        ),
        (
            "in-hunk-metadata",
            "\
--- a/src/item.py
+++ b/src/item.py
@@ -1,2 +1,2 @@
-value = 1
+value = 2
arbitrary metadata
 shared = 3
",
        ),
        (
            "trailing-metadata",
            "\
--- a/src/item.py
+++ b/src/item.py
@@ -1 +1 @@
-value = 1
+value = 2
arbitrary metadata
",
        ),
    ] {
        let (_directory, mut state) = configured_edit_state();

        submit_live_edit(&mut state, id, "src/item.py", diff);

        assert_eq!(state.pending_edit_highlight_count(), 0, "{id}");
        assert!(!state.edit_highlight_runtime_started(), "{id}");
    }
}

#[test]
fn standard_no_newline_metadata_and_header_timestamps_are_allowed() {
    let (_directory, mut state) = configured_edit_state();
    let diff = "\
--- a/src/item.py\t2026-07-24 10:00:00
+++ b/src/item.py\t2026-07-24 10:01:00
@@ -1 +1 @@
-value = 1
\\ No newline at end of file
+value = 2
\\ No newline at end of file
";

    submit_live_edit(&mut state, "standard-metadata", "src/item.py", diff);

    assert_eq!(state.pending_edit_highlight_count(), 1);
    assert!(
        state
            .pending_edit_highlight_job("standard-metadata")
            .is_some()
    );
}

#[test]
fn zero_new_side_coordinate_is_rejected_before_runtime_spawn() {
    let (_directory, mut state) = configured_edit_state();
    let invalid = "\
--- a/src/item.py
+++ b/src/item.py
@@ -0,0 +0,1 @@
+value = 2
";

    submit_live_edit(&mut state, "zero-new-line", "src/item.py", invalid);

    assert_eq!(state.pending_edit_highlight_count(), 0);
    assert!(!state.edit_highlight_runtime_started());
}

#[test]
fn positive_count_with_zero_start_is_rejected_before_runtime_spawn() {
    let (_directory, mut state) = configured_edit_state();
    let invalid = "\
--- a/src/item.py
+++ b/src/item.py
@@ -0 +1 @@
-value = 1
+value = 2
";

    submit_live_edit(&mut state, "zero-old-start", "src/item.py", invalid);

    assert_eq!(state.pending_edit_highlight_count(), 0);
    assert!(!state.edit_highlight_runtime_started());
}

#[test]
fn positive_start_zero_count_mid_file_insertion_is_eligible() {
    let (directory, mut state) = configured_edit_state();
    std::fs::write(
        directory.path().join("src/item.py"),
        "first = 1\nvalue = 2\n",
    )
    .expect("post-insert file");
    let insertion = "\
--- a/src/item.py
+++ b/src/item.py
@@ -1,0 +2 @@ fn context
+value = 2
";

    submit_live_edit(&mut state, "mid-insert", "src/item.py", insertion);

    assert_eq!(state.pending_edit_highlight_count(), 1);
    assert!(state.pending_edit_highlight_job("mid-insert").is_some());
}

#[test]
fn empty_zero_width_hunk_is_rejected_before_runtime_spawn() {
    let (_directory, mut state) = configured_edit_state();
    let diff = "\
--- a/src/item.py
+++ b/src/item.py
@@ -1,0 +1,0 @@
@@ -1 +1 @@
-value = 1
+value = 2
";

    submit_live_edit(&mut state, "empty-hunk", "src/item.py", diff);

    assert_eq!(state.pending_edit_highlight_count(), 0);
    assert!(!state.edit_highlight_runtime_started());
}

#[test]
fn duplicate_backward_and_overlapping_hunks_are_rejected() {
    let cases = [
        (
            "duplicate-hunk",
            "\
--- a/src/item.py
+++ b/src/item.py
@@ -1 +1 @@
-old = 1
+value = 2
@@ -1 +1 @@
-old = 1
+value = 2
",
        ),
        (
            "backward-hunk",
            "\
--- a/src/item.py
+++ b/src/item.py
@@ -3 +3 @@
-old = 3
+new = 3
@@ -1 +1 @@
-old = 1
+value = 2
",
        ),
        (
            "old-overlap",
            "\
--- a/src/item.py
+++ b/src/item.py
@@ -1,2 +1 @@
-old = 1
-old = 2
+new = 1
@@ -2 +2 @@
-old = 2
+value = 2
",
        ),
        (
            "new-overlap",
            "\
--- a/src/item.py
+++ b/src/item.py
@@ -1 +1,2 @@
-old = 1
+new = 1
+value = 2
@@ -2 +2 @@
-old = 2
+value = 2
",
        ),
    ];

    for (id, diff) in cases {
        let (_directory, mut state) = configured_edit_state();

        submit_live_edit(&mut state, id, "src/item.py", diff);

        assert_eq!(state.pending_edit_highlight_count(), 0, "{id}");
        assert!(!state.edit_highlight_runtime_started(), "{id}");
    }
}

#[test]
fn overflowing_hunk_endpoint_is_rejected() {
    let (_directory, mut state) = configured_edit_state();
    let diff = format!(
        "--- a/src/item.py\n+++ b/src/item.py\n@@ -{},2 +1,2 @@\n-old = 1\n-old = 2\n+value = 2\n+new = 2\n",
        usize::MAX
    );

    submit_live_edit(&mut state, "overflowing-hunk", "src/item.py", &diff);

    assert_eq!(state.pending_edit_highlight_count(), 0);
    assert!(!state.edit_highlight_runtime_started());
}

#[test]
fn two_non_overlapping_hunks_with_function_context_are_eligible() {
    let (directory, mut state) = configured_edit_state();
    std::fs::write(
        directory.path().join("src/item.py"),
        "first = 1\nvalue = 2\nthird = 3\nvalue = 4\n",
    )
    .expect("two-hunk post-edit file");
    let diff = "\
--- a/src/item.py
+++ b/src/item.py
@@ -1,2 +1,2 @@ first section
 first = 1
-old = 1
+value = 2
@@ -3,2 +3,2 @@ second section
 third = 3
-old = 2
+value = 4
";

    submit_live_edit(&mut state, "two-hunks", "src/item.py", diff);

    assert_eq!(state.pending_edit_highlight_count(), 1);
    assert!(state.pending_edit_highlight_job("two-hunks").is_some());
}

#[test]
fn dev_null_counts_correlate_and_delete_only_stays_ineligible() {
    let (_directory, mut state) = configured_edit_state();
    let malformed_add = "\
--- /dev/null
+++ b/src/item.py
@@ -1 +1 @@
-old
+value = 2
";
    let delete = "\
--- a/src/item.py
+++ /dev/null
@@ -1 +0,0 @@
-value = 1
";

    submit_live_edit(&mut state, "malformed-add", "src/item.py", malformed_add);
    assert_eq!(state.pending_edit_highlight_count(), 0);
    assert!(!parsed_diff_structure_matches_target(
        &crate::diff_highlight::parse_unified_diff(malformed_add),
        malformed_add,
        Path::new("src/item.py")
    ));

    assert!(parsed_diff_structure_matches_target(
        &crate::diff_highlight::parse_unified_diff(delete),
        delete,
        Path::new("src/item.py")
    ));
    submit_live_edit(&mut state, "delete", "src/item.py", delete);
    assert_eq!(state.pending_edit_highlight_count(), 0);
    assert!(!state.edit_highlight_runtime_started());
}

#[test]
fn absolute_empty_mismatch_and_symlink_escape_targets_are_rejected() {
    let (directory, mut state) = configured_edit_state();
    let absolute = directory.path().join("src/item.py");
    submit_live_edit(
        &mut state,
        "absolute",
        absolute.to_str().expect("utf-8 absolute path"),
        EDIT_DIFF,
    );
    assert!(state.pending_edit_highlight_job("absolute").is_none());
    assert!(!state.edit_highlight_runtime_started());

    submit_live_edit(&mut state, "empty", "", EDIT_DIFF);
    assert!(state.pending_edit_highlight_job("empty").is_none());
    assert!(!state.edit_highlight_runtime_started());

    submit_live_edit(
        &mut state,
        "mismatch",
        "src/item.py",
        &EDIT_DIFF.replace("src/item.py", "src/other.py"),
    );
    assert!(state.pending_edit_highlight_job("mismatch").is_none());

    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;

        let alias_parent = tempfile::tempdir().expect("workspace alias parent");
        let workspace_alias = alias_parent.path().join("workspace");
        symlink(directory.path(), &workspace_alias).expect("workspace symlink");
        state.configure_syntax_highlighting(
            workspace_alias,
            crate::syntax_highlight::SyntaxTheme::OneHalfDark,
            crate::terminal_capabilities::TerminalColorLevel::TrueColor,
        );
        let outside = tempfile::tempdir().expect("outside directory");
        std::fs::write(outside.path().join("escaped.py"), "value = 2\n").expect("outside file");
        symlink(outside.path(), directory.path().join("linked")).expect("outside symlink");
        submit_live_edit(
            &mut state,
            "symlink-ancestor",
            "linked/escaped.py",
            &EDIT_DIFF.replace("src/item.py", "linked/escaped.py"),
        );
        assert!(!state.edit_highlight_runtime_started());
    }
}

#[test]
fn targetless_tool_request_and_completion_submit_no_job() {
    let (_directory, mut state) = configured_edit_state();
    state.update(TuiEvent::ToolRequested {
        id: "targetless".to_string(),
        name: "edit".to_string(),
        target: None,
    });
    state.update(TuiEvent::ToolCompleted {
        id: "targetless".to_string(),
        name: "edit".to_string(),
        status: "completed".to_string(),
        output: "edited".to_string(),
        diff: Some(EDIT_DIFF.to_string()),
        kind: None,
    });

    assert_eq!(state.pending_edit_highlight_count(), 0);
    assert!(!state.edit_highlight_runtime_started());
}

#[test]
fn completion_with_only_settled_reused_id_pushes_targetless_row() {
    for old_status in ["completed", "failed"] {
        let (_directory, mut state) = configured_edit_state();
        state.push_message(ChatMessage::ToolCall {
            id: "reused".to_string(),
            name: "edit".to_string(),
            target: Some("src/item.py".to_string()),
            status: old_status.to_string(),
            output: Some("old output".to_string()),
            diff: Some(EDIT_DIFF.to_string()),
            kind: None,
            expanded: false,
        });

        state.update(TuiEvent::ToolCompleted {
            id: "reused".to_string(),
            name: "edit".to_string(),
            status: "completed".to_string(),
            output: "new output".to_string(),
            diff: Some(EDIT_DIFF.to_string()),
            kind: None,
        });

        assert_eq!(state.transcript.messages.len(), 2, "{old_status}");
        assert!(matches!(
            &state.transcript.messages[0],
            ChatMessage::ToolCall {
                target: Some(target),
                status,
                output: Some(output),
                ..
            } if target == "src/item.py" && status == old_status && output == "old output"
        ));
        assert!(matches!(
            &state.transcript.messages[1],
            ChatMessage::ToolCall {
                target: None,
                status,
                output: Some(output),
                ..
            } if status == "completed" && output == "new output"
        ));
        assert_eq!(state.pending_edit_highlight_count(), 0);
        assert!(!state.edit_highlight_runtime_started());
    }
}

#[test]
fn injected_worker_spawn_failure_is_silent_and_leaves_no_pending_state() {
    fn fail_runtime() -> std::io::Result<crate::edit_highlight_worker::EditHighlightRuntime> {
        Err(std::io::Error::other("injected spawn failure"))
    }

    let (_directory, mut state) = configured_edit_state();
    state.set_edit_highlight_runtime_factory_for_test(fail_runtime);
    submit_live_edit(&mut state, "edit-1", "src/item.py", EDIT_DIFF);

    assert_eq!(state.transcript.messages.len(), 1);
    assert!(matches!(
        state.transcript.messages.first(),
        Some(ChatMessage::ToolCall { id, .. }) if id == "edit-1"
    ));
    assert_eq!(state.pending_edit_highlight_count(), 0);
    assert!(!state.edit_highlight_runtime_started());
}

#[test]
fn exact_ready_result_touches_only_matching_message_and_stores_arc_map() {
    let (_directory, mut state, job) = state_with_submitted_edit_job();
    state.push_message(ChatMessage::System {
        text: "unrelated".to_string(),
        expanded: false,
    });
    let revisions_before = state.transcript.message_revisions.clone();
    let result = ready_result(job.clone());
    let expected_styles = match &result.outcome {
        crate::edit_highlight_worker::EditHighlightOutcome::Ready { styles } => Arc::clone(styles),
        crate::edit_highlight_worker::EditHighlightOutcome::Failed => unreachable!(),
    };

    assert!(state.apply_edit_highlight_result(result));
    assert_ne!(
        state.transcript.message_revisions[job.message_index],
        revisions_before[job.message_index]
    );
    assert_eq!(
        state.transcript.message_revisions[job.message_index + 1],
        revisions_before[job.message_index + 1]
    );
    assert!(Arc::ptr_eq(
        state
            .edit_highlights
            .applied()
            .get(&state.transcript.message_revisions[job.message_index])
            .map(|highlight| &highlight.styles)
            .expect("applied styles"),
        &expected_styles
    ));
    assert_eq!(
        state.edit_highlights.applied()[&state.transcript.message_revisions[job.message_index]]
            .tool_id,
        job.tool_id
    );
    assert_eq!(
        state.edit_highlights.applied()[&state.transcript.message_revisions[job.message_index]]
            .display_path,
        job.display_path
    );
    assert!(
        state
            .refined_diff_styles(job.message_index, &job.tool_id)
            .is_some()
    );
    assert_eq!(state.pending_edit_highlight_count(), 0);
}

#[test]
fn refinement_rebuilds_only_matching_message_then_steady_and_scroll_build_nothing() {
    use std::cell::RefCell;

    let (_directory, mut state, job) = state_with_submitted_edit_job();
    state.push_message(ChatMessage::System {
        text: "stable".to_string(),
        expanded: false,
    });
    let stable_index = job.message_index + 1;
    let theme = crate::theme::Theme::named(orca_core::config::ThemeName::Dark);
    let built_indices = RefCell::new(Vec::new());

    {
        let messages = &state.transcript.messages;
        let revisions = &state.transcript.message_revisions;
        let highlights = state.edit_highlights.applied();
        let cache = &mut state.transcript.render_cache;
        cache.prepare(
            messages,
            revisions,
            TranscriptRenderContext::new(&theme, 80, 0, false),
            |index, message, theme, width, tick, force_expand| {
                built_indices.borrow_mut().push(index);
                let refined = AppState::refined_diff_styles_for_message(
                    revisions, highlights, index, message,
                );
                crate::ui::build_lines_for_message(
                    message,
                    theme,
                    width,
                    tick,
                    force_expand,
                    refined,
                )
            },
        );
    }
    assert_eq!(
        *built_indices.borrow(),
        vec![job.message_index, stable_index]
    );
    let revisions_before = state.transcript.message_revisions.clone();
    built_indices.borrow_mut().clear();

    assert!(state.apply_edit_highlight_result(ready_result(job.clone())));
    {
        let messages = &state.transcript.messages;
        let revisions = &state.transcript.message_revisions;
        let highlights = state.edit_highlights.applied();
        let cache = &mut state.transcript.render_cache;
        cache.prepare(
            messages,
            revisions,
            TranscriptRenderContext::new(&theme, 80, 0, false),
            |index, message, theme, width, tick, force_expand| {
                built_indices.borrow_mut().push(index);
                let refined = AppState::refined_diff_styles_for_message(
                    revisions, highlights, index, message,
                );
                crate::ui::build_lines_for_message(
                    message,
                    theme,
                    width,
                    tick,
                    force_expand,
                    refined,
                )
            },
        );
    }

    assert_eq!(*built_indices.borrow(), vec![job.message_index]);
    assert_eq!(state.transcript.render_cache.last_prepare_visited(), 1);
    assert_eq!(
        state.transcript.message_revisions[stable_index],
        revisions_before[stable_index]
    );
    let viewport = state
        .transcript
        .render_cache
        .viewport(0, usize::MAX, usize::MAX);
    let inserted = inserted_source_line(&viewport.lines, "value = 2");
    assert!(
        inserted
            .spans
            .iter()
            .any(|span| { span.style.fg == Some(ratatui::style::Color::Magenta) })
    );

    built_indices.borrow_mut().clear();
    {
        let messages = &state.transcript.messages;
        let revisions = &state.transcript.message_revisions;
        let highlights = state.edit_highlights.applied();
        let cache = &mut state.transcript.render_cache;
        cache.prepare(
            messages,
            revisions,
            TranscriptRenderContext::new(&theme, 80, 0, false),
            |index, message, theme, width, tick, force_expand| {
                built_indices.borrow_mut().push(index);
                let refined = AppState::refined_diff_styles_for_message(
                    revisions, highlights, index, message,
                );
                crate::ui::build_lines_for_message(
                    message,
                    theme,
                    width,
                    tick,
                    force_expand,
                    refined,
                )
            },
        );
    }
    assert!(built_indices.borrow().is_empty());
    assert_eq!(state.transcript.render_cache.last_prepare_visited(), 0);

    let _ = state.transcript.render_cache.viewport(0, 0, 1);
    let _ = state
        .transcript
        .render_cache
        .viewport(0, usize::MAX, usize::MAX);
    assert!(built_indices.borrow().is_empty());
    assert_eq!(state.transcript.render_cache.last_prepare_visited(), 0);
}

#[test]
fn real_worker_result_becomes_exact_message_styles_and_warms_rendering() {
    const SCOPED_DIFF: &str = "\
--- a/item.py
+++ b/item.py
@@ -3,2 +3,2 @@
     \"\"\"
-    field = 0
+    field = 1
";
    let directory = tempfile::tempdir().expect("scoped edit workspace");
    std::fs::write(
        directory.path().join("item.py"),
        "\
class Item:
    \"\"\"Summary.
    \"\"\"
    field = 1
",
    )
    .expect("post-edit Python file");
    let mut state = state();
    state.configure_syntax_highlighting(
        directory.path().to_path_buf(),
        crate::syntax_highlight::SyntaxTheme::OneHalfDark,
        crate::terminal_capabilities::TerminalColorLevel::TrueColor,
    );
    submit_live_edit(&mut state, "scoped-edit", "item.py", SCOPED_DIFF);
    let theme = crate::theme::Theme::named(orca_core::config::ThemeName::Dark);
    let cold = crate::ui::build_lines_for_message(
        &state.transcript.messages[0],
        &theme,
        80,
        0,
        false,
        None,
    );

    let deadline = Instant::now() + std::time::Duration::from_secs(2);
    loop {
        if state.poll_edit_highlight_results() {
            break;
        }
        assert!(
            state.edit_highlight_needs_tick(),
            "worker stopped pending without applying a result"
        );
        assert!(
            Instant::now() < deadline,
            "worker did not return before the bounded deadline"
        );
        std::thread::yield_now();
    }

    let refined = state
        .refined_diff_styles(0, "scoped-edit")
        .expect("exact message refinement");
    assert!(refined.contains_key(&3));
    assert!(refined.contains_key(&4));
    let warm = crate::ui::build_lines_for_message(
        &state.transcript.messages[0],
        &theme,
        80,
        0,
        false,
        Some(refined),
    );
    let cold_field = inserted_source_line(&cold, "    field = 1");
    let warm_field = inserted_source_line(&warm, "    field = 1");

    // spans[0] is the `    │ ` output rail and spans[1] is the diff gutter marker;
    // the syntax-highlighted source content starts at spans[2].
    assert_ne!(warm_field.spans[2..], cold_field.spans[2..]);
    assert_eq!(
        normalized_source_spans(&warm_field.spans[2..]),
        normalized_source_spans(&refined[&4])
    );
    assert!(!state.edit_highlight_needs_tick());
}

#[test]
fn failed_result_finishes_pending_without_touching_or_noise() {
    let (_directory, mut state, job) = state_with_submitted_edit_job();
    let revisions_before = state.transcript.message_revisions.clone();
    let messages_before = state.transcript.messages.len();

    assert!(!state.apply_edit_highlight_result(
        crate::edit_highlight_worker::EditHighlightResult {
            job: job.clone(),
            outcome: crate::edit_highlight_worker::EditHighlightOutcome::Failed,
        }
    ));

    assert_eq!(state.pending_edit_highlight_count(), 0);
    assert!(
        state
            .refined_diff_styles(job.message_index, &job.tool_id)
            .is_none()
    );
    assert_eq!(state.transcript.message_revisions, revisions_before);
    assert_eq!(state.transcript.messages.len(), messages_before);
}

#[test]
fn stale_edit_highlight_identity_is_rejected_without_touching_message() {
    type Mutation = Box<dyn Fn(&mut AppState, &mut crate::edit_highlight_worker::EditHighlightJob)>;
    let mutations: Vec<Mutation> = vec![
        Box::new(|state, job| {
            state.touch_message(job.message_index);
        }),
        Box::new(|_, job| job.job_id += 1),
        Box::new(|_, job| job.message_index += 1),
        Box::new(|_, job| job.tool_id = "other-tool".to_string()),
        Box::new(|_, job| job.absolute_path = PathBuf::from("/other/item.py")),
        Box::new(|_, job| job.display_path = "src/other.py".to_string()),
        Box::new(|state, _| {
            state.set_syntax_theme_for_test(crate::syntax_highlight::SyntaxTheme::OneHalfLight);
        }),
        Box::new(|_, job| {
            job.syntax_theme_revision = crate::terminal_capabilities::syntax_style_revision(
                crate::syntax_highlight::SyntaxTheme::OneHalfLight,
                job.syntax_color_level,
            );
        }),
        Box::new(|state, job| {
            let ChatMessage::ToolCall { diff, .. } =
                &mut state.transcript.messages[job.message_index]
            else {
                unreachable!();
            };
            *diff = Some(EDIT_DIFF.replace("value = 2", "value = 3"));
        }),
        Box::new(|state, job| {
            let ChatMessage::ToolCall { target, .. } =
                &mut state.transcript.messages[job.message_index]
            else {
                unreachable!();
            };
            *target = Some("src/other.py".to_string());
        }),
    ];

    for mutate in mutations {
        let (_directory, mut state, mut job) = state_with_submitted_edit_job();
        mutate(&mut state, &mut job);
        let revisions_before = state.transcript.message_revisions.clone();

        assert!(!state.apply_edit_highlight_result(ready_result(job.clone())));
        assert!(
            state
                .refined_diff_styles(job.message_index, &job.tool_id)
                .is_none()
        );
        assert_eq!(state.transcript.message_revisions, revisions_before);
    }
}

#[test]
fn stale_edit_highlight_is_rejected_when_only_syntax_color_level_changes() {
    let (_directory, mut state, job) = state_with_submitted_edit_job();
    let syntax_theme = state.syntax_theme_for_test();
    state
        .set_syntax_color_level_for_test(crate::terminal_capabilities::TerminalColorLevel::Ansi256);
    let revisions_before = state.transcript.message_revisions.clone();

    assert_eq!(state.syntax_theme_for_test(), syntax_theme);
    assert_ne!(state.syntax_color_level_for_test(), job.syntax_color_level);
    assert_ne!(
        crate::terminal_capabilities::syntax_style_revision(
            state.syntax_theme_for_test(),
            state.syntax_color_level_for_test(),
        ),
        job.syntax_theme_revision
    );
    assert!(!state.apply_edit_highlight_result(ready_result(job.clone())));
    assert!(
        state
            .refined_diff_styles(job.message_index, &job.tool_id)
            .is_none()
    );
    assert_eq!(state.transcript.message_revisions, revisions_before);
}

#[test]
fn ready_result_rejects_current_failed_status_without_touching() {
    let (_directory, mut state, job) = state_with_submitted_edit_job();
    let ChatMessage::ToolCall { status, .. } = &mut state.transcript.messages[job.message_index]
    else {
        unreachable!();
    };
    *status = "failed".to_string();
    let revisions = state.transcript.message_revisions.clone();

    assert!(!state.apply_edit_highlight_result(ready_result(job.clone())));
    assert_eq!(state.transcript.message_revisions, revisions);
    assert!(
        state
            .refined_diff_styles(job.message_index, &job.tool_id)
            .is_none()
    );
}

#[test]
fn ready_result_rejects_current_row_tool_id_and_finishes_pending() {
    let (_directory, mut state, job) = state_with_submitted_edit_job();
    let ChatMessage::ToolCall { id, .. } = &mut state.transcript.messages[job.message_index] else {
        unreachable!();
    };
    *id = "different-current-id".to_string();
    let revisions = state.transcript.message_revisions.clone();

    assert!(!state.apply_edit_highlight_result(ready_result(job.clone())));
    assert_eq!(state.pending_edit_highlight_count(), 0);
    assert_eq!(state.transcript.message_revisions, revisions);
    assert!(state.edit_highlights.applied().is_empty());
}

#[test]
fn ready_result_rejects_current_diff_destination_mismatch() {
    let (directory, mut state, job) = state_with_submitted_edit_job();
    std::fs::write(directory.path().join("src/other.py"), "value = 2\n")
        .expect("other post-edit file");
    let ChatMessage::ToolCall { diff, .. } = &mut state.transcript.messages[job.message_index]
    else {
        unreachable!();
    };
    *diff = Some(EDIT_DIFF.replace("src/item.py", "src/other.py"));
    let revisions = state.transcript.message_revisions.clone();

    assert!(!state.apply_edit_highlight_result(ready_result(job.clone())));
    assert_eq!(state.transcript.message_revisions, revisions);
    assert!(
        state
            .refined_diff_styles(job.message_index, &job.tool_id)
            .is_none()
    );
}

#[cfg(unix)]
#[test]
fn ready_result_rejects_retargeted_symlink_on_apply_path() {
    use std::os::unix::fs::symlink;

    let (directory, mut state, job) = real_alias_edit_state();
    std::fs::write(directory.path().join("src/other.py"), "value = 2\n")
        .expect("other post-edit file");
    let alias = directory.path().join("src/alias.py");
    assert_eq!(job.display_path, "src/alias.py");
    std::fs::remove_file(&alias).expect("remove initial alias");
    symlink(directory.path().join("src/other.py"), &alias).expect("retarget alias");
    let revisions = state.transcript.message_revisions.clone();

    assert!(!state.apply_edit_highlight_result(ready_result(job.clone())));
    assert_eq!(state.pending_edit_highlight_count(), 0);
    assert_eq!(state.transcript.message_revisions, revisions);
    assert!(
        state
            .refined_diff_styles(job.message_index, &job.tool_id)
            .is_none()
    );
}

#[test]
fn stale_result_does_not_remove_newer_pending_job_for_same_tool() {
    let (_directory, mut state, stale_job) = state_with_submitted_edit_job();
    submit_live_edit(&mut state, "edit-1", "src/item.py", EDIT_DIFF);
    let newer_job = state
        .pending_edit_highlight_job("edit-1")
        .expect("newer pending job");
    assert_ne!(stale_job.job_id, newer_job.job_id);

    assert!(!state.apply_edit_highlight_result(ready_result(stale_job)));
    assert_eq!(
        state
            .pending_edit_highlight_job("edit-1")
            .expect("newer job preserved")
            .job_id,
        newer_job.job_id
    );
}

#[test]
fn touch_mutate_and_replace_cancel_only_their_exact_pending_message() {
    for action in ["touch", "mutate", "replace"] {
        let (_directory, mut state) = configured_edit_state();
        submit_live_edit(&mut state, "edit-a", "src/item.py", EDIT_DIFF);
        let job_a = state
            .pending_edit_highlight_job("edit-a")
            .expect("pending A");
        submit_live_edit(&mut state, "edit-b", "src/item.py", EDIT_DIFF);
        let job_b = state
            .pending_edit_highlight_job("edit-b")
            .expect("pending B");
        assert_eq!(state.pending_edit_highlight_count(), 2);

        match action {
            "touch" => {
                assert!(state.touch_message(job_a.message_index));
            }
            "mutate" => {
                state
                    .mutate_message(job_a.message_index, |message| {
                        let ChatMessage::ToolCall { expanded, .. } = message else {
                            unreachable!();
                        };
                        *expanded = true;
                    })
                    .expect("mutate A");
            }
            "replace" => {
                let replacement = state.transcript.messages[job_a.message_index].clone();
                assert!(state.replace_message(job_a.message_index, replacement));
            }
            _ => unreachable!(),
        }

        assert!(
            state.pending_edit_highlight_job("edit-a").is_none(),
            "{action}"
        );
        assert_eq!(
            state
                .pending_edit_highlight_job("edit-b")
                .expect("unrelated B remains")
                .job_id,
            job_b.job_id,
            "{action}"
        );
        assert_eq!(state.pending_edit_highlight_count(), 1, "{action}");
        assert!(state.edit_highlight_needs_tick(), "{action}");
        assert!(state.apply_edit_highlight_result(ready_result(job_b.clone())));
        assert!(
            state
                .refined_diff_styles(job_b.message_index, &job_b.tool_id)
                .is_some()
        );
    }
}

#[test]
fn replacing_non_tool_message_keeps_unrelated_edit_pending() {
    let (_directory, mut state) = configured_edit_state();
    state.push_message(ChatMessage::Reasoning {
        text: "old".to_string(),
        expanded: false,
    });
    submit_live_edit(&mut state, "edit-a", "src/item.py", EDIT_DIFF);
    let job = state
        .pending_edit_highlight_job("edit-a")
        .expect("pending edit");

    assert!(state.replace_message(
        0,
        ChatMessage::Reasoning {
            text: "new".to_string(),
            expanded: false,
        }
    ));

    assert_eq!(
        state
            .pending_edit_highlight_job("edit-a")
            .expect("edit pending survives")
            .job_id,
        job.job_id
    );
    assert!(state.edit_highlight_needs_tick());
    assert!(state.apply_edit_highlight_result(ready_result(job.clone())));
    assert!(
        state
            .refined_diff_styles(job.message_index, &job.tool_id)
            .is_some()
    );
}

#[test]
fn disconnected_worker_is_abandoned_silently_and_next_edit_respawns() {
    fn disconnected(
        _runtime: &mut crate::edit_highlight_worker::EditHighlightRuntime,
    ) -> crate::edit_highlight_worker::DrainResults {
        crate::edit_highlight_worker::DrainResults {
            results: Vec::new(),
            disconnected: true,
        }
    }

    let (_directory, mut state, _job) = state_with_submitted_edit_job();
    let revisions_before = state.transcript.message_revisions.clone();
    let messages_before = state.transcript.messages.len();
    state.set_edit_highlight_drain_for_test(Some(disconnected));

    assert!(!state.poll_edit_highlight_results());
    assert!(!state.edit_highlight_runtime_started());
    assert_eq!(state.pending_edit_highlight_count(), 0);
    assert_eq!(state.transcript.message_revisions, revisions_before);
    assert_eq!(state.transcript.messages.len(), messages_before);

    state.set_edit_highlight_drain_for_test(None);
    submit_live_edit(&mut state, "edit-2", "src/item.py", EDIT_DIFF);
    assert!(state.edit_highlight_runtime_started());
    assert_eq!(state.pending_edit_highlight_count(), 1);
}

#[test]
fn tool_touch_mutate_and_replace_remove_applied_map_before_revision_change() {
    for action in ["touch", "mutate", "replace"] {
        let (_directory, mut state, job) = state_with_submitted_edit_job();
        assert!(state.apply_edit_highlight_result(ready_result(job.clone())));
        let revision = state.transcript.message_revisions[job.message_index];

        match action {
            "touch" => {
                state.touch_message(job.message_index);
            }
            "mutate" => {
                state.mutate_message(job.message_index, |message| {
                    let ChatMessage::ToolCall { expanded, .. } = message else {
                        unreachable!();
                    };
                    *expanded = true;
                });
            }
            "replace" => {
                let replacement = state.transcript.messages[job.message_index].clone();
                state.replace_message(job.message_index, replacement);
            }
            _ => unreachable!(),
        }

        assert!(state.transcript.message_revisions[job.message_index] > revision);
        assert!(
            state
                .refined_diff_styles(job.message_index, &job.tool_id)
                .is_none()
        );
    }
}

#[test]
fn message_lifecycle_prunes_applied_maps_and_pending_jobs() {
    for action in ["clear", "replace", "truncate", "retain"] {
        let (_directory, mut state, job) = state_with_submitted_edit_job();
        assert!(state.apply_edit_highlight_result(ready_result(job.clone())));
        submit_live_edit(&mut state, "edit-2", "src/item.py", EDIT_DIFF);
        assert_eq!(state.pending_edit_highlight_count(), 1);

        match action {
            "clear" => state.clear_messages(),
            "replace" => state.replace_messages([ChatMessage::System {
                text: "new".to_string(),
                expanded: false,
            }]),
            "truncate" => state.truncate_messages(job.message_index),
            "retain" => {
                state.retain_messages(|message| !matches!(message, ChatMessage::ToolCall { .. }))
            }
            _ => unreachable!(),
        }

        assert!(
            state
                .refined_diff_styles(job.message_index, &job.tool_id)
                .is_none()
        );
        assert_eq!(state.pending_edit_highlight_count(), 0);
    }
}

#[test]
fn retained_reindexing_clears_all_pending_jobs_conservatively() {
    let (_directory, mut state, job) = state_with_submitted_edit_job();
    state.transcript.messages.insert(
        0,
        ChatMessage::System {
            text: "remove".to_string(),
            expanded: false,
        },
    );
    state.reconcile_message_tracking();
    assert_eq!(state.pending_edit_highlight_count(), 1);

    state.retain_messages(
        |message| !matches!(message, ChatMessage::System { text, .. } if text == "remove"),
    );

    assert_eq!(state.pending_edit_highlight_count(), 0);
    let revisions = state.transcript.message_revisions.clone();
    assert!(!state.apply_edit_highlight_result(ready_result(job.clone())));
    assert_eq!(state.transcript.message_revisions, revisions);
    assert!(
        state
            .refined_diff_styles(job.message_index, &job.tool_id)
            .is_none()
    );
}

#[test]
fn removed_message_result_and_reused_identity_never_inherit_styles() {
    let (_directory, mut state, job) = state_with_submitted_edit_job();
    state.clear_messages();
    state.push_message(ChatMessage::ToolCall {
        id: job.tool_id.clone(),
        name: "edit".to_string(),
        target: Some(job.display_path.clone()),
        status: "completed".to_string(),
        output: None,
        diff: Some(EDIT_DIFF.to_string()),
        kind: None,
        expanded: false,
    });

    assert!(!state.apply_edit_highlight_result(ready_result(job.clone())));
    assert!(state.refined_diff_styles(0, &job.tool_id).is_none());
}

#[test]
fn direct_push_with_reused_tool_id_does_not_inherit_applied_styles() {
    let (_directory, mut state, job) = state_with_submitted_edit_job();
    assert!(state.apply_edit_highlight_result(ready_result(job.clone())));

    state.push_message(ChatMessage::ToolCall {
        id: job.tool_id.clone(),
        name: "edit".to_string(),
        target: Some(job.display_path.clone()),
        status: "running".to_string(),
        output: None,
        diff: None,
        kind: None,
        expanded: false,
    });

    assert!(state.refined_diff_styles(0, &job.tool_id).is_none());
    assert!(state.refined_diff_styles(1, &job.tool_id).is_none());
}

#[test]
fn duplicate_tool_id_map_is_bound_to_exact_message_revision() {
    let (_directory, mut state) = configured_edit_state();
    state.push_message(ChatMessage::ToolCall {
        id: "duplicate".to_string(),
        name: "edit".to_string(),
        target: Some("src/item.py".to_string()),
        status: "completed".to_string(),
        output: Some("older".to_string()),
        diff: Some(EDIT_DIFF.to_string()),
        kind: None,
        expanded: false,
    });
    submit_live_edit(&mut state, "duplicate", "src/item.py", EDIT_DIFF);
    let job = state
        .pending_edit_highlight_job("duplicate")
        .expect("newer duplicate job");
    assert_eq!(job.message_index, 1);

    assert!(state.apply_edit_highlight_result(ready_result(job.clone())));
    assert!(
        AppState::refined_diff_styles_for_message(
            &state.transcript.message_revisions,
            state.edit_highlights.applied(),
            0,
            &state.transcript.messages[0],
        )
        .is_none()
    );
    assert!(
        AppState::refined_diff_styles_for_message(
            &state.transcript.message_revisions,
            state.edit_highlights.applied(),
            1,
            &state.transcript.messages[1],
        )
        .is_some()
    );

    state.truncate_messages(1);

    assert!(state.refined_diff_styles(0, "duplicate").is_none());
    assert!(state.edit_highlights.applied().is_empty());
}

#[test]
fn partial_prune_keeps_unrelated_applied_revision() {
    let (_directory, mut state) = configured_edit_state();
    submit_live_edit(&mut state, "edit-a", "src/item.py", EDIT_DIFF);
    let job_a = state
        .pending_edit_highlight_job("edit-a")
        .expect("pending A");
    submit_live_edit(&mut state, "edit-b", "src/item.py", EDIT_DIFF);
    let job_b = state
        .pending_edit_highlight_job("edit-b")
        .expect("pending B");
    assert!(state.apply_edit_highlight_result(ready_result(job_a)));
    assert!(state.apply_edit_highlight_result(ready_result(job_b)));
    assert!(state.refined_diff_styles(0, "edit-a").is_some());
    assert!(state.refined_diff_styles(1, "edit-b").is_some());

    state.truncate_messages(1);

    assert!(state.refined_diff_styles(0, "edit-a").is_some());
    assert_eq!(state.edit_highlights.applied().len(), 1);
}

#[test]
fn reused_tool_id_live_submission_applies_only_to_new_row() {
    let (_directory, mut state, first_job) = state_with_submitted_edit_job();
    assert!(state.apply_edit_highlight_result(ready_result(first_job)));
    assert!(state.refined_diff_styles(0, "edit-1").is_some());

    submit_live_edit(&mut state, "edit-1", "src/item.py", EDIT_DIFF);
    let new_job = state
        .pending_edit_highlight_job("edit-1")
        .expect("new reused job");
    assert_eq!(new_job.message_index, 1);
    assert!(state.apply_edit_highlight_result(ready_result(new_job)));

    assert!(state.refined_diff_styles(0, "edit-1").is_none());
    assert!(state.refined_diff_styles(1, "edit-1").is_some());
}

/// Sibling agent switch preserves parent workflow task list.
/// When switching from child-a directly to child-b the background_workflow_tasks
/// snapshot must come from the parent list, not from child-a's projection.
#[test]
fn sibling_child_focus_switch_preserves_parent_workflow_tasks() {
    let mut state = state();

    // Load two parent-level workflow tasks.
    let parent_task_a = workflow_task_summary("parent-a", "Parent task A");
    let parent_task_b = workflow_task_summary("parent-b", "Parent task B");
    state.apply_workflow_tasks_for_test(vec![parent_task_a.clone(), parent_task_b.clone()]);

    // Enter child-a from Main. The current workflow list (parent tasks) must be
    // snapshotted into background_workflow_tasks.
    state.update(TuiEvent::ChildFocusChanged {
        task_id: Some("child-a".into()),
    });
    // Simulate child-a's projection arriving with only child-specific tasks.
    let child_a_task = {
        let mut t = workflow_task_summary("child-a-task", "Child A only task");
        t.task_type = TaskType::Subagent;
        t
    };
    state.apply_workflow_tasks_for_test(vec![child_a_task.clone()]);

    assert_eq!(
        state
            .workflow_tasks()
            .iter()
            .map(|task| task.id.as_str())
            .collect::<Vec<_>>(),
        vec!["child-a-task"],
        "the focused child projection must remain visible"
    );

    // Switch directly to child-b without returning to main.
    state.update(TuiEvent::ChildFocusChanged {
        task_id: Some("child-b".into()),
    });

    // After the sibling switch, background_workflow_tasks must still contain the
    // PARENT snapshot (parent-a, parent-b), not child-a's projection.
    let bg = &state.background_workflow_tasks;
    assert!(
        bg.iter().any(|t| t.id == "parent-a"),
        "background_workflow_tasks should contain parent-a after sibling switch, got: {:?}",
        bg.iter().map(|t| &t.id).collect::<Vec<_>>()
    );
    assert!(
        bg.iter().any(|t| t.id == "parent-b"),
        "background_workflow_tasks should contain parent-b after sibling switch"
    );
    assert!(
        !bg.iter().any(|t| t.id == "child-a-task"),
        "background_workflow_tasks must NOT contain child-a-task after sibling switch (parent snapshot must be preserved)"
    );
    assert_eq!(
        state.conversation_target(),
        &ConversationTarget::Subagent {
            task_id: "child-b".into()
        }
    );
}

/// Entering a child keeps the parent's shell tasks in the background list, as
/// a task list update with Main in view stores them: the child's projection
/// merges over that list, and the parent's shell tasks stay command tasks.
#[test]
fn entering_a_child_keeps_the_parent_shell_tasks_in_the_background_list() {
    let mut state = state();
    let parent = workflow_task_summary("parent-a", "Parent task A");
    let mut shell = workflow_task_summary("parent-shell", "sleep 1; exit 3");
    shell.task_type = TaskType::Shell;
    shell.status = TaskStatus::Failed;
    shell.error = Some("exit code 3".to_string());
    state.apply_workflow_tasks_for_test(vec![parent, shell]);

    state.update(TuiEvent::ChildFocusChanged {
        task_id: Some("child-a".into()),
    });
    assert!(
        state
            .background_workflow_tasks
            .iter()
            .any(|task| task.id == "parent-shell"),
        "the background list lost the parent's shell task: {:?}",
        state
            .background_workflow_tasks
            .iter()
            .map(|task| &task.id)
            .collect::<Vec<_>>()
    );

    let mut child = workflow_task_summary("child-a-task", "child work");
    child.task_type = TaskType::Subagent;
    state.update(TuiEvent::SurfaceProjectionSynced(Box::new(
        SurfaceProjectionState {
            cursor: crate::surface_projection::test_surface_cursor(2),
            session_id: Some("child-session".to_string()),
            title: "Child session".to_string(),
            usage_revision: 1,
            usage: UsageTotals::default(),
            context_revision: 1,
            context_used_tokens: 0,
            context_limit_tokens: 128_000,
            workflow_tasks: vec![child],
            current_goal: None,
            foreground_operation_id: None,
            recoverable_operation_id: None,
            goal_presentation: None,
            session_presentation: None,
            mcp_catalog: Default::default(),
        },
    )));
    assert!(
        state
            .command_tasks()
            .iter()
            .any(|task| task.id == "parent-shell")
    );
    assert!(
        state
            .workflow_tasks()
            .iter()
            .all(|task| task.id != "parent-shell")
    );
    assert!(
        state
            .workflow_tasks()
            .iter()
            .any(|task| task.id == "child-a-task")
    );
}

/// End-to-end: main → child-a → main → child-b, verifying conversation_target at
/// every hop and that a session reset clears the target back to Main.
#[test]
fn conversation_target_survives_full_main_child_sibling_session_reset_cycle() {
    let mut state = state();

    // Start at Main.
    assert_eq!(state.conversation_target(), &ConversationTarget::Main);

    // Navigate into child-a via ChildFocusChanged.
    state.update(TuiEvent::ChildFocusChanged {
        task_id: Some("child-a".into()),
    });
    assert_eq!(
        state.conversation_target(),
        &ConversationTarget::Subagent {
            task_id: "child-a".into()
        }
    );

    // Navigate back to main.
    state.update(TuiEvent::ChildFocusChanged { task_id: None });
    assert_eq!(state.conversation_target(), &ConversationTarget::Main);

    // Navigate into sibling child-b.
    state.update(TuiEvent::ChildFocusChanged {
        task_id: Some("child-b".into()),
    });
    assert_eq!(
        state.conversation_target(),
        &ConversationTarget::Subagent {
            task_id: "child-b".into()
        }
    );

    // A new session must clear the target back to Main.
    state.update(TuiEvent::NewSessionStarted);
    assert_eq!(
        state.conversation_target(),
        &ConversationTarget::Main,
        "conversation_target must be Main after NewSessionStarted"
    );

    // Navigate to another child and verify a second NewSessionStarted still resets.
    state.update(TuiEvent::ChildFocusChanged {
        task_id: Some("child-c".into()),
    });
    assert_eq!(
        state.conversation_target(),
        &ConversationTarget::Subagent {
            task_id: "child-c".into()
        },
    );
    state.update(TuiEvent::NewSessionStarted);
    assert_eq!(
        state.conversation_target(),
        &ConversationTarget::Main,
        "conversation_target must be Main after second NewSessionStarted"
    );
}

#[test]
fn disconnected_job_sender_drops_runtime_without_noise_or_extra_revision() {
    fn disconnected_runtime() -> std::io::Result<crate::edit_highlight_worker::EditHighlightRuntime>
    {
        Ok(crate::edit_highlight_worker::EditHighlightRuntime::disconnected_for_test())
    }

    let (_directory, mut state) = configured_edit_state();
    state.set_edit_highlight_runtime_factory_for_test(disconnected_runtime);
    state.update(TuiEvent::ToolRequested {
        id: "send-failure".to_string(),
        name: "edit".to_string(),
        target: Some("src/item.py".to_string()),
    });
    let revision_before_completion = state.transcript.message_revisions[0];

    state.update(TuiEvent::ToolCompleted {
        id: "send-failure".to_string(),
        name: "edit".to_string(),
        status: "completed".to_string(),
        output: "edited src/item.py".to_string(),
        diff: Some(EDIT_DIFF.to_string()),
        kind: None,
    });

    assert_eq!(state.transcript.messages.len(), 1);
    assert_eq!(
        state.transcript.message_revisions[0],
        revision_before_completion.saturating_add(1)
    );
    assert!(matches!(
        &state.transcript.messages[0],
        ChatMessage::ToolCall {
            status,
            output: Some(output),
            ..
        } if status == "completed" && output == "edited src/item.py"
    ));
    assert_eq!(state.pending_edit_highlight_count(), 0);
    assert_eq!(state.successful_edit_highlight_submit_count(), 0);
    assert!(!state.edit_highlight_runtime_started());
}
#[test]
fn a_finished_agents_view_says_it_is_read_only_and_hands_a_message_back() {
    crate::hosted_child::tests::check_finished_submit();
}

#[test]
fn an_agent_that_finishes_on_screen_becomes_read_only() {
    crate::hosted_child::tests::check_finished_edge();
}

#[test]
fn a_finished_agent_returns_to_running_main_with_only_its_own_reader() {
    crate::hosted_child::tests::check_finished_return();
}

#[test]
fn help_leaves_an_open_plan_proposal_in_control() {
    let mut state = state();
    state.plan_approval_dialog = Some(crate::types::PlanApprovalDialog {
        plan: "A plan".into(),
        selected: 0,
    });
    crate::surfaces::help::open(&mut state);
    assert!(state.command_surface.is_none());
    assert_eq!(
        state.blocking_layer(),
        Some(crate::types::BlockingLayer::PlanApproval)
    );
}

#[test]
fn rewind_dialog_blocks_globals_like_other_dialogs() {
    let mut state = state();
    state.rewind = Some(RewindState::new(None));
    assert_layer_suppresses_global_shortcuts("rewind", state);
}

fn assert_layer_suppresses_global_shortcuts(name: &str, mut state: AppState) {
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

    let (actions, _) = mpsc::unbounded();
    let mut vim = crate::vim::VimState::new(false);
    let config = crate::test_support::test_run_config();
    let original_mode = state.approval_mode;
    let original_surface = state.command_surface.as_ref().map(|surface| surface.kind);
    let mut cleared = false;
    for (code, modifiers) in [
        (KeyCode::Char('?'), KeyModifiers::NONE),
        (KeyCode::Char('f'), KeyModifiers::CONTROL),
        (KeyCode::Char('l'), KeyModifiers::CONTROL),
        (KeyCode::BackTab, KeyModifiers::SHIFT),
    ] {
        crate::key_event_actions::handle_key_event_preflight(
            KeyEvent::new(code, modifiers),
            &mut state,
            &config,
            &actions,
            &mut vim,
            false,
            || {
                cleared = true;
                Ok(())
            },
        )
        .unwrap();
    }
    assert_eq!(
        state.command_surface.as_ref().map(|surface| surface.kind),
        original_surface,
        "{name}"
    );
    assert!(!state.transcript.search.open, "{name}");
    assert!(!cleared, "{name}");
    assert_eq!(state.approval_mode, original_mode, "{name}");
}

#[test]
fn every_blocking_layer_is_an_allowed_kind() {
    use crate::types::BlockingLayer;
    for (name, state) in crate::test_support::blocking_layer_states() {
        match state
            .blocking_layer()
            .unwrap_or_else(|| panic!("missing layer for {name}"))
        {
            BlockingLayer::FullAccess
            | BlockingLayer::Confirm
            | BlockingLayer::Setup
            | BlockingLayer::Approval
            | BlockingLayer::Questionnaire
            | BlockingLayer::PlanApproval
            | BlockingLayer::Recovery
            | BlockingLayer::ImageViewer
            | BlockingLayer::CommandSurface => {}
        }
    }
}

#[test]
fn delivery_waits_for_an_open_reply_and_deduplicates_pending_and_restored_rows() {
    let report = crate::test_support::delivery("r1", "Daily report", Some("Findings"));
    let event = TuiEvent::Delivery(report.clone());
    let mut idle = state();
    idle.update(event.clone());
    idle.update(event.clone());
    assert_eq!(idle.status, AppStatus::Idle);
    assert!(
        matches!(idle.transcript.messages.as_slice(), [ChatMessage::Delivery(d)] if d == &report)
    );

    let mut live = state();
    live.enter_running();
    live.update(TuiEvent::MessageDelta("first".into()));
    live.update(event.clone());
    live.update(event.clone());
    assert!(
        !live
            .transcript
            .messages
            .iter()
            .any(|row| matches!(row, ChatMessage::Delivery(_)))
    );
    live.update(TuiEvent::MessageDelta(" and last\n".into()));
    live.update(TuiEvent::AssistantResponseCompleted(
        Some("first and last".into()),
        None,
    ));
    live.update(TuiEvent::AssistantStreamClosed);
    assert!(
        matches!(live.transcript.messages.last(), Some(ChatMessage::Delivery(d)) if d == &report)
    );
    live.update(TuiEvent::SessionCompleted {
        status: "success".into(),
    });
    assert!(
        matches!(live.transcript.messages.as_slice(), [ChatMessage::Assistant(text), ChatMessage::Delivery(d)] if text.trim() == "first and last" && d == &report)
    );

    assert_eq!(
        live.nth_final_assistant_response(1).map(str::trim),
        Some("first and last")
    );
    assert_eq!(live.nth_final_assistant_response(2), None);
    assert!(
        live.transcript
            .messages
            .iter()
            .all(|row| !matches!(row, ChatMessage::User(_)))
    );
    live.remove_after_last_user();
    assert_eq!(live.transcript.messages.len(), 2);

    let mut restored = state();
    restored.update(TuiEvent::HistoryLoaded {
        agent_lines: Default::default(),
        messages: vec![ChatMessage::Delivery(report)],
        plan: None,
        label: "Resumed".into(),
    });
    restored.update(event);
    assert_eq!(restored.transcript.messages.len(), 2);
}

#[test]
fn delivery_waits_for_streamed_reasoning_to_finish() {
    let mut live = state();
    live.enter_running();
    live.update(TuiEvent::ReasoningDelta("first".into()));
    live.update(TuiEvent::Delivery(crate::test_support::delivery(
        "r1",
        "Daily report",
        None,
    )));
    live.update(TuiEvent::ReasoningDelta(" and last".into()));
    assert!(matches!(
        live.transcript.messages.as_slice(),
        [ChatMessage::Reasoning { text, .. }] if text == "first and last"
    ));
    live.update(TuiEvent::AssistantStreamClosed);
    assert!(matches!(
        live.transcript.messages.as_slice(),
        [ChatMessage::Reasoning { text, .. }, ChatMessage::Delivery(row)]
            if text == "first and last" && row.id == "r1"
    ));
}

#[test]
fn alarm_delivery_replaces_the_fixed_wake_live_in_either_order() {
    use orca_runtime::{runtime_host::RuntimeWake, schedules::delivery::DeliveryKind};
    let mut alarm = crate::test_support::delivery("a1", "Alarm due: check CI", None);
    alarm.kind = DeliveryKind::Alarm;
    let delivery = TuiEvent::Delivery(alarm.clone());
    let wake = TuiEvent::RuntimeTurnStarted {
        turn_id: "wake".into(),
        wake: Some(RuntimeWake::Alarm),
    };
    for events in [[delivery.clone(), wake.clone()], [wake, delivery.clone()]] {
        let mut live = state();
        for event in events {
            live.update(event);
        }
        assert!(
            matches!(live.transcript.messages.as_slice(), [ChatMessage::Delivery(d)] if d == &alarm)
        );
    }
    let mut live = state();
    live.push_message(ChatMessage::User("continue".into()));
    live.update(delivery);
    assert!(
        matches!(live.transcript.messages.as_slice(), [ChatMessage::User(_), ChatMessage::Delivery(d)] if d == &alarm)
    );
}
