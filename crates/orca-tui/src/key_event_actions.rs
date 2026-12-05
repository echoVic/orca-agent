use std::io;

use crossbeam_channel as mpsc;

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};

use orca_core::config::RunConfig;

use crate::approval_mode_actions::cycle_approval_mode;
use crate::composer_image_actions::{handle_image_paste_shortcut, handle_image_viewer_key};
use crate::composer_input_actions::composer_editor_shortcut_is_active;
use crate::global_actions::{GlobalShortcutFlow, handle_global_shortcut};
use crate::protocol::UserAction;
use crate::shortcuts::{GlobalShortcut, ShortcutAction, ShortcutContext, resolve_shortcut};
use crate::types::{AppState, AppStatus, BlockingLayer, PanelMode};
use crate::vim::VimState;

pub(crate) enum KeyEventFlow {
    Continue,
    Exit(i32),
    Unhandled,
}

pub(crate) fn can_cycle_approval_mode(state: &AppState) -> bool {
    matches!(state.blocking_layer(), None | Some(BlockingLayer::Recovery))
        && !state.transcript.search.open
        && matches!(
            state.status,
            AppStatus::Idle | AppStatus::Running | AppStatus::WaitingUserInput
        )
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum SearchKeyFlow {
    NotSearch,
    Handled,
}

pub(crate) fn handle_transcript_search_key(key: KeyEvent, state: &mut AppState) -> SearchKeyFlow {
    if !matches!(key.kind, KeyEventKind::Press | KeyEventKind::Repeat)
        || !state.transcript.search.open
    {
        return SearchKeyFlow::NotSearch;
    }

    match key.code {
        KeyCode::Esc => state.close_transcript_search(),
        KeyCode::Enter if key.modifiers.contains(KeyModifiers::SHIFT) => {
            state.search_previous();
        }
        KeyCode::Enter => state.search_next(),
        KeyCode::Char('g') if key.modifiers.contains(KeyModifiers::CONTROL) => {
            if key.modifiers.contains(KeyModifiers::SHIFT) {
                state.search_previous();
            } else {
                state.search_next();
            }
        }
        KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
            state.transcript.search.clear_query();
            state.refresh_transcript_search();
        }
        KeyCode::Backspace => {
            if state.transcript.search.backspace() {
                state.refresh_transcript_search();
            }
        }
        KeyCode::Left => state.transcript.search.move_left(),
        KeyCode::Right => state.transcript.search.move_right(),
        KeyCode::Home => state.transcript.search.move_home(),
        KeyCode::End => state.transcript.search.move_end(),
        KeyCode::Char(character)
            if !key
                .modifiers
                .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER) =>
        {
            state.transcript.search.insert_char(character);
            state.refresh_transcript_search();
        }
        _ => {}
    }
    SearchKeyFlow::Handled
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::{Event, KeyModifiers};
    use ratatui_textarea::TextArea;
    use std::sync::{Arc, Mutex};

    use crate::protocol::{TuiInteractionKey, TuiInteractionKind, TuiInteractionResponse};
    use crate::selection::{SelectionPos, TranscriptSelection};
    use crate::status_key_actions::handle_status_key;
    use crate::test_support::{last_notice, test_run_config};
    use crate::theme::Theme;
    use crate::transcript_state::ChatMessage;
    use crate::transcript_view::TranscriptRenderContext;
    use crate::ui::build_lines_for_messages;
    use orca_core::cancel::OperationIdAllocator;
    use orca_runtime::history::SessionTranscript;

    /// Drives a plain Esc through the real two-stage router: preflight
    /// first, then (only when preflight returns `Unhandled`) the status
    /// stage — exactly what `RendererInputRouter::route` does for a key
    /// event, minus the mouse/paste/resize handling this module's tests
    /// don't need. Used to pin the precedence table documented on
    /// `handle_key_event_preflight`.
    #[allow(clippy::too_many_arguments)]
    fn press_esc(
        state: &mut AppState,
        config: &mut RunConfig,
        action_tx: &mpsc::Sender<UserAction>,
        textarea: &mut TextArea,
        vim: &mut VimState,
        theme: &Theme,
    ) {
        let key = KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE);
        let flow = handle_key_event_preflight(
            key,
            state,
            config,
            action_tx,
            vim,
            !textarea.is_empty(),
            || Ok(()),
        )
        .unwrap();
        if !matches!(flow, KeyEventFlow::Unhandled) {
            return;
        }
        let shared_config = Arc::new(Mutex::new(config.clone()));
        let preloaded: Arc<Mutex<Option<SessionTranscript>>> = Arc::new(Mutex::new(None));
        handle_status_key(
            &Event::Key(key),
            &key,
            state,
            config,
            &shared_config,
            action_tx,
            &preloaded,
            textarea,
            vim,
            theme,
            None,
            || Ok(()),
        )
        .unwrap();
    }

    struct ChildKeys {
        state: AppState,
        actions: mpsc::Receiver<UserAction>,
        sender: mpsc::Sender<UserAction>,
        textarea: TextArea<'static>,
        vim: VimState,
    }

    impl ChildKeys {
        fn new() -> Self {
            let (sender, actions) = mpsc::unbounded();
            let mut state =
                AppState::new(sender.clone(), "test".into(), "mock".into(), "/tmp".into());
            state.update(crate::protocol::TuiEvent::ChildFocusChanged {
                task_id: Some("child".into()),
            });
            Self {
                state,
                actions,
                sender,
                textarea: TextArea::default(),
                vim: VimState::new(false),
            }
        }

        fn esc(&mut self) {
            press_esc(
                &mut self.state,
                &mut test_run_config(),
                &self.sender,
                &mut self.textarea,
                &mut self.vim,
                &Theme::named(orca_core::config::ThemeName::Dark),
            );
        }

        fn still_on_child(&self) {
            assert_eq!(self.state.conversation_target().task_id(), Some("child"));
            assert!(
                self.actions.is_empty(),
                "a dismissal must not also navigate or interrupt"
            );
        }

        fn expect_return(&mut self) {
            self.esc();
            assert!(matches!(
                self.actions.try_recv(),
                Ok(UserAction::ReturnToParentThread)
            ));
            assert!(self.actions.is_empty());
        }
    }

    #[track_caller]
    fn dismiss_child_layer(
        open: impl FnOnce(&mut AppState),
        closed: impl FnOnce(&AppState) -> bool,
    ) {
        let mut child = ChildKeys::new();
        open(&mut child.state);
        child.esc();
        assert!(closed(&child.state), "first Esc did not close the layer");
        child.still_on_child();
        child.expect_return();
    }

    #[test]
    fn focused_child_esc_closes_agents_before_returning() {
        dismiss_child_layer(
            |state| {
                state.enter_running();
                state.show_agents();
            },
            |state| {
                state.panel_mode == PanelMode::Conversation && state.status == AppStatus::Running
            },
        );
    }

    #[test]
    fn focused_child_esc_collapses_the_visible_dock_before_returning() {
        dismiss_child_layer(
            |state| {
                state.enter_running();
                state.toggle_tasks_dock();
                assert!(state.tasks_dock_visible());
            },
            |state| !state.tasks_dock_expanded && state.status == AppStatus::Running,
        );
    }

    #[test]
    fn focused_child_esc_dismisses_the_transcript_layers_one_at_a_time() {
        let mut child = ChildKeys::new();
        crate::surfaces::help::open(&mut child.state);
        child.state.viewport.selection =
            Some(TranscriptSelection::begin(SelectionPos { row: 0, col: 0 }));
        child.state.open_transcript_search();
        assert!(child.state.transcript.search.open);
        child.esc();
        assert!(child.state.transcript.search.open && child.state.command_surface.is_none());
        child.still_on_child();
        child.esc();
        assert!(!child.state.transcript.search.open && child.state.viewport.selection.is_some());
        child.still_on_child();
        child.esc();
        assert!(child.state.viewport.selection.is_none());
        child.still_on_child();
        child.expect_return();

        let mut child = ChildKeys::new();
        child.state.show_agents();
        child
            .state
            .begin_task_transcript_request(crate::protocol::TaskTranscriptRequest {
                task_id: "child".into(),
                expected_revision: 4,
            });
        child.esc();
        assert!(
            child.state.task_transcript().is_none() && child.state.panel_mode == PanelMode::Agents
        );
        child.still_on_child();
        child.esc();
        assert_eq!(child.state.panel_mode, PanelMode::Conversation);
        child.still_on_child();
        child.expect_return();
    }

    #[test]
    fn focused_child_esc_closes_workspace_and_settings_layers() {
        use crate::types::{FullAccessConfirmation, PlanApprovalDialog, RewindState};
        dismiss_child_layer(
            crate::surfaces::goals_workflows::open_workflows_for_test,
            |state| state.command_surface.is_none(),
        );
        dismiss_child_layer(
            |state| {
                state.full_access_confirmation = Some(FullAccessConfirmation {
                    reply_id: None,
                    selected: 1,
                    model: None,
                    reasoning_effort: None,
                })
            },
            |state| state.full_access_confirmation.is_none(),
        );
        dismiss_child_layer(
            |state| crate::surfaces::mcp::open(state, None, vec![]),
            |state| state.command_surface.is_none(),
        );
        dismiss_child_layer(
            |state| {
                state.plan_approval_dialog = Some(PlanApprovalDialog {
                    plan: "a plan".into(),
                    selected: 0,
                })
            },
            |state| state.plan_approval_dialog.is_none(),
        );
        dismiss_child_layer(
            |state| state.recovery_prompt_visible = true,
            |state| !state.recovery_prompt_visible,
        );
        dismiss_child_layer(
            |state| state.rewind = Some(RewindState::new(None)),
            |state| state.rewind.is_none(),
        );
    }

    #[test]
    fn focused_child_esc_dismisses_composer_popups_but_keeps_the_draft_and_vim_mode() {
        dismiss_child_layer(
            |state| {
                state.slash_menu = Some(crate::types::SlashMenu {
                    items: Vec::new(),
                    selected: 0,
                })
            },
            |state| state.slash_menu.is_none(),
        );
        for status in [
            AppStatus::Idle,
            AppStatus::Running,
            AppStatus::WaitingUserInput,
        ] {
            dismiss_child_layer(
                |state| {
                    state.status = status;
                    state.mention.phase = Some(orca_file_search::SearchPhase::Scanning);
                },
                |state| state.mention.phase.is_none(),
            );
            dismiss_child_layer(
                |state| {
                    state.status = status;
                    state.mention.candidates =
                        vec![orca_runtime::mentions::MentionCandidate::from_file_match(
                            &orca_file_search::SearchMatch {
                                root: "/workspace".into(),
                                path: "note.txt".into(),
                                kind: orca_file_search::MatchKind::File,
                                score: 1,
                                indices: vec![0],
                            },
                        )];
                },
                |state| state.mention.candidates.is_empty(),
            );
        }
        for mode in [crate::vim::VimMode::Insert, crate::vim::VimMode::Normal] {
            let mut child = ChildKeys::new();
            child.vim = VimState::new(true);
            child.vim.mode = mode;
            child.textarea.insert_str("keep this draft");
            child.vim.seed_pending_count_for_test();
            child.expect_return();
            assert!(!child.vim.has_pending_command_for_test());
            assert_eq!(child.vim.mode, mode);
            assert_eq!(child.textarea.lines(), ["keep this draft"]);
        }
    }

    #[test]
    fn focused_child_esc_closes_the_image_viewer() {
        use image::ImageEncoder as _;
        dismiss_child_layer(
            |state| {
                let mut png = Vec::new();
                image::codecs::png::PngEncoder::new(&mut png)
                    .write_image(&[0, 0, 0, 255], 1, 1, image::ExtendedColorType::Rgba8)
                    .unwrap();
                state.image_viewer = Some(
                    crate::image_preview::ImageViewerState::open(
                        crate::composer_images::TuiImage {
                            label: "pixel".into(),
                            media_type: "image/png".into(),
                            encoded: Some(png.into()),
                            width: 1,
                            height: 1,
                            source_name: None,
                        },
                    )
                    .unwrap(),
                );
            },
            |state| state.image_viewer.is_none(),
        );
    }

    #[test]
    fn focused_child_esc_responds_to_the_questionnaire_before_returning() {
        let mut child = ChildKeys::new();
        child.state.status = AppStatus::WaitingUserInput;
        child.state.interaction.pending_input = Some(crate::protocol::PendingTuiInput::UserInput(
            TuiInteractionKey::new(
                OperationIdAllocator::new().allocate(),
                "ask",
                TuiInteractionKind::UserInput,
            ),
        ));
        child.state.user_input_dialog = Some(
            crate::user_input_dialog::UserInputDialog::from_legacy("Which?", vec!["One".into()]),
        );
        child.esc();
        assert!(child.state.user_input_dialog.is_none());
        assert!(matches!(
            child.actions.try_recv(),
            Ok(UserAction::RespondToInteraction {
                response: TuiInteractionResponse::UserQuestionnaire(
                    crate::protocol::TuiUserInputResponse::Cancelled
                ),
                ..
            })
        ));
        child.still_on_child();
        child.expect_return();
    }

    #[test]
    fn focused_child_esc_denies_approval_then_returns_without_interrupting() {
        let mut child = ChildKeys::new();
        child
            .state
            .update(crate::protocol::TuiEvent::ApprovalNeeded {
                key: TuiInteractionKey::new(
                    OperationIdAllocator::new().allocate(),
                    "approval",
                    TuiInteractionKind::Approval,
                ),
                tool: "read".into(),
                target: None,
                preview: None,
            });
        child.esc();
        assert!(matches!(
            child.actions.try_recv(),
            Ok(UserAction::RespondToInteraction {
                response: TuiInteractionResponse::Approval(false),
                ..
            })
        ));
        child.still_on_child();
        child.expect_return();
    }

    fn state_with_search_matches() -> AppState {
        let (tx, _rx) = mpsc::unbounded();
        let mut state = AppState::new(
            tx,
            "test".to_string(),
            "mock".to_string(),
            "/tmp".to_string(),
        );
        state.push_message(ChatMessage::System {
            text: "alpha one".to_string(),
            expanded: false,
        });
        state.push_message(ChatMessage::System {
            text: "alpha two".to_string(),
            expanded: false,
        });
        let theme = Theme::named(orca_core::config::ThemeName::Dark);
        let messages = &state.transcript.messages;
        let revisions = &state.transcript.message_revisions;
        state.transcript.render_cache.prepare(
            messages,
            revisions,
            TranscriptRenderContext::new(&theme, 40, 0, false),
            |_, message, theme, width, tick, force_expand| {
                build_lines_for_messages(
                    std::slice::from_ref(message),
                    theme,
                    width,
                    tick,
                    force_expand,
                )
            },
        );
        state.open_transcript_search();
        state.replace_transcript_search_query("alpha");
        state.refresh_transcript_search();
        state
    }

    #[test]
    fn active_search_keys_edit_close_and_navigate_without_fallthrough() {
        let mut state = state_with_search_matches();
        assert_eq!(
            handle_transcript_search_key(
                KeyEvent::new(KeyCode::Char('z'), KeyModifiers::NONE),
                &mut state,
            ),
            SearchKeyFlow::Handled
        );
        assert_eq!(state.transcript.search.query(), "alphaz");
        handle_transcript_search_key(KeyEvent::new(KeyCode::Left, KeyModifiers::NONE), &mut state);
        handle_transcript_search_key(
            KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE),
            &mut state,
        );
        assert_eq!(state.transcript.search.query(), "alphz");
        handle_transcript_search_key(
            KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL),
            &mut state,
        );
        assert_eq!(state.transcript.search.query(), "");

        state.replace_transcript_search_query("alpha");
        state.refresh_transcript_search();
        let first = state.transcript.search.active_ordinal();
        handle_transcript_search_key(
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            &mut state,
        );
        assert_ne!(state.transcript.search.active_ordinal(), first);
        handle_transcript_search_key(
            KeyEvent::new(KeyCode::Enter, KeyModifiers::SHIFT),
            &mut state,
        );
        assert_eq!(state.transcript.search.active_ordinal(), first);
        handle_transcript_search_key(
            KeyEvent::new(KeyCode::Char('g'), KeyModifiers::CONTROL),
            &mut state,
        );
        assert_ne!(state.transcript.search.active_ordinal(), first);
        handle_transcript_search_key(
            KeyEvent::new(
                KeyCode::Char('g'),
                KeyModifiers::CONTROL | KeyModifiers::SHIFT,
            ),
            &mut state,
        );
        assert_eq!(state.transcript.search.active_ordinal(), first);

        handle_transcript_search_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), &mut state);
        assert!(!state.transcript.search.open);
    }

    #[test]
    fn search_ctrl_g_precedes_running_interrupt_and_ctrl_c_stays_global() {
        let (action_tx, action_rx) = mpsc::unbounded();
        let mut state = state_with_search_matches();
        state.enter_running();
        let config = test_run_config();
        let mut vim = crate::vim::VimState::new(false);

        let ctrl_g = KeyEvent::new(KeyCode::Char('g'), KeyModifiers::CONTROL);
        assert!(matches!(
            handle_key_event_preflight(
                ctrl_g,
                &mut state,
                &config,
                &action_tx,
                &mut vim,
                false,
                || Ok(()),
            )
            .unwrap(),
            KeyEventFlow::Continue
        ));
        assert!(action_rx.try_recv().is_err());

        let ctrl_c = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL);
        handle_key_event_preflight(
            ctrl_c,
            &mut state,
            &config,
            &action_tx,
            &mut vim,
            false,
            || Ok(()),
        )
        .unwrap();
        assert!(matches!(action_rx.try_recv(), Ok(UserAction::Interrupt)));
    }

    #[test]
    fn global_and_search_preflight_clear_only_pending_vim_command_state() {
        let (action_tx, _action_rx) = mpsc::unbounded();
        let mut state = state_with_search_matches();
        let config = test_run_config();
        let mut vim = crate::vim::VimState::new(true);
        vim.seed_pending_count_for_test();
        vim.set_named_register_for_test(0, "saved");
        vim.set_repeat_for_test();

        handle_key_event_preflight(
            KeyEvent::new(KeyCode::Char('g'), KeyModifiers::CONTROL),
            &mut state,
            &config,
            &action_tx,
            &mut vim,
            false,
            || Ok(()),
        )
        .unwrap();

        assert!(!vim.has_pending_command_for_test());
        assert_eq!(vim.named_register_for_test(0), Some(("saved", false)));
        assert!(vim.has_repeat_for_test());
    }

    #[test]
    fn full_access_confirmation_owns_cancel_before_running_interrupt() {
        let (action_tx, action_rx) = mpsc::unbounded();
        let mut state = state_with_search_matches();
        state.close_transcript_search();
        state.enter_running();
        state.full_access_confirmation = Some(crate::types::FullAccessConfirmation {
            reply_id: None,
            selected: 1,
            model: None,
            reasoning_effort: None,
        });
        let config = test_run_config();
        let mut vim = crate::vim::VimState::new(false);

        let flow = handle_key_event_preflight(
            KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
            &mut state,
            &config,
            &action_tx,
            &mut vim,
            false,
            || Ok(()),
        )
        .unwrap();

        assert!(matches!(flow, KeyEventFlow::Unhandled));
        assert!(state.full_access_confirmation.is_some());
        assert!(action_rx.try_recv().is_err());
    }

    #[test]
    fn draft_editor_shortcuts_precede_conflicting_global_actions() {
        let (action_tx, _action_rx) = mpsc::unbounded();
        let mut state = state_with_search_matches();
        state.close_transcript_search();
        let config = test_run_config();
        let mut vim = crate::vim::VimState::new(false);
        let ctrl_f = KeyEvent::new(KeyCode::Char('f'), KeyModifiers::CONTROL);

        let draft_flow = handle_key_event_preflight(
            ctrl_f,
            &mut state,
            &config,
            &action_tx,
            &mut vim,
            true,
            || Ok(()),
        )
        .unwrap();
        assert!(matches!(draft_flow, KeyEventFlow::Unhandled));
        assert!(!state.transcript.search.open);

        let empty_flow = handle_key_event_preflight(
            ctrl_f,
            &mut state,
            &config,
            &action_tx,
            &mut vim,
            false,
            || Ok(()),
        )
        .unwrap();
        assert!(matches!(empty_flow, KeyEventFlow::Continue));
        assert!(state.transcript.search.open);
    }

    #[test]
    fn release_and_unknown_search_keys_do_not_mutate_query() {
        let mut state = state_with_search_matches();
        let before = state.transcript.search.query().to_string();
        let release = KeyEvent {
            kind: KeyEventKind::Release,
            ..KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE)
        };
        assert_eq!(
            handle_transcript_search_key(release, &mut state),
            SearchKeyFlow::NotSearch
        );
        assert_eq!(
            handle_transcript_search_key(
                KeyEvent::new(KeyCode::F(12), KeyModifiers::NONE),
                &mut state,
            ),
            SearchKeyFlow::Handled
        );
        assert_eq!(state.transcript.search.query(), before);
    }

    #[test]
    fn escape_closes_the_agent_workspace_before_idle_input_handling() {
        let (action_tx, action_rx) = mpsc::unbounded();
        let mut state = state_with_search_matches();
        state.close_transcript_search();
        state.show_agents();
        let config = test_run_config();
        let mut vim = crate::vim::VimState::new(false);

        let flow = handle_key_event_preflight(
            KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
            &mut state,
            &config,
            &action_tx,
            &mut vim,
            false,
            || Ok(()),
        )
        .unwrap();

        assert!(matches!(flow, KeyEventFlow::Continue));
        assert_eq!(state.panel_mode, PanelMode::Conversation);
        assert!(action_rx.try_recv().is_err());
    }

    #[test]
    fn esc_collapses_the_dock_before_anything_else_handles_it() {
        let (action_tx, action_rx) = mpsc::unbounded();
        let mut state = state_with_search_matches();
        state.close_transcript_search();
        // The dock can be expanded while the full Agents panel is also open
        // (activity_lines renders it under both PanelMode::Conversation and
        // PanelMode::Agents). Esc must collapse the dock first and leave the
        // panel open, proving the dock's priority over the panel-close arm.
        state.show_agents();
        state.tasks_dock_expanded = true;
        let config = test_run_config();
        let mut vim = crate::vim::VimState::new(false);

        let flow = handle_key_event_preflight(
            KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
            &mut state,
            &config,
            &action_tx,
            &mut vim,
            false,
            || Ok(()),
        )
        .unwrap();

        assert!(matches!(flow, KeyEventFlow::Continue));
        assert!(!state.tasks_dock_expanded, "the dock collapses first");
        assert_eq!(
            state.panel_mode,
            PanelMode::Agents,
            "the panel stays open for a second Esc"
        );
        assert!(action_rx.try_recv().is_err());
    }

    #[test]
    fn esc_closes_workflows_before_the_dock() {
        let (action_tx, action_rx) = mpsc::unbounded();
        let mut state = state_with_search_matches();
        state.close_transcript_search();
        state.toggle_tasks_dock();
        crate::surfaces::goals_workflows::open_workflows_for_test(&mut state);
        crate::command_surface_actions::handle_command_surface_key(
            &mut state,
            KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
            &action_tx,
        );
        assert!(state.command_surface.is_none());
        assert!(state.tasks_dock_expanded);
        assert!(action_rx.try_recv().is_err());
    }

    #[test]
    fn esc_collapses_a_visible_dock_under_plain_conversation() {
        let (action_tx, action_rx) = mpsc::unbounded();
        let mut state = state_with_search_matches();
        state.close_transcript_search();
        state.toggle_tasks_dock();
        assert_eq!(state.panel_mode, PanelMode::Conversation);
        let config = test_run_config();
        let mut vim = crate::vim::VimState::new(false);

        let flow = handle_key_event_preflight(
            KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
            &mut state,
            &config,
            &action_tx,
            &mut vim,
            false,
            || Ok(()),
        )
        .unwrap();

        assert!(matches!(flow, KeyEventFlow::Continue));
        assert!(!state.tasks_dock_expanded);
        assert_eq!(state.panel_mode, PanelMode::Conversation);
        assert!(action_rx.try_recv().is_err());
    }

    #[test]
    fn escape_returns_from_agent_transcript_before_closing_workspace() {
        let (action_tx, action_rx) = mpsc::unbounded();
        let mut state = state_with_search_matches();
        state.close_transcript_search();
        state.show_agents();
        let request = crate::protocol::TaskTranscriptRequest {
            task_id: "child".to_string(),
            expected_revision: 4,
        };
        state.begin_task_transcript_request(request.clone());
        state.update(crate::protocol::TuiEvent::TaskTranscriptResult {
            request: request.clone(),
            result: crate::protocol::TaskTranscriptResult::unavailable("checkpoint is not ready"),
        });
        let config = test_run_config();
        let mut vim = crate::vim::VimState::new(false);

        let first = handle_key_event_preflight(
            KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
            &mut state,
            &config,
            &action_tx,
            &mut vim,
            false,
            || Ok(()),
        )
        .unwrap();

        assert!(matches!(first, KeyEventFlow::Continue));
        assert_eq!(state.panel_mode, PanelMode::Agents);
        assert!(state.task_transcript().is_none());

        state.update(crate::protocol::TuiEvent::TaskTranscriptResult {
            request,
            result: crate::protocol::TaskTranscriptResult::unavailable("late checkpoint"),
        });
        assert!(
            state.task_transcript().is_none(),
            "closing the transcript must revoke ownership of late replies"
        );

        let second = handle_key_event_preflight(
            KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
            &mut state,
            &config,
            &action_tx,
            &mut vim,
            false,
            || Ok(()),
        )
        .unwrap();
        assert!(matches!(second, KeyEventFlow::Continue));
        assert_eq!(state.panel_mode, PanelMode::Conversation);
        assert!(action_rx.try_recv().is_err());
    }

    fn background_task(
        id: &str,
        task_type: orca_core::task_types::TaskType,
        status: orca_core::task_types::TaskStatus,
    ) -> orca_core::task_types::BackgroundTaskSummary {
        orca_core::task_types::BackgroundTaskSummary {
            id: id.to_string(),
            parent_task_id: None,
            task_type,
            status,
            is_backgrounded: true,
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
            pending_tool_call: (status == orca_core::task_types::TaskStatus::ApprovalRequired)
                .then(|| orca_core::task_types::PendingToolCallSummary {
                    id: format!("{id}-call"),
                    name: "edit".to_string(),
                    action: orca_core::approval_types::ActionKind::Write,
                    target: Some("README.md".to_string()),
                    arguments: "{\"path\":\"README.md\"}".to_string(),
                }),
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
            last_activity_at_ms: Some(2),
            continuation: None,
            result: None,
            error: None,
            retry_count: 0,
            output_truncated: false,
            publication_revision: Some(3),
        }
    }

    fn press(
        key: KeyEvent,
        state: &mut AppState,
        action_tx: &mpsc::Sender<UserAction>,
        composer_has_text: bool,
    ) -> KeyEventFlow {
        let config = test_run_config();
        let mut vim = crate::vim::VimState::new(false);
        handle_key_event_preflight(
            key,
            state,
            &config,
            action_tx,
            &mut vim,
            composer_has_text,
            || Ok(()),
        )
        .unwrap()
    }

    fn conversation_with_running_agent(width: u16, console_open: bool) -> AppState {
        use orca_core::task_types::{TaskStatus, TaskType};

        let mut state = state_with_search_matches();
        state.close_transcript_search();
        state.viewport.frame_area = Some(ratatui::layout::Rect::new(0, 0, width, 30));
        state.console = console_open.then(crate::console::ConsoleState::default);
        state.replace_workflow_tasks_for_test(vec![background_task(
            "child",
            TaskType::Subagent,
            TaskStatus::Running,
        )]);
        state
    }

    #[test]
    fn console_dock_shift_down_falls_through_in_both_layouts() {
        let (action_tx, _) = mpsc::unbounded();
        let outcomes = [120, 160].map(|width| {
            let mut state = conversation_with_running_agent(width, true);
            let flow = press(
                KeyEvent::new(KeyCode::Down, KeyModifiers::SHIFT),
                &mut state,
                &action_tx,
                false,
            );
            (
                matches!(flow, KeyEventFlow::Unhandled),
                state.agent_dock_selected_task_id,
            )
        });
        assert_eq!(outcomes, [(true, None), (true, None)]);
    }

    #[test]
    fn console_dock_enter_falls_through_in_both_layouts() {
        let outcomes = [120, 160].map(|width| {
            let (action_tx, action_rx) = mpsc::unbounded();
            let mut state = conversation_with_running_agent(width, true);
            // An agent was selected before the console opened.
            state.agent_dock_selected_task_id = Some("child".to_string());
            let flow = press(
                KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
                &mut state,
                &action_tx,
                false,
            );
            (
                matches!(flow, KeyEventFlow::Unhandled),
                action_rx.try_recv().ok(),
            )
        });
        assert!(
            outcomes
                .iter()
                .all(|(unhandled, action)| *unhandled && action.is_none()),
            "empty Enter must fall through and open no task: {outcomes:?}"
        );
    }

    #[test]
    fn dock_shortcuts_select_and_open_an_agent_with_the_console_closed() {
        let (action_tx, action_rx) = mpsc::unbounded();
        let mut state = conversation_with_running_agent(160, false);
        let flow = press(
            KeyEvent::new(KeyCode::Down, KeyModifiers::SHIFT),
            &mut state,
            &action_tx,
            false,
        );
        assert!(matches!(flow, KeyEventFlow::Continue));
        assert_eq!(state.agent_dock_selected_task_id.as_deref(), Some("child"));

        let flow = press(
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            &mut state,
            &action_tx,
            false,
        );
        assert!(matches!(flow, KeyEventFlow::Continue));
        assert!(matches!(
            action_rx.try_recv(),
            Ok(UserAction::ReadTaskTranscript(request)) if request.task_id == "child"
        ));
    }

    #[test]
    fn enter_opens_a_backgrounded_sessions_pending_approval() {
        use orca_core::task_types::{TaskStatus, TaskType};
        let (action_tx, action_rx) = mpsc::unbounded();
        let mut state = state_with_search_matches();
        state.close_transcript_search();
        // Another task comes first, so the approval is not simply the
        // workflow panel's current selection.
        state.replace_workflow_tasks_for_test(vec![
            background_task("shell", TaskType::Shell, TaskStatus::Running),
            background_task(
                "deploy",
                TaskType::MainSession,
                TaskStatus::ApprovalRequired,
            ),
        ]);

        let flow = press(
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            &mut state,
            &action_tx,
            false,
        );

        assert!(matches!(flow, KeyEventFlow::Continue));
        assert_eq!(state.status, AppStatus::WaitingApproval);
        let dialog = state.approval_dialog.as_ref().expect("approval dialog");
        assert_eq!(dialog.background_task_id.as_deref(), Some("deploy"));
        assert_eq!(dialog.tool, "edit");
        assert!(action_rx.try_recv().is_err());
    }

    #[test]
    fn enter_with_a_typed_message_sends_it_instead_of_opening_the_dock() {
        use orca_core::task_types::{TaskStatus, TaskType};
        let (action_tx, _action_rx) = mpsc::unbounded();
        let mut state = state_with_search_matches();
        state.close_transcript_search();
        let mut child = background_task("child", TaskType::Subagent, TaskStatus::Running);
        child.publication_revision = Some(7);
        state.replace_workflow_tasks_for_test(vec![
            child,
            background_task(
                "deploy",
                TaskType::MainSession,
                TaskStatus::ApprovalRequired,
            ),
        ]);
        // A click on the agent left it selected in the dock.
        state.agent_dock_selected_task_id = Some("child".to_string());

        let flow = press(
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            &mut state,
            &action_tx,
            true,
        );

        assert!(matches!(flow, KeyEventFlow::Unhandled));
        assert!(state.approval_dialog.is_none());
        assert_eq!(state.panel_mode, PanelMode::Conversation);
    }

    #[test]
    fn dock_navigation_opens_typed_child_transcript_and_escape_returns_to_agent_list() {
        let (action_tx, action_rx) = mpsc::unbounded();
        let mut state = state_with_search_matches();
        state.close_transcript_search();
        state.replace_workflow_tasks_for_test(vec![orca_core::task_types::BackgroundTaskSummary {
            id: "child".to_string(),
            parent_task_id: None,
            task_type: orca_core::task_types::TaskType::Subagent,
            status: orca_core::task_types::TaskStatus::Running,
            is_backgrounded: true,
            lifetime: orca_core::task_types::TaskLifetime::Task,
            description: "inspect".to_string(),
            created_at_ms: 1,
            sequence: 0,
            started_at_ms: Some(1),
            completed_at_ms: None,
            command: None,
            agent_type: Some("general".to_string()),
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
            subagent_current_activity: Some("read: src/lib.rs".to_string()),
            subagent_activity_history: Vec::new(),
            subagent_child_thread_id: None,
            subagent_batch_id: None,
            subagent_batch_size: None,
            subagent_turn: Some(1),
            last_activity_at_ms: Some(2),
            continuation: None,
            result: None,
            error: None,
            retry_count: 0,
            output_truncated: false,
            publication_revision: Some(7),
        }]);
        let config = test_run_config();
        let mut vim = crate::vim::VimState::new(false);

        handle_key_event_preflight(
            KeyEvent::new(KeyCode::Down, KeyModifiers::SHIFT),
            &mut state,
            &config,
            &action_tx,
            &mut vim,
            false,
            || Ok(()),
        )
        .unwrap();
        handle_key_event_preflight(
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            &mut state,
            &config,
            &action_tx,
            &mut vim,
            false,
            || Ok(()),
        )
        .unwrap();
        assert!(matches!(
            action_rx.try_recv(),
            Ok(UserAction::ReadTaskTranscript(crate::protocol::TaskTranscriptRequest {
                task_id,
                expected_revision: 7,
            })) if task_id == "child"
        ));
        assert_eq!(state.panel_mode, PanelMode::Agents);
        assert_eq!(
            state
                .task_transcript()
                .map(|view| view.request.task_id.as_str()),
            Some("child")
        );

        handle_key_event_preflight(
            KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
            &mut state,
            &config,
            &action_tx,
            &mut vim,
            false,
            || Ok(()),
        )
        .unwrap();
        assert_eq!(state.panel_mode, PanelMode::Agents);
        assert!(state.task_transcript().is_none());
        assert!(action_rx.try_recv().is_err());
    }

    #[test]
    fn dock_enter_focuses_a_bound_live_child_without_opening_a_checkpoint() {
        let (action_tx, action_rx) = mpsc::unbounded();
        let mut state = state_with_search_matches();
        state.close_transcript_search();
        state.replace_workflow_tasks_for_test(vec![orca_core::task_types::BackgroundTaskSummary {
            id: "child".to_string(),
            parent_task_id: None,
            task_type: orca_core::task_types::TaskType::Subagent,
            status: orca_core::task_types::TaskStatus::Running,
            is_backgrounded: true,
            lifetime: orca_core::task_types::TaskLifetime::Task,
            description: "inspect".to_string(),
            created_at_ms: 1,
            sequence: 0,
            started_at_ms: Some(1),
            completed_at_ms: None,
            command: None,
            agent_type: Some("general".to_string()),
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
            subagent_current_activity: Some("read: src/lib.rs".to_string()),
            subagent_activity_history: Vec::new(),
            subagent_child_thread_id: Some("child-thread".to_string()),
            subagent_batch_id: Some("batch".to_string()),
            subagent_batch_size: Some(1),
            subagent_turn: Some(1),
            last_activity_at_ms: Some(2),
            continuation: None,
            result: None,
            error: None,
            retry_count: 0,
            output_truncated: false,
            publication_revision: Some(9),
        }]);
        let config = test_run_config();
        let mut vim = crate::vim::VimState::new(false);

        handle_key_event_preflight(
            KeyEvent::new(KeyCode::Down, KeyModifiers::SHIFT),
            &mut state,
            &config,
            &action_tx,
            &mut vim,
            false,
            || Ok(()),
        )
        .unwrap();
        handle_key_event_preflight(
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            &mut state,
            &config,
            &action_tx,
            &mut vim,
            false,
            || Ok(()),
        )
        .unwrap();

        assert!(matches!(
            action_rx.try_recv(),
            Ok(UserAction::FocusChildThread {
                task_id,
                expected_revision: 9,
            }) if task_id == "child"
        ));
        assert!(state.task_transcript().is_none());
    }

    #[test]
    fn escape_from_live_child_emits_return_and_clears_focus_after_ack() {
        let (action_tx, action_rx) = mpsc::unbounded();
        let mut state = state_with_search_matches();
        state.close_transcript_search();
        state.update(crate::protocol::TuiEvent::ChildFocusChanged {
            task_id: Some("child".to_string()),
        });
        let config = test_run_config();
        let mut vim = crate::vim::VimState::new(false);

        handle_key_event_preflight(
            KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
            &mut state,
            &config,
            &action_tx,
            &mut vim,
            false,
            || Ok(()),
        )
        .unwrap();
        assert!(matches!(
            action_rx.try_recv(),
            Ok(UserAction::ReturnToParentThread)
        ));

        state.update(crate::protocol::TuiEvent::ChildFocusChanged { task_id: None });
        assert_eq!(
            state.conversation_target(),
            &orca_core::conversation::ConversationTarget::Main
        );
    }

    /// Carried finding: a tool/permission approval reaching a *focused*
    /// child (the child's own turn asked for one while the user is watching
    /// it — reachable via `HostedChildFocus`'s `child_interaction_capabilities`,
    /// which registers `ToolApproval`/`PermissionRequest` interactions on the
    /// active child attachment; see `hosted_child.rs`) used to be shadowed:
    /// the focused-child branch above claimed Esc before `handle_status_key`
    /// ever saw `AppStatus::WaitingApproval`, so denying was impossible
    /// without first losing the child focus. The approval is what is on
    /// screen asking for a decision, so it must win.
    #[test]
    fn esc_prefers_a_pending_approval_over_returning_to_a_focused_parent() {
        let (action_tx, action_rx) = mpsc::unbounded();
        let mut state = AppState::new(
            action_tx.clone(),
            "test".to_string(),
            "mock".to_string(),
            "/tmp".to_string(),
        );
        state.update(crate::protocol::TuiEvent::ChildFocusChanged {
            task_id: Some("child".to_string()),
        });
        state.update(crate::protocol::TuiEvent::ApprovalNeeded {
            key: TuiInteractionKey::new(
                OperationIdAllocator::new().allocate(),
                "req-1",
                TuiInteractionKind::Approval,
            ),
            tool: "bash".to_string(),
            target: None,
            preview: None,
        });
        assert!(
            state.conversation_target().task_id().is_some(),
            "test setup: still focused on the child"
        );
        assert_eq!(
            state.status,
            AppStatus::WaitingApproval,
            "test setup: an approval is pending"
        );
        let mut config = test_run_config();
        let theme = Theme::named(orca_core::config::ThemeName::Dark);
        let mut vim = VimState::new(false);
        let mut textarea = TextArea::default();

        press_esc(
            &mut state,
            &mut config,
            &action_tx,
            &mut textarea,
            &mut vim,
            &theme,
        );

        assert!(
            matches!(
                action_rx.try_recv(),
                Ok(UserAction::RespondToInteraction {
                    response: TuiInteractionResponse::Approval(false),
                    ..
                })
            ),
            "the on-screen approval wins and Esc denies it"
        );
        assert!(
            action_rx.try_recv().is_err(),
            "ReturnToParentThread must not also fire"
        );
        assert_eq!(
            state.conversation_target().task_id(),
            Some("child"),
            "denying the approval does not itself navigate away"
        );
    }

    // The remaining table rows not already pinned elsewhere in this module
    // (the tasks dock, a task-transcript checkpoint, and the Workflows/
    // Agents panel close all have dedicated coverage above). Each case here
    // sets up its row's trigger plus the next lower-priority trigger and
    // asserts only the higher one fired.

    #[test]
    fn esc_precedence_help_overlay_closes_before_it_can_clear_a_selection() {
        let (action_tx, action_rx) = mpsc::unbounded();
        let mut state = AppState::new(
            action_tx.clone(),
            "test".to_string(),
            "mock".to_string(),
            "/tmp".to_string(),
        );
        crate::surfaces::help::open(&mut state);
        state.viewport.selection =
            Some(TranscriptSelection::begin(SelectionPos { row: 0, col: 0 }));
        let mut config = test_run_config();
        let theme = Theme::named(orca_core::config::ThemeName::Dark);
        let mut vim = VimState::new(false);
        let mut textarea = TextArea::default();

        press_esc(
            &mut state,
            &mut config,
            &action_tx,
            &mut textarea,
            &mut vim,
            &theme,
        );

        assert!(state.command_surface.is_none(), "the Help surface closes");
        assert!(
            state.viewport.selection.is_some(),
            "the selection underneath is untouched by this Esc"
        );
        assert!(action_rx.try_recv().is_err());
    }

    #[test]
    fn help_closes_before_transcript_search_and_search_closes_afterward() {
        let (action_tx, _action_rx) = mpsc::unbounded();
        let mut state = state_with_search_matches();
        crate::surfaces::help::open(&mut state);
        let mut config = test_run_config();
        let theme = Theme::named(orca_core::config::ThemeName::Dark);
        let mut vim = VimState::new(false);
        let mut textarea = TextArea::default();

        press_esc(
            &mut state,
            &mut config,
            &action_tx,
            &mut textarea,
            &mut vim,
            &theme,
        );
        assert!(state.command_surface.is_none());
        assert!(state.transcript.search.open);

        press_esc(
            &mut state,
            &mut config,
            &action_tx,
            &mut textarea,
            &mut vim,
            &theme,
        );
        assert!(!state.transcript.search.open);
    }

    #[test]
    fn esc_precedence_selection_clears_before_it_can_backtrack() {
        let (action_tx, action_rx) = mpsc::unbounded();
        let mut state = AppState::new(
            action_tx.clone(),
            "test".to_string(),
            "mock".to_string(),
            "/tmp".to_string(),
        );
        state.status = AppStatus::Idle;
        state.viewport.selection =
            Some(TranscriptSelection::begin(SelectionPos { row: 0, col: 0 }));
        let mut config = test_run_config();
        let theme = Theme::named(orca_core::config::ThemeName::Dark);
        let mut vim = VimState::new(false);
        let mut textarea = TextArea::default();

        press_esc(
            &mut state,
            &mut config,
            &action_tx,
            &mut textarea,
            &mut vim,
            &theme,
        );

        assert!(state.viewport.selection.is_none(), "the selection clears");
        assert!(
            action_rx.try_recv().is_err(),
            "Idle's empty-composer backtrack must not also fire"
        );
    }

    #[test]
    fn esc_precedence_denies_a_pending_approval() {
        let (action_tx, action_rx) = mpsc::unbounded();
        let mut state = AppState::new(
            action_tx.clone(),
            "test".to_string(),
            "mock".to_string(),
            "/tmp".to_string(),
        );
        state.update(crate::protocol::TuiEvent::ApprovalNeeded {
            key: TuiInteractionKey::new(
                OperationIdAllocator::new().allocate(),
                "req-1",
                TuiInteractionKind::Approval,
            ),
            tool: "bash".to_string(),
            target: None,
            preview: None,
        });
        assert_eq!(state.status, AppStatus::WaitingApproval, "test setup");
        let mut config = test_run_config();
        let theme = Theme::named(orca_core::config::ThemeName::Dark);
        let mut vim = VimState::new(false);
        let mut textarea = TextArea::default();

        press_esc(
            &mut state,
            &mut config,
            &action_tx,
            &mut textarea,
            &mut vim,
            &theme,
        );

        assert!(
            matches!(
                action_rx.try_recv(),
                Ok(UserAction::RespondToInteraction {
                    response: TuiInteractionResponse::Approval(false),
                    ..
                })
            ),
            "Esc denies the pending approval"
        );
        assert!(state.approval_dialog.is_none());
    }

    #[test]
    fn esc_precedence_interrupts_a_running_turn() {
        let (action_tx, action_rx) = mpsc::unbounded();
        let mut state = AppState::new(
            action_tx.clone(),
            "test".to_string(),
            "mock".to_string(),
            "/tmp".to_string(),
        );
        state.status = AppStatus::Running;
        let mut config = test_run_config();
        let theme = Theme::named(orca_core::config::ThemeName::Dark);
        let mut vim = VimState::new(false);
        let mut textarea = TextArea::default();

        press_esc(
            &mut state,
            &mut config,
            &action_tx,
            &mut textarea,
            &mut vim,
            &theme,
        );

        assert!(matches!(action_rx.try_recv(), Ok(UserAction::Interrupt)));
    }

    #[test]
    fn esc_precedence_clears_a_non_empty_composer_through_the_full_router() {
        let (action_tx, action_rx) = mpsc::unbounded();
        let mut state = AppState::new(
            action_tx.clone(),
            "test".to_string(),
            "mock".to_string(),
            "/tmp".to_string(),
        );
        state.status = AppStatus::Idle;
        let mut config = test_run_config();
        let theme = Theme::named(orca_core::config::ThemeName::Dark);
        let mut vim = VimState::new(false);
        let mut textarea =
            crate::composer_textarea::make_textarea_with_text("half-written prompt", &vim, &theme);

        press_esc(
            &mut state,
            &mut config,
            &action_tx,
            &mut textarea,
            &mut vim,
            &theme,
        );

        assert!(textarea.is_empty(), "the draft clears");
        assert!(action_rx.try_recv().is_err(), "and does not backtrack");
    }

    #[test]
    fn esc_precedence_backtracks_when_idle_and_the_composer_is_empty() {
        let (action_tx, action_rx) = mpsc::unbounded();
        let mut state = AppState::new(
            action_tx.clone(),
            "test".to_string(),
            "mock".to_string(),
            "/tmp".to_string(),
        );
        state.status = AppStatus::Idle;
        state.push_message(crate::transcript_state::ChatMessage::User(
            "take this back".to_string(),
        ));
        let mut config = test_run_config();
        let theme = Theme::named(orca_core::config::ThemeName::Dark);
        let mut vim = VimState::new(false);
        let mut textarea = TextArea::default();

        press_esc(
            &mut state,
            &mut config,
            &action_tx,
            &mut textarea,
            &mut vim,
            &theme,
        );

        assert!(matches!(action_rx.try_recv(), Ok(UserAction::Backtrack)));
    }

    /// An idle conversation whose MCP server `github` offers the prompt
    /// `review_pr <pr> [branch]`, where `/mcp__github__review_pr 123` has
    /// just run. Returns it, with the token its run was sent with.
    fn running_an_mcp_prompt(
        action_tx: &mpsc::Sender<UserAction>,
        action_rx: &mpsc::Receiver<UserAction>,
    ) -> (AppState, u64) {
        use crate::surface_projection::{
            McpCatalogView, McpPromptView, McpServerStatusView, McpServerView,
        };

        let mut state = AppState::new(
            action_tx.clone(),
            "test".to_string(),
            "mock".to_string(),
            "/tmp".to_string(),
        );
        state.status = AppStatus::Idle;
        state.active_session_attachment = Some(crate::protocol::SessionAttachmentId::new(1));
        state.push_message(ChatMessage::User("earlier message".to_string()));
        state.mcp_catalog = McpCatalogView {
            attachment_configs: None,
            servers: vec![McpServerView {
                name: "github".to_string(),
                status: McpServerStatusView::Connected,
                prompts_error: None,
            }],
            tools: Vec::new(),
            prompts: vec![McpPromptView {
                server: "github".to_string(),
                name: "review_pr".to_string(),
                description: Some("Review a pull request".to_string()),
                arguments: vec![("pr".to_string(), true), ("branch".to_string(), false)],
            }],
        };
        let mut config = test_run_config();
        let shared = Arc::new(Mutex::new(config.clone()));
        crate::slash_command_actions::handle_slash_command(
            "/mcp__github__review_pr 123",
            &mut config,
            &shared,
            &mut state,
            action_tx,
        );
        let Ok(UserAction::RunMcpPrompt { token, .. }) = action_rx.try_recv() else {
            panic!("the prompt did not run");
        };
        (state, token)
    }

    /// What the server made of `/mcp__github__review_pr 123`, run as `token`
    /// in the conversation of `running_an_mcp_prompt`.
    fn the_prompt_expanded(token: u64) -> crate::protocol::TuiEvent {
        crate::protocol::TuiEvent::McpPromptExpanded {
            server: "github".to_string(),
            prompt: "review_pr".to_string(),
            attachment: Some(crate::protocol::SessionAttachmentId::new(1)),
            token,
            message: Ok(("Review pull request 123.".to_string(), Vec::new())),
        }
    }

    #[test]
    fn esc_cancels_a_running_prompt_expansion() {
        let (action_tx, action_rx) = mpsc::unbounded();
        let (mut state, token) = running_an_mcp_prompt(&action_tx, &action_rx);
        let mut config = test_run_config();
        let theme = Theme::named(orca_core::config::ThemeName::Dark);
        let mut vim = VimState::new(false);
        let mut textarea = TextArea::default();

        press_esc(
            &mut state,
            &mut config,
            &action_tx,
            &mut textarea,
            &mut vim,
            &theme,
        );

        assert_eq!(
            last_notice(&state),
            Some("MCP prompt /mcp__github__review_pr cancelled")
        );
        assert!(action_rx.try_recv().is_err(), "Esc also backtracked");

        // What the server made of it, when it comes, goes nowhere.
        let shown = state.transcript.messages.len();
        state.update(the_prompt_expanded(token));
        assert!(
            action_rx.try_recv().is_err(),
            "the cancelled expansion was sent"
        );
        assert_eq!(state.transcript.messages.len(), shown);
        assert_eq!(state.status, AppStatus::Idle);

        // With no prompt left to cancel, Esc backtracks again.
        press_esc(
            &mut state,
            &mut config,
            &action_tx,
            &mut textarea,
            &mut vim,
            &theme,
        );
        assert!(matches!(action_rx.try_recv(), Ok(UserAction::Backtrack)));
    }

    #[test]
    fn esc_cancels_a_running_prompt_before_it_clears_the_draft() {
        let (action_tx, action_rx) = mpsc::unbounded();
        let (mut state, token) = running_an_mcp_prompt(&action_tx, &action_rx);
        let mut config = test_run_config();
        let theme = Theme::named(orca_core::config::ThemeName::Dark);
        let mut vim = VimState::new(false);
        let mut textarea =
            crate::composer_textarea::make_textarea_with_text("next question", &vim, &theme);

        press_esc(
            &mut state,
            &mut config,
            &action_tx,
            &mut textarea,
            &mut vim,
            &theme,
        );

        assert_eq!(
            last_notice(&state),
            Some("MCP prompt /mcp__github__review_pr cancelled")
        );
        assert_eq!(
            crate::composer_textarea::textarea_text(&textarea),
            "next question"
        );
        state.update(the_prompt_expanded(token));
        assert!(
            action_rx.try_recv().is_err(),
            "the cancelled expansion was sent"
        );

        // The next Esc is the draft's.
        press_esc(
            &mut state,
            &mut config,
            &action_tx,
            &mut textarea,
            &mut vim,
            &theme,
        );
        assert!(textarea.is_empty());
    }

    #[test]
    fn esc_interrupts_a_turn_and_closes_a_panel_before_it_cancels_a_prompt() {
        let (action_tx, action_rx) = mpsc::unbounded();
        let mut config = test_run_config();
        let theme = Theme::named(orca_core::config::ThemeName::Dark);
        let mut vim = VimState::new(false);
        let mut textarea = TextArea::default();

        // While a turn runs, Esc interrupts it, and the prompt runs on.
        let (mut state, token) = running_an_mcp_prompt(&action_tx, &action_rx);
        state.enter_running();
        press_esc(
            &mut state,
            &mut config,
            &action_tx,
            &mut textarea,
            &mut vim,
            &theme,
        );
        assert!(matches!(action_rx.try_recv(), Ok(UserAction::Interrupt)));
        assert_ne!(
            last_notice(&state),
            Some("MCP prompt /mcp__github__review_pr cancelled")
        );
        state.set_status(AppStatus::Idle);
        state.update(the_prompt_expanded(token));
        assert!(
            matches!(
                action_rx.try_recv(),
                Ok(UserAction::SubmitWithMentions { prompt, .. }) if prompt == "Review pull request 123."
            ),
            "the expansion was not sent"
        );

        // An open panel closes first, and the prompt runs on.
        while action_rx.try_recv().is_ok() {}
        let (mut state, _token) = running_an_mcp_prompt(&action_tx, &action_rx);
        crate::surfaces::mcp::open(&mut state, None, vec![]);
        press_esc(
            &mut state,
            &mut config,
            &action_tx,
            &mut textarea,
            &mut vim,
            &theme,
        );
        assert!(state.command_surface.is_none(), "the panel stayed open");
        assert!(action_rx.try_recv().is_err());
        assert_ne!(
            last_notice(&state),
            Some("MCP prompt /mcp__github__review_pr cancelled")
        );
        // The next Esc is the prompt's.
        press_esc(
            &mut state,
            &mut config,
            &action_tx,
            &mut textarea,
            &mut vim,
            &theme,
        );
        assert_eq!(
            last_notice(&state),
            Some("MCP prompt /mcp__github__review_pr cancelled")
        );
    }

    fn assert_slash_menu_escape(status: AppStatus) {
        use crate::vim::VimMode;

        for (enabled, mode) in [
            (false, VimMode::Insert),
            (true, VimMode::Insert),
            (true, VimMode::Normal),
        ] {
            for focused_child in [false, true] {
                let mut fixture = ChildKeys::new();
                if !focused_child {
                    fixture
                        .state
                        .update(crate::protocol::TuiEvent::ChildFocusChanged { task_id: None });
                }
                if status == AppStatus::Running {
                    fixture.state.enter_running();
                }
                assert_eq!(fixture.state.status, status);
                fixture.vim = VimState::new(enabled);
                fixture.vim.mode = mode;
                fixture.textarea.insert_str("/mo");
                crate::slash_menu_actions::update_slash_menu(
                    &fixture.textarea,
                    &mut fixture.state,
                    &test_run_config(),
                );
                assert!(fixture.state.slash_menu.is_some());

                fixture.esc();

                assert!(
                    fixture.actions.is_empty(),
                    "{status:?}, Vim {enabled} {mode:?}, child {focused_child}: Esc sent an action with the menu open"
                );
                assert_eq!(
                    (
                        fixture.state.slash_menu.is_some(),
                        fixture.vim.mode,
                        fixture.textarea.lines()
                    ),
                    (false, mode, &[String::from("/mo")][..]),
                    "{status:?}, Vim {enabled} {mode:?}, child {focused_child}",
                );
                assert_eq!(fixture.state.status, status);
                if focused_child {
                    fixture.still_on_child();
                    fixture.expect_return();
                } else if status == AppStatus::Running && !enabled {
                    fixture.esc();
                    assert!(matches!(
                        fixture.actions.try_recv(),
                        Ok(UserAction::Interrupt)
                    ));
                }
            }
        }
    }

    #[test]
    fn idle_slash_menu_esc_closes_without_changing_vim_or_draft() {
        assert_slash_menu_escape(AppStatus::Idle);
    }

    #[test]
    fn running_slash_menu_esc_matches_idle_without_interrupting_or_leaving() {
        assert_slash_menu_escape(AppStatus::Running);
    }
}

fn dismiss_conversation_layer(state: &mut AppState) -> bool {
    let panel_can_close = matches!(
        state.status,
        AppStatus::Idle | AppStatus::Running | AppStatus::WaitingUserInput
    );
    if state.viewport.selection.is_some() {
        state.invalidate_selection();
    } else if panel_can_close
        && state.panel_mode == PanelMode::Agents
        && state.task_transcript().is_some()
    {
        state.clear_task_transcript();
    } else if state.tasks_dock_visible() {
        state.collapse_tasks_dock();
    } else if panel_can_close && state.panel_mode == PanelMode::Agents {
        state.show_conversation();
    } else {
        return false;
    }
    true
}

fn status_layer_owns_escape(state: &AppState) -> bool {
    let mention_open = !state.mention.candidates.is_empty() || state.mention.phase.is_some();
    matches!(
        state.blocking_layer(),
        Some(BlockingLayer::Setup | BlockingLayer::Approval | BlockingLayer::Recovery)
    ) || match state.status {
        AppStatus::Idle | AppStatus::WaitingUserInput => state.slash_menu.is_some() || mention_open,
        AppStatus::Running => {
            state.panel_mode == PanelMode::Conversation
                && (state.slash_menu.is_some() || mention_open)
        }
        _ => false,
    }
}

/// # Esc precedence
///
/// Esc is resolved by a two-stage pipeline: this function (preflight) runs
/// first, and only when it returns [`KeyEventFlow::Unhandled`] does
/// `status_key_actions::handle_status_key` (status) get a turn. Whichever
/// branch matches first — in either stage — wins, consumes the keypress, and
/// is the *only* effect that runs; nothing lower ever also fires for the
/// same keypress. **A new Esc meaning is a new row in the stack below, not
/// a new branch dropped in wherever seems convenient.**
///
/// The five cases for bare Esc are:
///
/// 1. Something is open over the conversation: dismiss only its top layer.
/// 2. The turn is Running or Compacting: interrupt it.
/// 3. Idle with a draft: clear the draft.
/// 4. Idle with an empty composer: backtrack.
/// 5. Idle with an MCP prompt still expanding: cancel the latest expansion
///    before clearing the draft or backtracking.
///
/// The same layers apply in an agent's view. A clean Esc there returns to
/// main instead of interrupting either turn or acting on the composer. It
/// cancels a pending Vim command but keeps the draft and the Vim mode.
///
/// Preflight, in order:
///
/// 1. Close the image viewer (`focused_child_esc_closes_the_image_viewer`).
/// 2. Defer Full Access, plan approval, questionnaires, confirmations and
///    command surfaces to status-key routing.
/// 3. Dismiss the running slash menu before changing console focus or the
///    conversation view. Otherwise close transcript search, then clear the
///    mouse selection.
/// 4. Close the task transcript within Agents, leaving the panel open.
/// 5. Collapse the dock when it is visible.
/// 6. Close the Agents panel. The Agents steps apply in Idle, Running and
///    WaitingUserInput.
/// 7. Return from a focused child unless the status layer owns Escape.
/// 8. In the console, with focus on Threads or Details, clear that column's search, else move focus to the center.
///
/// Status, when preflight yields the key:
///
/// 9. Advance or exit the current setup step.
/// 10. Dismiss Full Access, deny a pending approval, dismiss idle plan approval,
///    or hide the idle recovery prompt, in that order.
/// 11. Step back in the questionnaire or cancel it.
/// 12. Dismiss a confirmation, including a file restore, or leave the command
///     surface in order of form, search, narrow preview, and surface.
/// 13. Dismiss the slash menu in Idle or WaitingUserInput. In Conversation,
///     the mention popup handles Escape before the editor.
/// 14. In Idle, let the editor handle Escape, cancel an expanding MCP prompt,
///     clear a draft, or backtrack.
/// 15. Interrupt a running or compacting turn.
pub(crate) fn handle_key_event_preflight<F>(
    key: KeyEvent,
    state: &mut AppState,
    _config: &RunConfig,
    action_tx: &mpsc::Sender<UserAction>,
    vim_state: &mut VimState,
    composer_has_text: bool,
    clear_terminal: F,
) -> io::Result<KeyEventFlow>
where
    F: FnOnce() -> io::Result<()>,
{
    if !matches!(key.kind, KeyEventKind::Press | KeyEventKind::Repeat) {
        return Ok(KeyEventFlow::Continue);
    }

    if let Some(console) = &mut state.console {
        console.review.clear_notice();
    }

    if handle_image_viewer_key(key, state) {
        vim_state.cancel_pending_command();
        return Ok(KeyEventFlow::Continue);
    }

    let layer = state.blocking_layer();
    if layer == Some(BlockingLayer::FullAccess) {
        vim_state.cancel_pending_command();
        return Ok(KeyEventFlow::Unhandled);
    }

    let modal = matches!(
        layer,
        Some(
            BlockingLayer::PlanApproval
                | BlockingLayer::Questionnaire
                | BlockingLayer::Confirm
                | BlockingLayer::CommandSurface
        )
    );
    if key.code == KeyCode::Esc && !modal {
        if layer.is_none()
            && state.status == AppStatus::Running
            && state.panel_mode == PanelMode::Conversation
            && state.slash_menu.take().is_some()
        {
            vim_state.cancel_pending_command();
            return Ok(KeyEventFlow::Continue);
        }
        if handle_transcript_search_key(key, state) == SearchKeyFlow::Handled
            || dismiss_conversation_layer(state)
        {
            vim_state.cancel_pending_command();
            return Ok(KeyEventFlow::Continue);
        }
        if layer.is_none()
            && (crate::console::actions::escape_column(state)
                || crate::console::preview::close_saved_agent(state)
                || (crate::console::overview::shell_output_open(state)
                    && crate::console::overview::close_shell_output(state)))
        {
            vim_state.cancel_pending_command();
            return Ok(KeyEventFlow::Continue);
        }
        if key.modifiers.is_empty()
            && state.conversation_target().task_id().is_some()
            && !status_layer_owns_escape(state)
        {
            vim_state.cancel_pending_command();
            let _ = action_tx.send(UserAction::ReturnToParentThread);
            return Ok(KeyEventFlow::Continue);
        }
        return Ok(KeyEventFlow::Unhandled);
    }

    if let Some(ShortcutAction::Global(GlobalShortcut::Cancel)) =
        resolve_shortcut(ShortcutContext::Global, key)
    {
        vim_state.cancel_pending_command();
        return match handle_global_shortcut(
            GlobalShortcut::Cancel,
            state,
            action_tx,
            clear_terminal,
        )? {
            GlobalShortcutFlow::Continue => Ok(KeyEventFlow::Continue),
            GlobalShortcutFlow::Exit(code) => Ok(KeyEventFlow::Exit(code)),
        };
    }

    if let Some(layer) =
        layer.filter(|layer| !matches!(layer, BlockingLayer::Setup | BlockingLayer::Recovery))
    {
        vim_state.cancel_pending_command();
        if layer == BlockingLayer::Approval && key.code == KeyCode::BackTab {
            if state.approval_mode != orca_core::approval_types::ApprovalMode::FullAuto {
                crate::full_access_confirmation_actions::request_settings_change(
                    state,
                    action_tx,
                    None,
                    None,
                    Some(orca_core::approval_types::ApprovalMode::FullAuto),
                );
            }
            return Ok(KeyEventFlow::Continue);
        }
        if layer != BlockingLayer::Approval {
            return Ok(KeyEventFlow::Unhandled);
        }
    }

    if layer.is_none()
        && resolve_shortcut(ShortcutContext::Global, key)
            == Some(ShortcutAction::Global(GlobalShortcut::ToggleConsole))
    {
        vim_state.cancel_pending_command();
        return match handle_global_shortcut(
            GlobalShortcut::ToggleConsole,
            state,
            action_tx,
            clear_terminal,
        )? {
            GlobalShortcutFlow::Continue => Ok(KeyEventFlow::Continue),
            GlobalShortcutFlow::Exit(code) => Ok(KeyEventFlow::Exit(code)),
        };
    }

    if layer.is_none()
        && resolve_shortcut(ShortcutContext::Global, key)
            == Some(ShortcutAction::Global(GlobalShortcut::SearchConversations))
        && state.slash_menu.is_none()
        && state.mention.phase.is_none()
        && state.mention.candidates.is_empty()
        && state.console_layout() != crate::console::ConsoleLayout::Off
    {
        crate::console::actions::begin_threads_search(state);
        vim_state.cancel_pending_command();
        return Ok(KeyEventFlow::Continue);
    }

    if layer.is_none()
        && crate::console::actions::side_has_focus(state)
        && key.code != KeyCode::BackTab
    {
        if key.code != KeyCode::Char('?')
            && resolve_shortcut(ShortcutContext::Global, key)
                == Some(ShortcutAction::Global(GlobalShortcut::ToggleShortcuts))
        {
            vim_state.cancel_pending_command();
            crate::surfaces::help::open(state);
            return Ok(KeyEventFlow::Continue);
        }
        return Ok(KeyEventFlow::Unhandled);
    }

    if handle_transcript_search_key(key, state) == SearchKeyFlow::Handled {
        vim_state.cancel_pending_command();
        return Ok(KeyEventFlow::Continue);
    }

    if handle_image_paste_shortcut(key, state, action_tx) {
        vim_state.cancel_pending_command();
        return Ok(KeyEventFlow::Continue);
    }

    if let Some(ShortcutAction::Global(shortcut)) = resolve_shortcut(ShortcutContext::Global, key) {
        if shortcut == GlobalShortcut::SearchConversations
            && (state.slash_menu.is_some()
                || state.mention.phase.is_some()
                || !state.mention.candidates.is_empty())
        {
            return Ok(KeyEventFlow::Unhandled);
        }
        if composer_editor_shortcut_is_active(key, composer_has_text, vim_state) {
            return Ok(KeyEventFlow::Unhandled);
        }
        vim_state.cancel_pending_command();
        return match handle_global_shortcut(shortcut, state, action_tx, clear_terminal)? {
            GlobalShortcutFlow::Continue => Ok(KeyEventFlow::Continue),
            GlobalShortcutFlow::Exit(code) => Ok(KeyEventFlow::Exit(code)),
        };
    }

    if state.conversation_includes_dock()
        && !composer_has_text
        && matches!(
            state.status,
            AppStatus::Idle | AppStatus::Running | AppStatus::WaitingUserInput
        )
        && key.modifiers.contains(KeyModifiers::SHIFT)
        && matches!(key.code, KeyCode::Up | KeyCode::Down)
        && !state.workflow_tasks().is_empty()
    {
        vim_state.cancel_pending_command();
        if key.code == KeyCode::Up {
            state.select_previous_agent_dock_task();
        } else {
            state.select_next_agent_dock_task();
        }
        return Ok(KeyEventFlow::Continue);
    }

    // Enter on an empty composer acts on the dock: it opens the agent picked
    // with Shift+Up/Down, or else the approval a background task waits on. A
    // typed message is always sent, whatever the dock last had selected.
    if state.conversation_includes_dock()
        && state.panel_mode == PanelMode::Conversation
        && key.code == KeyCode::Enter
        && key.modifiers.is_empty()
        && !composer_has_text
    {
        vim_state.cancel_pending_command();
        if let Some(task_id) = state.selected_agent_dock_task().map(|task| task.id.clone()) {
            if !crate::agent_workspace_actions::open_agent_task(state, action_tx, &task_id) {
                return Ok(KeyEventFlow::Unhandled);
            }
            return Ok(KeyEventFlow::Continue);
        }
        if state.status == AppStatus::Idle && state.open_pending_background_approval_dialog() {
            return Ok(KeyEventFlow::Continue);
        }
        return Ok(KeyEventFlow::Unhandled);
    }

    if key.code == KeyCode::BackTab && can_cycle_approval_mode(state) {
        vim_state.cancel_pending_command();
        cycle_approval_mode(state, action_tx);
        return Ok(KeyEventFlow::Continue);
    }

    Ok(KeyEventFlow::Unhandled)
}
