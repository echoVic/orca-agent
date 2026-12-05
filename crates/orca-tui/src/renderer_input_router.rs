use std::io;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use crossbeam_channel as mpsc;
use crossterm::event::{Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseEventKind};
use ratatui_textarea::TextArea;

use orca_core::config::RunConfig;
use orca_runtime::history::SessionTranscript;

use crate::composer_textarea::clear_composer_hint;
use crate::input_event_actions::{
    BatchedInputEvent, MouseFlow, consume_focus_event, handle_mouse_event, handle_paste_event,
    handle_resize_event, handle_scroll_lines,
};
use crate::insert_escape::{
    PendingInsertEscapeRouting, flush_pending_insert_escape_before_non_key,
    resolve_pending_insert_escape_before_routing,
};
use crate::key_event_actions::{KeyEventFlow, handle_key_event_preflight};
use crate::protocol::UserAction;
use crate::status_key_actions::{StatusKeyFlow, handle_status_key};
use crate::terminal_presentation::TerminalPresentation;
use crate::theme::Theme;
use crate::types::{AppState, BlockingLayer};
use crate::vim::VimState;

pub(crate) struct RendererInputRouter<'a, 'text> {
    state: &'a mut AppState,
    config: &'a mut RunConfig,
    shared_config: &'a Arc<Mutex<RunConfig>>,
    action_tx: &'a mpsc::Sender<UserAction>,
    preloaded_transcript: &'a Arc<Mutex<Option<SessionTranscript>>>,
    textarea: &'a mut TextArea<'text>,
    vim_state: &'a mut VimState,
    theme: &'a Theme,
    presentation: &'a mut TerminalPresentation,
    initial_prompt: &'a Option<String>,
}

impl<'a, 'text> RendererInputRouter<'a, 'text> {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        state: &'a mut AppState,
        config: &'a mut RunConfig,
        shared_config: &'a Arc<Mutex<RunConfig>>,
        action_tx: &'a mpsc::Sender<UserAction>,
        preloaded_transcript: &'a Arc<Mutex<Option<SessionTranscript>>>,
        textarea: &'a mut TextArea<'text>,
        vim_state: &'a mut VimState,
        theme: &'a Theme,
        presentation: &'a mut TerminalPresentation,
        initial_prompt: &'a Option<String>,
    ) -> Self {
        Self {
            state,
            config,
            shared_config,
            action_tx,
            preloaded_transcript,
            textarea,
            vim_state,
            theme,
            presentation,
            initial_prompt,
        }
    }

    fn route_scroll(
        &mut self,
        lines: i32,
        position: Option<ratatui::layout::Position>,
        now: Instant,
    ) {
        clear_composer_hint(self.textarea);
        let layer = self.state.blocking_layer();
        if layer.is_none() {
            flush_pending_insert_escape_before_non_key(
                self.vim_state,
                self.textarea,
                self.state,
                self.config,
            );
        }
        self.vim_state.cancel_pending_command();
        if position.is_some_and(|position| {
            crate::console::actions::scroll_column(self.state, position, lines)
        }) {
            return;
        }
        if position.is_some_and(|position| {
            self.state
                .console
                .as_ref()
                .and_then(|console| console.preview.area)
                .is_some_and(|area| area.contains(position))
        }) && crate::console::preview::scroll(self.state, lines as isize)
        {
            return;
        }
        if layer == Some(BlockingLayer::CommandSurface)
            && position.is_some_and(|position| {
                crate::command_surface_actions::scroll_external_detail(self.state, position, lines)
            })
        {
            return;
        }
        if self.state.console_layout() != crate::console::ConsoleLayout::Off
            && matches!(layer, None | Some(BlockingLayer::CommandSurface))
            && position.is_some_and(|position| {
                self.state
                    .viewport
                    .stack_area
                    .is_none_or(|area| !area.contains(position))
            })
        {
            return;
        }
        let over_transcript = position.is_some_and(|position| {
            matches!(
                layer,
                Some(
                    BlockingLayer::ImageViewer
                        | BlockingLayer::Setup
                        | BlockingLayer::FullAccess
                        | BlockingLayer::Approval
                        | BlockingLayer::Recovery
                        | BlockingLayer::Questionnaire
                )
            ) || layer == Some(BlockingLayer::CommandSurface)
                && self
                    .state
                    .viewport
                    .transcript_area
                    .is_some_and(|area| area.contains(position))
                && self
                    .state
                    .painted_surface_area
                    .is_none_or(|area| !area.contains(position))
        });
        if over_transcript {
            crate::input_event_actions::scroll_conversation(self.state, lines, now);
        } else {
            handle_scroll_lines(self.state, lines, now);
        }
    }

    pub(crate) fn route(
        mut self,
        input: BatchedInputEvent,
        now: Instant,
        mut clear_terminal: impl FnMut() -> io::Result<()>,
    ) -> io::Result<Option<i32>> {
        match input {
            #[cfg(test)]
            BatchedInputEvent::ScrollLines(lines) => {
                self.route_scroll(lines, None, now);
                Ok(None)
            }
            BatchedInputEvent::ScrollAt { lines, column, row } => {
                self.route_scroll(
                    lines,
                    Some(ratatui::layout::Position::new(column, row)),
                    now,
                );
                Ok(None)
            }
            BatchedInputEvent::Event(event) => {
                if matches!(&event, Event::Key(key) if key.kind != KeyEventKind::Release)
                    || matches!(event, Event::Paste(_))
                    || matches!(&event, Event::Mouse(mouse) if matches!(mouse.kind, MouseEventKind::Down(_)))
                {
                    clear_composer_hint(self.textarea);
                }
                if consume_focus_event(&event, self.presentation) {
                    if matches!(event, Event::FocusGained) && self.state.can_request_auto_recap(now)
                    {
                        let _ = self.action_tx.try_send(UserAction::RequestAutomaticRecap {
                            focus_cycle: self.state.mark_focus_cycle(),
                        });
                    }
                    return Ok(None);
                }
                let surface_owns_input = matches!(
                    self.state.blocking_layer(),
                    Some(BlockingLayer::CommandSurface | BlockingLayer::Confirm)
                );
                if !surface_owns_input
                    && resolve_pending_insert_escape_before_routing(
                        &event,
                        now,
                        self.vim_state,
                        self.textarea,
                        self.state,
                        self.config,
                        self.theme,
                    ) == PendingInsertEscapeRouting::Consumed
                {
                    return Ok(None);
                }
                if let Event::Paste(text) = &event
                    && crate::console::actions::paste_into_column(self.state, text)
                {
                    self.vim_state.cancel_pending_command();
                    return Ok(None);
                }
                if !surface_owns_input && matches!(event, Event::Paste(_)) {
                    flush_pending_insert_escape_before_non_key(
                        self.vim_state,
                        self.textarea,
                        self.state,
                        self.config,
                    );
                }
                if handle_paste_event(
                    &event,
                    self.state,
                    self.config,
                    self.action_tx,
                    self.textarea,
                ) {
                    self.vim_state.cancel_pending_command();
                    return Ok(None);
                }
                if handle_resize_event(&event, self.state) {
                    return Ok(None);
                }
                if !surface_owns_input && matches!(event, Event::Mouse(_)) {
                    flush_pending_insert_escape_before_non_key(
                        self.vim_state,
                        self.textarea,
                        self.state,
                        self.config,
                    );
                }
                if let Event::Mouse(mouse) = event
                    && crate::console::actions::handle_column_click(
                        self.state,
                        mouse,
                        self.config,
                        self.shared_config,
                        self.action_tx,
                    )
                {
                    self.vim_state.cancel_pending_command();
                    return Ok(None);
                }
                match handle_mouse_event(&event, self.state, self.textarea, now) {
                    MouseFlow::NotMouse => {}
                    MouseFlow::Handled => {
                        self.vim_state.cancel_pending_command();
                        return Ok(None);
                    }
                    MouseFlow::SyntheticEnter => {
                        self.vim_state.cancel_pending_command();
                        let key = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);
                        let event = Event::Key(key);
                        return self.route_status_key(&event, &key, &mut clear_terminal);
                    }
                    MouseFlow::OpenAgent(task_id) => {
                        self.vim_state.cancel_pending_command();
                        crate::agent_workspace_actions::open_agent_task(
                            self.state,
                            self.action_tx,
                            &task_id,
                        );
                        return Ok(None);
                    }
                    MouseFlow::ReturnToMain => {
                        self.vim_state.cancel_pending_command();
                        crate::agent_workspace_actions::return_to_main(self.state, self.action_tx);
                        return Ok(None);
                    }
                }
                let Event::Key(key) = &event else {
                    return Ok(None);
                };
                if self.state.review_comment_waits_for_enter
                    && key.code == KeyCode::Enter
                    && key.modifiers.is_empty()
                {
                    match key.kind {
                        crossterm::event::KeyEventKind::Repeat => return Ok(None),
                        crossterm::event::KeyEventKind::Press => {
                            self.state.review_comment_waits_for_enter = false;
                        }
                        crossterm::event::KeyEventKind::Release => {}
                    }
                }
                match handle_key_event_preflight(
                    *key,
                    self.state,
                    self.config,
                    self.action_tx,
                    self.vim_state,
                    !self.textarea.is_empty(),
                    || clear_terminal(),
                )? {
                    KeyEventFlow::Continue => return Ok(None),
                    KeyEventFlow::Exit(code) => return Ok(Some(code)),
                    KeyEventFlow::Unhandled => {}
                }
                self.route_status_key(&event, key, &mut clear_terminal)
            }
        }
    }

    fn route_status_key(
        &mut self,
        event: &Event,
        key: &KeyEvent,
        clear_terminal: &mut impl FnMut() -> io::Result<()>,
    ) -> io::Result<Option<i32>> {
        match handle_status_key(
            event,
            key,
            self.state,
            self.config,
            self.shared_config,
            self.action_tx,
            self.preloaded_transcript,
            self.textarea,
            self.vim_state,
            self.theme,
            self.initial_prompt.clone(),
            clear_terminal,
        )? {
            StatusKeyFlow::Continue => Ok(None),
            StatusKeyFlow::Exit(code) => Ok(Some(code)),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io;
    #[cfg(unix)]
    use std::os::unix::fs::symlink;
    #[cfg(windows)]
    use std::os::windows::fs::symlink_dir as symlink;
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    use crossbeam_channel as mpsc;
    use crossterm::event::{
        Event, KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
    };
    use ratatui::layout::Rect;
    use ratatui_textarea::{Input, Key, TextArea};

    use orca_core::approval_types::ApprovalMode;
    use orca_core::config::{RunConfig, ThemeName, VimInsertEscapeSequence};
    use orca_runtime::history::SessionTranscript;

    use super::RendererInputRouter;
    use crate::composer_textarea::textarea_text;
    use crate::input_event_actions::BatchedInputEvent;
    use crate::protocol::{
        TuiEvent, TuiInteractionKey, TuiInteractionKind, TuiInteractionResponse, UserAction,
    };
    use crate::selection::{SelectionGranularity, SelectionPos, TranscriptSelection};
    use crate::terminal_presentation::{TerminalPresentation, TerminalPresentationProfile};
    use crate::test_support::test_run_config;
    use crate::theme::Theme;
    use crate::types::{AppState, AppStatus, PlanApprovalDialog};
    use crate::vim::{VimMode, VimState};

    struct Fixture {
        state: AppState,
        config: RunConfig,
        shared_config: Arc<Mutex<RunConfig>>,
        action_tx: mpsc::Sender<UserAction>,
        action_rx: mpsc::Receiver<UserAction>,
        preloaded: Arc<Mutex<Option<SessionTranscript>>>,
        textarea: TextArea<'static>,
        vim: VimState,
        theme: Theme,
        presentation: TerminalPresentation,
        initial_prompt: Option<String>,
    }

    impl Fixture {
        fn new() -> Self {
            let config = test_run_config();
            let shared_config = Arc::new(Mutex::new(config.clone()));
            let (action_tx, action_rx) = mpsc::unbounded();
            Self {
                state: AppState::new(
                    action_tx.clone(),
                    "test".to_string(),
                    "mock".to_string(),
                    "/tmp".to_string(),
                ),
                config,
                shared_config,
                action_tx,
                action_rx,
                preloaded: Arc::new(Mutex::new(None)),
                textarea: TextArea::default(),
                vim: VimState::new(false),
                theme: Theme::named(ThemeName::Dark),
                presentation: TerminalPresentation::new(
                    true,
                    TerminalPresentationProfile {
                        osc9_supported: true,
                        tmux_passthrough: false,
                    },
                ),
                initial_prompt: None,
            }
        }

        fn route(
            &mut self,
            input: BatchedInputEvent,
            now: Instant,
            clear_terminal: impl FnMut() -> io::Result<()>,
        ) -> io::Result<Option<i32>> {
            RendererInputRouter::new(
                &mut self.state,
                &mut self.config,
                &self.shared_config,
                &self.action_tx,
                &self.preloaded,
                &mut self.textarea,
                &mut self.vim,
                &self.theme,
                &mut self.presentation,
                &self.initial_prompt,
            )
            .route(input, now, clear_terminal)
        }

        fn seed_pending_insert_escape(&mut self, now: Instant) {
            let sequence = VimInsertEscapeSequence::parse("jj").expect("valid sequence");
            self.config.vim_mode = true;
            self.config.vim_insert_escape = Some(sequence.clone());
            *self.shared_config.lock().expect("shared config") = self.config.clone();
            self.vim = VimState::with_insert_escape(true, Some(sequence));
            self.vim.mode = VimMode::Insert;
            self.vim.handle_at(
                Input {
                    key: Key::Char('j'),
                    ctrl: false,
                    alt: false,
                    shift: false,
                },
                &mut self.textarea,
                &self.theme,
                now,
            );
            self.vim.seed_pending_count_for_test();
        }
    }

    fn mouse_down(column: u16, row: u16) -> Event {
        Event::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column,
            row,
            modifiers: KeyModifiers::NONE,
        })
    }

    #[test]
    fn esc_with_nothing_to_backtrack_shows_a_temporary_composer_hint() {
        for console in [false, true] {
            let mut fixture = Fixture::new();
            fixture.state.status = AppStatus::Idle;
            fixture.state.console = console.then(|| crate::console::ConsoleState {
                focus: crate::console::ConsoleFocus::Center,
                ..Default::default()
            });
            fixture.textarea =
                crate::composer_textarea::make_textarea(&fixture.vim, &fixture.theme);
            draw_surface_fixture(&mut fixture, 120, 30);

            surface_key(&mut fixture, KeyCode::Esc, KeyModifiers::NONE);

            assert!(fixture.action_rx.try_recv().is_err());
            assert!(fixture.state.transcript.messages.is_empty());
            let screen = draw_surface_fixture(&mut fixture, 120, 30);
            assert!(
                screen.contains("Nothing earlier to go back to."),
                "{screen}"
            );

            surface_key(&mut fixture, KeyCode::Up, KeyModifiers::NONE);
            let screen = draw_surface_fixture(&mut fixture, 120, 30);
            assert!(screen.contains("Message Orca"), "{screen}");
        }
    }

    #[test]
    fn waiting_approval_can_confirm_full_access_without_answering_the_pending_request() {
        for (permission, mode) in [
            (false, ApprovalMode::Suggest),
            (false, ApprovalMode::AutoEdit),
            (true, ApprovalMode::Suggest),
            (true, ApprovalMode::AutoEdit),
            (true, ApprovalMode::Plan),
        ] {
            for modifiers in [KeyModifiers::NONE, KeyModifiers::SHIFT] {
                let mut fixture = Fixture::new();
                fixture.state.approval_mode = mode;
                let key = TuiInteractionKey::new(
                    orca_core::cancel::OperationIdAllocator::new().allocate(),
                    "blocked-command",
                    if permission {
                        TuiInteractionKind::Permission
                    } else {
                        TuiInteractionKind::Approval
                    },
                );
                fixture.state.update(if permission {
                    TuiEvent::PermissionApprovalNeeded {
                        key: key.clone(),
                        tool: "bash".into(),
                        target: Some("example.com".into()),
                        preview: None,
                        permission_kind:
                            orca_runtime::runtime_permission::RuntimePermissionRequestKind::NetworkBlock,
                    }
                } else {
                    TuiEvent::ApprovalNeeded {
                        key: key.clone(),
                        tool: "bash".into(),
                        target: Some("touch result.txt".into()),
                        preview: None,
                    }
                });
                fixture
                    .route(
                        BatchedInputEvent::Event(Event::Key(KeyEvent::new(
                            KeyCode::BackTab,
                            modifiers,
                        ))),
                        Instant::now(),
                        || Ok(()),
                    )
                    .unwrap();

                assert!(
                    fixture.state.full_access_confirmation.is_some(),
                    "Shift+Tab must open Full Access while awaiting approval"
                );
                assert_eq!(fixture.state.status, AppStatus::WaitingApproval);
                assert_eq!(fixture.state.approval_mode, mode);
                assert_eq!(
                    fixture.state.approval_dialog.as_ref().unwrap().interaction,
                    Some(key.clone())
                );
                assert!(fixture.action_rx.try_recv().is_err());

                // Default Enter and Esc return without answering the request.
                for cancel in [KeyCode::Enter, KeyCode::Esc] {
                    fixture
                        .route(
                            BatchedInputEvent::Event(Event::Key(KeyEvent::new(
                                cancel,
                                KeyModifiers::NONE,
                            ))),
                            Instant::now(),
                            || Ok(()),
                        )
                        .unwrap();
                    assert!(fixture.state.full_access_confirmation.is_none());
                    assert_eq!(fixture.state.status, AppStatus::WaitingApproval);
                    assert!(fixture.action_rx.try_recv().is_err());
                    if cancel == KeyCode::Enter {
                        fixture
                            .route(
                                BatchedInputEvent::Event(Event::Key(KeyEvent::new(
                                    KeyCode::BackTab,
                                    modifiers,
                                ))),
                                Instant::now(),
                                || Ok(()),
                            )
                            .unwrap();
                    }
                }

                for code in [KeyCode::BackTab, KeyCode::Up, KeyCode::Enter] {
                    fixture
                        .route(
                            BatchedInputEvent::Event(Event::Key(KeyEvent::new(
                                code,
                                KeyModifiers::NONE,
                            ))),
                            Instant::now(),
                            || Ok(()),
                        )
                        .unwrap();
                }
                let UserAction::SetModel(encoded) = fixture.action_rx.try_recv().unwrap() else {
                    panic!("confirmation must submit a settings change");
                };
                let intent =
                    crate::slash_command_actions::decode_settings_intent(&encoded).unwrap();
                assert!(intent.full_access_confirmed);
                assert_eq!(intent.approval_mode, Some(ApprovalMode::FullAuto));
                assert_eq!(
                    crate::hosted_settings::settings_intent_patches(intent),
                    vec![orca_runtime::surface::RuntimeSettingsPatch::EnableFullAccess]
                );
                assert_eq!(
                    fixture.state.approval_dialog.as_ref().unwrap().interaction,
                    Some(key)
                );
                assert!(fixture.action_rx.try_recv().is_err());
                fixture.state.approval_mode = ApprovalMode::FullAuto;
                fixture
                    .route(
                        BatchedInputEvent::Event(Event::Key(KeyEvent::new(
                            KeyCode::BackTab,
                            modifiers,
                        ))),
                        Instant::now(),
                        || Ok(()),
                    )
                    .unwrap();
                assert!(fixture.state.full_access_confirmation.is_none());
                assert!(fixture.action_rx.try_recv().is_err());
            }
        }
    }

    #[test]
    fn waiting_approval_tab_still_selects_an_option_before_enter_answers_it() {
        let mut fixture = Fixture::new();
        fixture.state.update(TuiEvent::ApprovalNeeded {
            key: TuiInteractionKey::new(
                orca_core::cancel::OperationIdAllocator::new().allocate(),
                "approval",
                TuiInteractionKind::Approval,
            ),
            tool: "edit".into(),
            target: Some("result.txt".into()),
            preview: None,
        });
        for code in [KeyCode::Tab, KeyCode::Enter] {
            fixture
                .route(
                    BatchedInputEvent::Event(Event::Key(KeyEvent::new(code, KeyModifiers::NONE))),
                    Instant::now(),
                    || Ok(()),
                )
                .unwrap();
            if code == KeyCode::Tab {
                assert_eq!(fixture.state.approval_dialog.as_ref().unwrap().selected, 1);
                assert!(fixture.state.full_access_confirmation.is_none());
                assert!(fixture.action_rx.try_recv().is_err());
            }
        }
        assert!(matches!(
            fixture.action_rx.try_recv(),
            Ok(UserAction::RespondToInteraction {
                response: TuiInteractionResponse::Approval(true),
                ..
            })
        ));
        assert!(fixture.state.approval_dialog.is_none());
        assert_eq!(fixture.state.status, AppStatus::Running);
    }

    #[test]
    fn focus_is_consumed_before_other_semantic_routing() {
        let mut fixture = Fixture::new();
        fixture.seed_pending_insert_escape(Instant::now());
        fixture.presentation.set_focused(true);

        let exit = fixture
            .route(
                BatchedInputEvent::Event(Event::FocusLost),
                Instant::now(),
                || panic!("focus must not clear the terminal"),
            )
            .expect("focus routing");

        assert_eq!(exit, None);
        assert!(!fixture.presentation.is_focused());
        assert!(fixture.textarea.is_empty());
        assert!(fixture.vim.has_pending_command_for_test());
        assert!(fixture.action_rx.try_recv().is_err());
    }

    #[test]
    fn eligible_focus_return_requests_one_automatic_recap() {
        let mut fixture = Fixture::new();
        let now = Instant::now();
        fixture.state.last_completed_at = Some(now - Duration::from_secs(181));

        fixture
            .route(BatchedInputEvent::Event(Event::FocusGained), now, || Ok(()))
            .expect("focus routing");

        assert!(matches!(
            fixture
                .action_rx
                .try_recv()
                .expect("automatic recap action"),
            UserAction::RequestAutomaticRecap { .. }
        ));
    }

    #[test]
    fn scroll_flushes_insert_escape_and_cancels_pending_vim_command_first() {
        let mut fixture = Fixture::new();
        let now = Instant::now();
        fixture.seed_pending_insert_escape(now);

        let wheel = Event::Mouse(crossterm::event::MouseEvent {
            kind: crossterm::event::MouseEventKind::ScrollUp,
            column: 0,
            row: 0,
            modifiers: KeyModifiers::NONE,
        });
        for event in crate::input_event_actions::coalesce_input_events([wheel], 3, |x, y| (x, y)) {
            fixture
                .route(event, now, || Ok(()))
                .expect("scroll routing");
        }
        assert!(!fixture.vim.has_pending_command_for_test());
        fixture
            .route(
                BatchedInputEvent::Event(Event::Key(KeyEvent::new(
                    KeyCode::Char('k'),
                    KeyModifiers::NONE,
                ))),
                now,
                || Ok(()),
            )
            .unwrap();
        assert_eq!(textarea_text(&fixture.textarea), "jk");
        assert!(!fixture.vim.has_pending_command_for_test());
    }

    #[test]
    fn paste_flushes_insert_escape_before_paste_ownership() {
        let mut fixture = Fixture::new();
        let now = Instant::now();
        fixture.seed_pending_insert_escape(now);

        fixture
            .route(
                BatchedInputEvent::Event(Event::Paste("xy".to_string())),
                now,
                || Ok(()),
            )
            .expect("paste routing");

        assert_eq!(textarea_text(&fixture.textarea), "jxy");
        assert!(!fixture.vim.has_pending_command_for_test());
    }

    #[test]
    fn resize_invalidates_selection_without_key_fallthrough() {
        let mut fixture = Fixture::new();
        let pos = SelectionPos { row: 0, col: 0 };
        fixture.state.viewport.selection = Some(TranscriptSelection::unit(
            SelectionGranularity::Cell,
            pos,
            pos,
        ));

        fixture
            .route(
                BatchedInputEvent::Event(Event::Resize(120, 40)),
                Instant::now(),
                || panic!("resize must not clear the terminal"),
            )
            .expect("resize routing");

        assert!(fixture.state.viewport.selection.is_none());
        assert!(fixture.action_rx.try_recv().is_err());
    }

    #[test]
    fn mouse_confirmation_dispatches_the_selected_plan_action() {
        let mut fixture = Fixture::new();
        fixture.state.viewport.frame_area = Some(Rect::new(0, 0, 100, 30));
        fixture.state.approval_mode = ApprovalMode::Plan;
        fixture.state.pre_plan_approval_mode = Some(ApprovalMode::FullAuto);
        fixture.state.plan_approval_dialog = Some(PlanApprovalDialog {
            plan: "- inspect\n- implement".to_string(),
            selected: 0,
        });
        let option_row = (0..30)
            .find(|row| {
                crate::ui::plan_approval_option_hit_index(&fixture.state, 50, *row) == Some(0)
            })
            .expect("first plan option must be hittable");

        fixture
            .route(
                BatchedInputEvent::Event(mouse_down(50, option_row)),
                Instant::now(),
                || Ok(()),
            )
            .expect("mouse confirmation routing");

        assert!(matches!(
            fixture.action_rx.try_recv(),
            Ok(UserAction::ImplementApprovedPlan {
                prompt,
                approval_mode: ApprovalMode::FullAuto,
            }) if prompt == crate::plan_approval_actions::IMPLEMENT_APPROVED_PLAN_PROMPT
        ));
        assert!(fixture.state.plan_approval_dialog.is_none());
    }

    #[test]
    fn real_escape_runs_selection_preflight_before_running_status() {
        let mut fixture = Fixture::new();
        fixture.state.enter_running();
        let pos = SelectionPos { row: 0, col: 0 };
        fixture.state.viewport.selection = Some(TranscriptSelection::unit(
            SelectionGranularity::Cell,
            pos,
            pos,
        ));

        fixture
            .route(
                BatchedInputEvent::Event(Event::Key(KeyEvent::new(
                    KeyCode::Esc,
                    KeyModifiers::NONE,
                ))),
                Instant::now(),
                || Ok(()),
            )
            .expect("escape routing");

        assert!(fixture.state.viewport.selection.is_none());
        assert!(fixture.action_rx.try_recv().is_err());
    }

    #[test]
    fn clear_terminal_error_is_returned_without_translation() {
        let mut fixture = Fixture::new();

        let error = fixture
            .route(
                BatchedInputEvent::Event(Event::Key(KeyEvent::new(
                    KeyCode::Char('l'),
                    KeyModifiers::CONTROL,
                ))),
                Instant::now(),
                || Err(io::Error::other("clear failed")),
            )
            .expect_err("clear failure must escape routing");

        assert_eq!(error.kind(), io::ErrorKind::Other);
        assert_eq!(error.to_string(), "clear failed");
    }
    use crate::command_surface::{
        ConfirmRequest, FormField, FormFieldKind, ItemMarker, SurfaceData, SurfaceForm,
        SurfaceItem, SurfaceKind, open_surface,
    };
    use crate::surface_view::{surface_height, surface_hit_index};

    fn surface_fixture(rows: usize) -> Fixture {
        let mut fixture = Fixture::new();
        fixture.textarea.insert_str("hello");
        open_surface(
            &mut fixture.state,
            SurfaceKind::Sessions,
            0,
            "",
            crate::command_surface::SurfaceData::Fixture(vec![]),
        );
        fixture.state.command_surface.as_mut().unwrap().data = SurfaceData::Fixture(
            (0..rows)
                .map(|index| SurfaceItem {
                    id: index.to_string(),
                    title: if index == 0 {
                        "First thread".into()
                    } else {
                        format!("Session {index:02}")
                    },
                    meta: vec![crate::chrome::MetaField {
                        text: "Today".into(),
                        priority: 3,
                    }],
                    marker: Some(ItemMarker::Ok),
                    group: Some("Workspace".into()),
                })
                .collect(),
        );
        fixture
    }

    fn draw_fixture_buffer(
        fixture: &mut Fixture,
        width: u16,
        height: u16,
    ) -> ratatui::buffer::Buffer {
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(width, height)).unwrap();
        terminal
            .draw(|frame| {
                crate::ui::render(frame, &mut fixture.state, &fixture.textarea, &fixture.theme)
            })
            .unwrap();
        terminal.backend().buffer().clone()
    }

    fn draw_surface_fixture(fixture: &mut Fixture, width: u16, height: u16) -> String {
        draw_fixture_buffer(fixture, width, height)
            .content()
            .chunks(usize::from(width))
            .map(|row| {
                row.iter()
                    .map(|cell| cell.symbol())
                    .collect::<String>()
                    .trim_end()
                    .to_owned()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn route_surface_event(fixture: &mut Fixture, event: Event) {
        fixture
            .route(BatchedInputEvent::Event(event), Instant::now(), || Ok(()))
            .unwrap();
    }

    fn surface_key(fixture: &mut Fixture, code: KeyCode, modifiers: KeyModifiers) {
        route_surface_event(fixture, Event::Key(KeyEvent::new(code, modifiers)));
    }

    #[test]
    fn surface_takes_the_composer_slot_and_keeps_the_draft() {
        let mut fixture = surface_fixture(2);
        let frame = draw_surface_fixture(&mut fixture, 80, 24);
        assert!(
            !frame.lines().any(|line| line.starts_with(" › ")),
            "{frame}"
        );
        assert!(!frame.contains("hello"), "{frame}");
        surface_key(&mut fixture, KeyCode::Esc, KeyModifiers::NONE);
        assert!(fixture.state.command_surface.is_none());
        assert_eq!(textarea_text(&fixture.textarea), "hello");
        assert!(draw_surface_fixture(&mut fixture, 80, 24).contains("› hello"));
    }

    #[test]
    fn typing_filters_items_and_ctrl_u_clears_the_query() {
        let mut fixture = surface_fixture(3);
        for c in "02".chars() {
            surface_key(&mut fixture, KeyCode::Char(c), KeyModifiers::NONE);
        }
        let frame = draw_surface_fixture(&mut fixture, 80, 24);
        assert!(frame.contains("Session 02"));
        assert!(!frame.contains("First thread"));
        surface_key(&mut fixture, KeyCode::Char('u'), KeyModifiers::CONTROL);
        assert!(
            fixture
                .state
                .command_surface
                .as_ref()
                .unwrap()
                .query
                .is_empty()
        );
        assert!(draw_surface_fixture(&mut fixture, 80, 24).contains("First thread"));
    }

    #[test]
    fn space_toggles_detail_only_when_the_query_is_empty() {
        let mut fixture = surface_fixture(3);
        draw_surface_fixture(&mut fixture, 80, 24);
        surface_key(&mut fixture, KeyCode::Char(' '), KeyModifiers::NONE);
        assert!(fixture.state.command_surface.as_ref().unwrap().detail_open);
        surface_key(&mut fixture, KeyCode::Char(' '), KeyModifiers::NONE);
        surface_key(&mut fixture, KeyCode::Char('s'), KeyModifiers::NONE);
        surface_key(&mut fixture, KeyCode::Char(' '), KeyModifiers::NONE);
        let surface = fixture.state.command_surface.as_ref().unwrap();
        assert!(!surface.detail_open);
        assert_eq!(surface.query, "s ");
    }

    #[test]
    fn esc_closes_form_then_query_then_detail_then_surface() {
        let mut fixture = surface_fixture(3);
        draw_surface_fixture(&mut fixture, 80, 24);
        let surface = fixture.state.command_surface.as_mut().unwrap();
        surface.query = "First".into();
        surface.query_cursor = surface.query.len();
        surface.detail_open = true;
        surface.form = Some(SurfaceForm {
            title: "Rename".into(),
            fields: vec![FormField {
                label: "Name".into(),
                kind: FormFieldKind::Text {
                    value: "First".into(),
                    placeholder: "Title".into(),
                    masked: false,
                },
            }],
            focus: 0,
        });
        surface_key(&mut fixture, KeyCode::Esc, KeyModifiers::NONE);
        let surface = fixture.state.command_surface.as_ref().unwrap();
        assert!(surface.form.is_none());
        assert_eq!(surface.query, "First");
        surface_key(&mut fixture, KeyCode::Esc, KeyModifiers::NONE);
        let surface = fixture.state.command_surface.as_ref().unwrap();
        assert!(surface.query.is_empty() && surface.detail_open);
        surface_key(&mut fixture, KeyCode::Esc, KeyModifiers::NONE);
        assert!(!fixture.state.command_surface.as_ref().unwrap().detail_open);
        surface_key(&mut fixture, KeyCode::Esc, KeyModifiers::NONE);
        assert!(fixture.state.command_surface.is_none());
        assert_eq!(textarea_text(&fixture.textarea), "hello");
    }

    #[test]
    fn surface_height_never_exceeds_sixty_percent_of_the_frame() {
        let fixture = surface_fixture(40);
        let surface = fixture.state.command_surface.as_ref().unwrap();
        let view = crate::surfaces::view(&fixture.state, surface, 120);
        assert!((6..=20).contains(&surface_height(34, &view, surface, 120)));
    }

    #[test]
    fn surface_fits_a_twelve_row_terminal() {
        let mut fixture = surface_fixture(40);
        let frame = draw_surface_fixture(&mut fixture, 80, 12);
        for visible in ["⌕ Search sessions", "First thread", "Enter to select"] {
            assert!(frame.contains(visible), "{visible} missing from\n{frame}");
        }
    }

    #[test]
    fn surface_notice_stays_visible_at_thirty_five_by_twelve() {
        let mut fixture = surface_fixture(40);
        fixture.state.command_surface.as_mut().unwrap().notice = Some("Changes are saved".into());

        let frame = draw_surface_fixture(&mut fixture, 35, 12);

        assert!(frame.contains("Changes are saved"), "{frame}");
        assert!(frame.contains("First thread"), "{frame}");
        assert!(frame.contains("Enter to select"), "{frame}");
    }

    #[test]
    fn a_long_single_line_detail_wraps_and_scrolls() {
        let mut fixture = surface_fixture(2);
        let SurfaceData::Fixture(items) = &mut fixture.state.command_surface.as_mut().unwrap().data
        else {
            unreachable!()
        };
        items[0].id = "detail ".repeat(100);
        fixture.state.command_surface.as_mut().unwrap().detail_open = true;

        draw_surface_fixture(&mut fixture, 120, 12);
        surface_key(&mut fixture, KeyCode::PageDown, KeyModifiers::SHIFT);

        assert!(
            fixture
                .state
                .command_surface
                .as_ref()
                .unwrap()
                .detail_scroll
                > 0
        );
    }

    #[test]
    fn surface_items_fit_cjk_titles_at_eighty_columns() {
        let mut fixture = surface_fixture(2);
        let SurfaceData::Fixture(items) = &mut fixture.state.command_surface.as_mut().unwrap().data
        else {
            unreachable!()
        };
        items[0].title = "修复登录页面在窄屏下的布局问题".repeat(4);
        items[0].meta.push(crate::chrome::MetaField {
            text: "分支".repeat(40),
            priority: 1,
        });
        let frame = draw_surface_fixture(&mut fixture, 80, 24);
        let rows: Vec<_> = frame.lines().collect();
        let title = rows
            .iter()
            .position(|row| row.replace(' ', "").contains("修复登录"))
            .unwrap();
        assert!(rows[title].ends_with('…'));
        assert_eq!(rows[title + 1].trim(), "Today");
        assert!(!frame.contains("分支"));
    }

    #[test]
    fn detail_sits_beside_the_list_from_one_hundred_columns() {
        let mut fixture = surface_fixture(2);
        let wide = draw_surface_fixture(&mut fixture, 100, 24);
        assert!(
            wide.contains("First thread") && wide.contains("Preview for 0"),
            "{wide}"
        );
        let narrow = draw_surface_fixture(&mut fixture, 99, 24);
        assert!(narrow.contains("First thread") && !narrow.contains("Preview for 0"));
    }

    fn console_key(fixture: &mut Fixture, key: char) {
        surface_key(fixture, KeyCode::Char(key), KeyModifiers::CONTROL);
    }

    #[test]
    fn layout_changes_clear_all_painted_hit_targets() {
        let mut fixture = surface_fixture(2);
        draw_surface_fixture(&mut fixture, 160, 40);
        assert!(fixture.state.viewport.transcript_area.is_some());
        assert!(fixture.state.painted_surface_area.is_some());
        assert!(fixture.state.surface_geometry.is_some());
        route_surface_event(&mut fixture, Event::Resize(150, 40));
        assert!(fixture.state.viewport.transcript_area.is_none());
        assert!(fixture.state.viewport.input_area.is_none());
        assert!(fixture.state.viewport.stack_area.is_none());
        assert!(fixture.state.painted_surface_area.is_none());
        assert!(fixture.state.surface_geometry.is_none());
        assert!(fixture.state.agent_hit_areas.is_empty());

        fixture.state.command_surface = None;
        draw_surface_fixture(&mut fixture, 150, 40);
        assert!(fixture.state.viewport.transcript_area.is_some());
        fixture.state.panel_mode = crate::types::PanelMode::Agents;
        draw_surface_fixture(&mut fixture, 150, 40);
        assert!(fixture.state.viewport.transcript_area.is_none());
    }

    #[test]
    fn console_width_change_clears_drag_before_mouse_up() {
        let mut fixture = Fixture::new();
        fixture
            .state
            .push_message(crate::transcript_state::ChatMessage::User(
                "a long wrapped message ".repeat(30),
            ));
        draw_surface_fixture(&mut fixture, 160, 40);
        let area = fixture.state.viewport.transcript_area.unwrap();
        route_surface_event(&mut fixture, mouse_down(area.x + 4, area.y + 1));
        for kind in [
            MouseEventKind::Drag(MouseButton::Left),
            MouseEventKind::Up(MouseButton::Left),
        ] {
            if matches!(kind, MouseEventKind::Up(_)) {
                assert!(
                    fixture
                        .state
                        .viewport
                        .selection
                        .is_some_and(|selection| selection.dragging)
                );
                assert!(fixture.state.viewport.drag_edge_scroll.is_some());
                console_key(&mut fixture, 't');
                draw_surface_fixture(&mut fixture, 160, 40);
            }
            route_surface_event(
                &mut fixture,
                Event::Mouse(MouseEvent {
                    kind,
                    column: 45,
                    row: area.y,
                    modifiers: KeyModifiers::NONE,
                }),
            );
        }
        assert!(fixture.state.viewport.selection.is_none());
        assert!(fixture.state.viewport.drag_edge_scroll.is_none());
        assert!(fixture.state.viewport.pending_clipboard_copy.is_none());
    }

    #[test]
    fn ctrl_t_toggles_the_console_from_the_conversation() {
        for status in [AppStatus::Idle, AppStatus::Running] {
            let mut fixture = Fixture::new();
            fixture.state.status = status;
            draw_surface_fixture(&mut fixture, 160, 40);
            console_key(&mut fixture, 't');
            assert_eq!(
                fixture.state.console.as_ref().unwrap().focus,
                crate::console::ConsoleFocus::Center
            );
            console_key(&mut fixture, 't');
            assert!(fixture.state.console.is_none());
            assert_eq!(fixture.state.status, status);
            assert!(fixture.action_rx.is_empty());
        }
    }

    #[test]
    fn ctrl_t_inside_sessions_still_shows_test_sessions() {
        let mut fixture = saved_sessions_fixture();
        let before = draw_surface_fixture(&mut fixture, 160, 40);
        assert!(before.contains("Ctrl+T to show test sessions"));
        let page = paged_sessions(&[("saved", "/work/demo-app")], None, true);
        crate::surfaces::sessions::with_pages([(0, page)], || console_key(&mut fixture, 't'));
        assert!(fixture.state.console.is_none());
        assert!(
            draw_surface_fixture(&mut fixture, 160, 40).contains("Ctrl+T to hide test sessions")
        );
    }

    #[test]
    fn ctrl_t_inside_goals_still_pauses_the_goal() {
        let mut fixture = Fixture::new();
        fixture
            .state
            .replace_current_goal_for_test(Some(orca_core::goal_types::ThreadGoal {
                session_id: "test".into(),
                objective: "Add a parser regression test".into(),
                status: orca_core::goal_types::ThreadGoalStatus::Active,
                token_budget: None,
                tokens_used: 0,
                time_used_seconds: 0,
                created_at: 0,
                updated_at: 0,
            }));
        submit_slash(&mut fixture, "/goal");
        draw_surface_fixture(&mut fixture, 160, 40);
        console_key(&mut fixture, 't');
        assert!(fixture.state.console.is_none());
        assert!(matches!(
            fixture.action_rx.try_recv(),
            Ok(UserAction::GoalPause)
        ));
    }

    #[test]
    fn ctrl_t_inside_questionnaire_still_begins_chat() {
        let mut fixture = Fixture::new();
        draw_surface_fixture(&mut fixture, 160, 40);
        fixture.state.update(TuiEvent::UserInputRequested {
            key: TuiInteractionKey::new(
                orca_core::cancel::OperationIdAllocator::new().allocate(),
                "questionnaire",
                TuiInteractionKind::UserInput,
            ),
            questionnaire: crate::protocol::TuiUserInputQuestionnaire::single(
                "Choose one",
                vec!["Yes".into()],
            ),
        });
        console_key(&mut fixture, 't');
        assert!(fixture.state.console.is_none());
        assert!(matches!(
            fixture.state.user_input_dialog.as_ref().unwrap().mode(),
            crate::user_input_dialog::UserInputDialogMode::Chat { .. }
        ));
    }

    #[test]
    fn ctrl_t_toggles_while_preserving_the_transcript_search() {
        let mut fixture = Fixture::new();
        draw_surface_fixture(&mut fixture, 160, 40);
        console_key(&mut fixture, 'f');
        surface_key(&mut fixture, KeyCode::Char('x'), KeyModifiers::NONE);
        for open in [true, false] {
            console_key(&mut fixture, 't');
            assert_eq!(fixture.state.console.is_some(), open);
            assert!(fixture.state.transcript.search.open);
            assert_eq!(fixture.state.transcript.search.query(), "x");
        }
    }

    #[test]
    fn ctrl_t_after_shrinking_leaves_console_mode() {
        let mut fixture = Fixture::new();
        draw_surface_fixture(&mut fixture, 160, 40);
        console_key(&mut fixture, 't');
        draw_surface_fixture(&mut fixture, 90, 30);
        let messages = fixture.state.transcript.messages.len();
        console_key(&mut fixture, 't');
        assert!(fixture.state.console.is_none());
        assert_eq!(fixture.state.transcript.messages.len(), messages);
        draw_surface_fixture(&mut fixture, 160, 40);
        assert_eq!(
            fixture.state.console_layout(),
            crate::console::ConsoleLayout::Off
        );
    }

    #[test]
    fn ctrl_t_after_shrinking_leaves_console_mode_with_an_open_help_panel() {
        let mut fixture = console_threads_fixture();
        draw_surface_fixture(&mut fixture, 160, 40);
        console_key(&mut fixture, 't');
        surface_key(&mut fixture, KeyCode::F(1), KeyModifiers::NONE);
        draw_surface_fixture(&mut fixture, 90, 30);
        let messages = fixture.state.transcript.messages.len();
        console_key(&mut fixture, 't');
        assert!(fixture.state.console.is_none());
        assert_eq!(fixture.state.transcript.messages.len(), messages);
        assert_eq!(
            fixture.state.command_surface.as_ref().unwrap().kind,
            SurfaceKind::Help
        );
        draw_surface_fixture(&mut fixture, 160, 40);
        assert!(!fixture.state.command_surface.as_ref().unwrap().painted_page);
    }

    #[test]
    fn ctrl_t_on_a_small_terminal_leaves_one_line() {
        let mut fixture = Fixture::new();
        draw_surface_fixture(&mut fixture, 90, 30);
        let count = fixture.state.transcript.messages.len();
        console_key(&mut fixture, 't');
        assert!(fixture.state.console.is_none());
        assert_eq!(fixture.state.transcript.messages.len(), count + 1);
        assert_eq!(
            crate::test_support::last_notice(&fixture.state),
            Some("The console needs at least 100 columns and 24 rows.")
        );
    }

    #[test]
    fn ctrl_o_in_a_panel_opens_the_console_with_the_same_surface() {
        let mut fixture = mcp_surface_fixture();
        draw_surface_fixture(&mut fixture, 160, 40);
        for key in ['f', 'i', 'l'] {
            surface_key(&mut fixture, KeyCode::Char(key), KeyModifiers::NONE);
        }
        let before = fixture.state.command_surface.as_ref().unwrap();
        let selection = (before.selected, before.tab);
        assert_eq!(before.query, "fil");
        for open in [true, false] {
            console_key(&mut fixture, 'o');
            assert_eq!(fixture.state.console.is_some(), open);
            let surface = fixture.state.command_surface.as_ref().unwrap();
            assert_eq!(surface.query, "fil");
            assert_eq!((surface.selected, surface.tab), selection);
        }
        draw_surface_fixture(&mut fixture, 90, 30);
        console_key(&mut fixture, 'o');
        assert!(fixture.state.console.is_none());
        assert_eq!(
            fixture
                .state
                .command_surface
                .as_ref()
                .unwrap()
                .notice
                .as_deref(),
            Some("The console needs at least 100 columns and 24 rows.")
        );
    }

    #[test]
    fn console_chords_in_compacting_and_a_plain_input_request() {
        for compacting in [false, true] {
            let mut fixture = Fixture::new();
            if compacting {
                fixture.state.status = AppStatus::Compacting;
            } else {
                fixture.state.update(TuiEvent::UserInputRequested {
                    key: TuiInteractionKey::new(
                        orca_core::cancel::OperationIdAllocator::new().allocate(),
                        "question",
                        TuiInteractionKind::UserInput,
                    ),
                    questionnaire: crate::protocol::TuiUserInputQuestionnaire::single(
                        "Type a response",
                        vec![],
                    ),
                });
                assert!(fixture.state.user_input_dialog.is_none());
                assert_eq!(fixture.state.status, AppStatus::WaitingUserInput);
            }
            draw_surface_fixture(&mut fixture, 160, 40);
            console_key(&mut fixture, 't');
            assert!(fixture.state.console.is_some());
            draw_surface_fixture(&mut fixture, 160, 40);
            console_key(&mut fixture, 'o');
            assert!(fixture.state.console.is_some());
            console_key(&mut fixture, 't');
            assert!(fixture.state.console.is_none());
            assert!(fixture.action_rx.is_empty());
        }
    }

    #[test]
    fn mcp_test_helper_sends_the_actual_console_chord() {
        let mut fixture = mcp_surface_fixture();
        draw_surface_fixture(&mut fixture, 160, 40);
        crate::test_support::press_in_mcp_panel(&mut fixture.state, KeyCode::Char('o'));
        assert!(fixture.state.console.is_some());
    }

    #[test]
    fn ctrl_o_draws_each_layout_without_losing_the_in_progress_mcp_form() {
        let mut fixture = mcp_surface_fixture();
        draw_surface_fixture(&mut fixture, 160, 40);
        surface_key(&mut fixture, KeyCode::Down, KeyModifiers::NONE);
        surface_key(&mut fixture, KeyCode::Enter, KeyModifiers::NONE);
        route_surface_event(&mut fixture, Event::Paste("notes".into()));
        surface_key(&mut fixture, KeyCode::Tab, KeyModifiers::NONE);
        let (tab, selected, focus) = {
            let surface = fixture.state.command_surface.as_ref().unwrap();
            (
                surface.tab,
                surface.selected,
                surface.form.as_ref().unwrap().focus,
            )
        };
        assert!(tab > 0 || selected > 0);
        for open in [true, false] {
            console_key(&mut fixture, 'o');
            draw_surface_fixture(&mut fixture, 160, 40);
            assert_eq!(fixture.state.console.is_some(), open);
            let surface = fixture.state.command_surface.as_ref().unwrap();
            let form = surface.form.as_ref().unwrap();
            assert_eq!(
                (surface.tab, surface.selected, form.focus),
                (tab, selected, focus)
            );
            assert!(
                matches!(&form.fields[0].kind, crate::command_surface::FormFieldKind::Text { value, .. } if value == "notes")
            );
        }
    }

    #[test]
    fn ctrl_o_during_small_screen_fallback_keeps_the_console_open() {
        let mut fixture = mcp_surface_fixture();
        draw_surface_fixture(&mut fixture, 160, 40);
        route_surface_event(&mut fixture, Event::Paste("fil".into()));
        console_key(&mut fixture, 'o');
        route_surface_event(&mut fixture, Event::Resize(90, 30));
        assert_eq!(
            fixture.state.console_layout(),
            crate::console::ConsoleLayout::Off
        );
        draw_surface_fixture(&mut fixture, 90, 30);
        console_key(&mut fixture, 'o');
        let surface = fixture.state.command_surface.as_ref().unwrap();
        assert_eq!(
            surface.notice.as_deref(),
            Some(crate::console::CONSOLE_TOO_SMALL)
        );
        assert!(fixture.state.console.is_some());
        assert_eq!(surface.query, "fil");

        route_surface_event(&mut fixture, Event::Resize(160, 40));
        let frame = draw_surface_fixture(&mut fixture, 160, 40);
        assert!(frame.contains("Ctrl+O to shrink"), "{frame}");
        assert!(
            !frame.contains(crate::console::CONSOLE_TOO_SMALL),
            "{frame}"
        );
        assert_eq!(fixture.state.command_surface.as_ref().unwrap().query, "fil");
    }

    #[test]
    fn panel_hints_offer_ctrl_o_only_when_the_console_fits() {
        let mut fixture = Fixture::new();
        surface_key(&mut fixture, KeyCode::F(1), KeyModifiers::NONE);
        assert!(
            draw_surface_fixture(&mut fixture, 120, 34)
                .lines()
                .any(|line| line.ends_with("Ctrl+O to expand"))
        );
        assert!(!draw_surface_fixture(&mut fixture, 90, 30).contains("Ctrl+O to expand"));
    }

    fn console_conversation_fixture() -> Fixture {
        use crate::transcript_state::ChatMessage;
        use orca_core::plan_types::{PlanItem, PlanStatus};

        let mut fixture = usage_fixture();
        fixture.state.push_message(ChatMessage::User(
            "Read the todo tests and suggest a regression case.".into(),
        ));
        fixture.state.push_message(ChatMessage::ToolCall {
            id: "read".into(),
            name: "read_file".into(),
            target: Some("tests/test_todo.py".into()),
            status: "completed".into(),
            output: Some("def test_complete():\n    assert complete(todo).done".into()),
            diff: None,
            kind: None,
            expanded: true,
        });
        fixture.state.push_message(ChatMessage::Assistant(
            "Completing a finished todo should keep it done.".into(),
        ));
        fixture.state.apply_plan_update(
            None,
            vec![
                PlanItem {
                    step: "Read the todo tests".into(),
                    status: PlanStatus::Completed,
                },
                PlanItem {
                    step: "Add a regression case".into(),
                    status: PlanStatus::InProgress,
                },
            ],
        );
        let task = serde_json::from_value(serde_json::json!({
            "id": "reviewer", "type": "subagent", "status": "running",
            "description": "Review the test case", "createdAtMs": 0,
            "subagentChildThreadId": "reviewer-thread", "subagentTurn": 1, "publicationRevision": 7,
        }))
        .unwrap();
        fixture.state.replace_workflow_tasks_for_test(vec![task]);
        fixture.textarea.insert_str(
            "Add the regression case and check that it passes when the todo is already complete.",
        );
        fixture
    }

    #[test]
    fn console_center_hit_targets_follow_the_composer_and_surface() {
        let mut fixture = console_conversation_fixture();
        draw_surface_fixture(&mut fixture, 160, 40);
        console_key(&mut fixture, 't');
        draw_surface_fixture(&mut fixture, 160, 40);
        let composer = fixture.state.viewport.input_area.unwrap();
        assert_eq!((composer.x, composer.width), (35, 77));
        route_surface_event(&mut fixture, mouse_down(composer.x + 5, composer.y + 1));
        assert!(fixture.state.viewport.composer_mouse_selecting);
        submit_slash(&mut fixture, "/mcp");
        draw_surface_fixture(&mut fixture, 160, 40);
        let geometry = fixture.state.surface_geometry.as_ref().unwrap();
        let area = fixture.state.painted_surface_area.unwrap();
        assert_eq!((area.x, area.width), (35, 77));
        assert!((area.y..area.bottom()).any(|row| {
            surface_hit_index(geometry, 35, row).is_some()
                && surface_hit_index(geometry, 34, row).is_none()
        }));
    }

    #[test]
    fn console_center_clicks_do_not_open_hidden_activity_rows() {
        let mut fixture = console_conversation_fixture();
        draw_surface_fixture(&mut fixture, 77, 39);
        let activity_rows: Vec<_> = fixture
            .state
            .agent_hit_areas
            .iter()
            .map(|hit| 1 + hit.rect.y)
            .collect();
        assert!(activity_rows.len() >= 2);
        draw_surface_fixture(&mut fixture, 160, 40);
        console_key(&mut fixture, 't');
        draw_surface_fixture(&mut fixture, 160, 40);
        for row in activity_rows {
            route_surface_event(&mut fixture, mouse_down(40, row));
        }
        assert!(fixture.state.command_surface.is_none());
        assert!(fixture.state.conversation_target().task_id().is_none());
        assert!(fixture.action_rx.try_recv().is_err());
        assert!(fixture.state.agent_hit_areas.is_empty());
    }

    fn assert_console_keeps_foreground_activity(width: u16, height: u16) {
        let mut fixture = console_conversation_fixture();
        fixture.state.status = AppStatus::Running;
        draw_surface_fixture(&mut fixture, width, height);
        console_key(&mut fixture, 't');
        let frame = draw_surface_fixture(&mut fixture, width, height);
        let composer = fixture.state.viewport.input_area.unwrap();
        let activity = frame.lines().nth(usize::from(composer.y - 1)).unwrap();
        assert!(activity.contains("Running 0s · writing"), "{frame}");
        assert!(!frame.contains("Agents 1 active"), "{frame}");
        assert!(fixture.state.agent_hit_areas.is_empty());
    }

    #[test]
    fn three_column_console_keeps_foreground_activity() {
        assert_console_keeps_foreground_activity(160, 40);
    }

    #[test]
    fn two_column_console_keeps_foreground_activity() {
        assert_console_keeps_foreground_activity(120, 34);
    }

    #[test]
    fn console_main_activity_row_returns_from_child_to_main() {
        let mut fixture = console_conversation_fixture();
        fixture.state.update(TuiEvent::ChildFocusChanged {
            task_id: Some("reviewer".into()),
        });
        fixture.state.main_behind_child = Some(crate::types::SideParentStatus::Running);
        draw_surface_fixture(&mut fixture, 160, 40);
        console_key(&mut fixture, 't');
        let frame = draw_surface_fixture(&mut fixture, 160, 40);
        let row = frame
            .lines()
            .position(|line| line.contains("Main is running · Esc return"))
            .unwrap_or_else(|| panic!("missing main activity row\n{frame}"));
        let center = fixture.state.viewport.stack_area.unwrap();
        route_surface_event(&mut fixture, mouse_down(center.x + 4, row as u16));
        assert!(matches!(
            fixture.action_rx.try_recv(),
            Ok(UserAction::ReturnToParentThread)
        ));
    }

    #[test]
    fn console_shows_the_next_alarm_on_main() {
        let mut fixture = console_conversation_fixture();
        let now = 1_800_000_000_000;
        fixture.state.alarm_now_ms = Some(Box::new(move || Some(now)));
        fixture
            .state
            .update(TuiEvent::AlarmsUpdated(Some(orca_runtime::AlarmsView {
                alarms: vec![orca_runtime::Alarm {
                    id: "a1".into(),
                    note: "Review the build".into(),
                    set_at_ms: now,
                    due_at_ms: now + 120_000,
                }],
                ..Default::default()
            })));
        draw_surface_fixture(&mut fixture, 160, 40);
        console_key(&mut fixture, 't');
        let frame = draw_surface_fixture(&mut fixture, 160, 40);
        assert!(
            frame
                .lines()
                .any(|line| line.contains('◷') && line.contains("Review the build")),
            "{frame}"
        );
    }

    fn assert_console_overview_lists_agents(width: u16, height: u16, overview_over_center: bool) {
        let mut fixture = console_conversation_fixture();
        let ordinary = draw_surface_fixture(&mut fixture, width, height);
        assert!(ordinary.contains("Agents 1 active"), "{ordinary}");
        assert!(
            ordinary.contains("Review the test case · running"),
            "{ordinary}"
        );

        console_key(&mut fixture, 't');
        let buffer = draw_fixture_buffer(&mut fixture, width, height);
        let area = fixture.state.viewport.stack_area.unwrap();
        let center = (area.y..area.bottom())
            .map(|row| {
                (area.x..area.right())
                    .map(|column| buffer[(column, row)].symbol())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n");
        if overview_over_center {
            surface_key(&mut fixture, KeyCode::Tab, KeyModifiers::NONE);
        }
        let overview = draw_surface_fixture(&mut fixture, width, height);
        assert!(overview.contains("Subagents · 1"), "{overview}");
        assert!(
            overview.contains("Review the test case · running"),
            "{overview}"
        );
        assert!(!center.contains("Agents 1 active"), "{center}");
        assert!(!center.contains("Review the test case"), "{center}");
        assert!(center.contains("→ Add a regression case"), "{center}");

        console_key(&mut fixture, 't');
        let ordinary = draw_surface_fixture(&mut fixture, width, height);
        assert!(ordinary.contains("Agents 1 active"), "{ordinary}");
    }

    #[test]
    fn three_column_console_lists_agents_in_overview() {
        assert_console_overview_lists_agents(160, 40, false);
    }

    #[test]
    fn two_column_console_lists_agents_in_overview() {
        assert_console_overview_lists_agents(120, 34, true);
    }

    fn assert_tasks_slash_selects_overview_rows(width: u16, height: u16) {
        use crate::console::{ConsoleFocus, DetailsTab};

        for (section, selected) in [
            (Some("Background tasks"), "› ▾ Background tasks · 1"),
            (Some("Subagents"), "› ▾ Subagents · 1"),
            (None, "› Review ·"),
        ] {
            let mut fixture = console_conversation_fixture();
            if section == Some("Background tasks") {
                let mut tasks = fixture.state.workflow_tasks().to_vec();
                tasks.push(
                    serde_json::from_value(serde_json::json!({
                        "id": "workflow", "type": "workflow", "status": "running",
                        "description": "Background workflow", "createdAtMs": 1,
                    }))
                    .unwrap(),
                );
                fixture.state.replace_workflow_tasks_for_test(tasks);
            } else if section.is_none() {
                fixture.state.replace_workflow_tasks_for_test(Vec::new());
            }

            draw_surface_fixture(&mut fixture, width, height);
            console_key(&mut fixture, 't');
            focus_overview(&mut fixture);
            let frame = draw_surface_fixture(&mut fixture, width, height);
            let step = if let Some(section) = section {
                let row = frame
                    .lines()
                    .position(|line| line.contains(&format!("▾ {section} · 1")))
                    .expect("section is initially expanded");
                let area = fixture
                    .state
                    .console
                    .as_ref()
                    .unwrap()
                    .details_area
                    .unwrap();
                route_surface_event(&mut fixture, mouse_down(area.x + 1, row as u16));
                assert!(
                    draw_surface_fixture(&mut fixture, width, height)
                        .contains(&format!("▸ {section} · 1"))
                );
                -1
            } else {
                1
            };
            crate::console::overview::move_selection(&mut fixture.state, step);
            // Start in the composer with a different details page open.
            let console = fixture.state.console.as_mut().unwrap();
            console.focus = ConsoleFocus::Center;
            console.details_tab = DetailsTab::Usage;

            fixture.textarea = TextArea::new(vec!["/tasks".into()]);
            surface_key(&mut fixture, KeyCode::Enter, KeyModifiers::NONE);

            let console = fixture.state.console.as_ref().unwrap();
            assert_eq!(console.focus, ConsoleFocus::Details, "{section:?}");
            assert_eq!(console.details_tab, DetailsTab::Overview);
            let frame = draw_surface_fixture(&mut fixture, width, height);
            assert!(frame.contains(selected), "{frame}");
            assert!(!fixture.state.tasks_dock_expanded);
        }
    }

    #[test]
    fn tasks_slash_selects_overview_rows_in_three_columns() {
        assert_tasks_slash_selects_overview_rows(160, 40);
    }

    #[test]
    fn tasks_slash_selects_overview_rows_in_two_columns() {
        assert_tasks_slash_selects_overview_rows(120, 34);
    }

    #[test]
    fn conversation_preview_hides_activity_rows_even_with_console_layout_off() {
        let mut fixture = console_threads_fixture();
        click_console_row(&mut fixture, "Saved parser tests", 2);
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(90, 30)).unwrap();
        terminal
            .draw(|frame| {
                fixture.state.viewport.frame_area = Some(frame.area());
                crate::ui::render_conversation_stack(
                    frame,
                    frame.area(),
                    &mut fixture.state,
                    &fixture.textarea,
                    &fixture.theme,
                    crate::ui::StackOptions {
                        status_line: false,
                        option_row: true,
                    },
                );
            })
            .unwrap();
        assert_eq!(
            fixture.state.console_layout(),
            crate::console::ConsoleLayout::Off
        );
        assert!(
            fixture
                .state
                .console
                .as_ref()
                .unwrap()
                .preview
                .area
                .is_some()
        );
        assert!(fixture.state.agent_hit_areas.is_empty());
    }

    #[test]
    fn console_center_keeps_the_running_plan_step_and_queued_preview() {
        let mut fixture = console_conversation_fixture();
        let queued = crate::queued_input::QueuedUserMessage::from_composer(
            "Check the results next".into(),
            Vec::new(),
            orca_runtime::mentions::MentionBindings::default(),
        )
        .unwrap();
        fixture.state.enqueue_user_message(queued).unwrap();
        for (width, height) in [(160, 40), (120, 34)] {
            draw_surface_fixture(&mut fixture, width, height);
            console_key(&mut fixture, 't');
            let frame = draw_surface_fixture(&mut fixture, width, height);
            assert!(frame.contains("→ Add a regression case"), "{frame}");
            assert!(frame.contains("Queued 1"), "{frame}");
            assert!(frame.contains("Check the results next"), "{frame}");
            console_key(&mut fixture, 't');
        }
    }

    #[test]
    fn conversation_stack_in_a_rect_matches_the_full_frame_view() {
        let mut fixture = console_conversation_fixture();
        fixture.state.replace_workflow_tasks_for_test(vec![]);
        let full = draw_fixture_buffer(&mut fixture, 77, 39);
        draw_fixture_buffer(&mut fixture, 160, 40);
        console_key(&mut fixture, 't');
        let console = draw_fixture_buffer(&mut fixture, 160, 40);
        for y in 0..38 {
            for x in 0..77 {
                assert_eq!(full[(x, y)], console[(35 + x, 1 + y)], "center at {x},{y}");
            }
        }
    }

    fn console_threads_fixture() -> Fixture {
        use crate::session_catalog::SessionCatalog;
        let mut fixture = console_conversation_fixture();
        fixture.state.workspace_path = "/work/demo-app".into();
        fixture.state.replace_session_identity_for_test(
            Some("current".into()),
            Some("Current conversation".into()),
        );
        let mut page = paged_sessions(
            &[
                ("other", "/work/tools"),
                ("current", "/work/demo-app"),
                ("saved", "/work/demo-app"),
                ("saved-child", "/work/demo-app"),
            ],
            None,
            true,
        );
        let now = chrono::Utc::now();
        for (session, title) in page.sessions.iter_mut().zip([
            "Other project task",
            "Current conversation",
            "Saved parser tests",
            "Saved helper",
        ]) {
            session.title = title.into();
            session.updated_at = now - chrono::TimeDelta::minutes(5);
            session.model = Some("deepseek-flash".into());
        }
        page.sessions[3].parent_id = Some("saved".into());
        draw_surface_fixture(&mut fixture, 160, 40);
        console_key(&mut fixture, 't');
        fixture.state.console.as_mut().unwrap().threads.catalog = Some(SessionCatalog::from_page(
            &fixture.state.workspace_path,
            page,
        ));
        draw_surface_fixture(&mut fixture, 160, 40);
        surface_key(&mut fixture, KeyCode::Tab, KeyModifiers::NONE);
        surface_key(&mut fixture, KeyCode::Tab, KeyModifiers::NONE);
        fixture
    }

    #[test]
    fn large_threads_catalog_reuses_its_rows_for_end_and_streaming() {
        let mut fixture = console_threads_fixture();
        let workspace = fixture.state.workspace_path.clone();
        let names: Vec<_> = (0..5000)
            .map(|index| format!("thread-{index:04}"))
            .collect();
        let sessions: Vec<_> = names
            .iter()
            .map(|id| (id.as_str(), workspace.as_str()))
            .collect();
        let page = paged_sessions(&sessions, None, true);
        fixture.state.console.as_mut().unwrap().threads.catalog = Some(
            crate::session_catalog::SessionCatalog::from_page(&workspace, page),
        );
        draw_surface_fixture(&mut fixture, 160, 40);
        let builds = |fixture: &Fixture| {
            fixture
                .state
                .console
                .as_ref()
                .unwrap()
                .threads
                .projection_builds
                .get()
        };
        let before = builds(&fixture);
        surface_key(&mut fixture, KeyCode::End, KeyModifiers::NONE);
        let end = draw_surface_fixture(&mut fixture, 160, 40);
        assert!(
            end.contains("› Usage") && end.contains("thread-4999"),
            "{end}"
        );
        fixture.state.update(TuiEvent::TurnStarted {
            started_at_ms: None,
            turn: 1,
            task: None,
        });
        fixture
            .state
            .update(TuiEvent::MessageDelta("Streaming answer".into()));
        let streamed = draw_surface_fixture(&mut fixture, 160, 40);
        assert!(streamed.contains("› Usage"), "{streamed}");
        assert_eq!(
            builds(&fixture),
            before,
            "stable inputs reuse the row projection"
        );
    }

    #[test]
    fn threads_catalog_reads_on_a_worker_while_the_console_can_draw() {
        let mut fixture = Fixture::new();
        let (events, results) = mpsc::unbounded();
        fixture.state.console_event_tx = Some(events);
        let (release, proceed) = mpsc::bounded(1);
        crate::console::catalog_loading::with_catalog_loader(
            move |workspace, offset, _| {
                assert_eq!(offset, 0);
                assert_eq!(
                    std::thread::current().name(),
                    Some("orca-tui-threads-catalog")
                );
                proceed
                    .recv_timeout(std::time::Duration::from_secs(2))
                    .unwrap();
                Ok(paged_sessions(
                    &[("Loaded saved thread", workspace)],
                    None,
                    true,
                ))
            },
            || {
                draw_surface_fixture(&mut fixture, 160, 40);
                console_key(&mut fixture, 't');
                let frame = draw_surface_fixture(&mut fixture, 160, 40);
                assert!(frame.contains("New thread"));
                assert!(!frame.contains("Loaded saved thread"));
                release.send(()).unwrap();
            },
        );
        fixture.state.update(
            results
                .recv_timeout(std::time::Duration::from_secs(2))
                .unwrap(),
        );
        assert!(draw_surface_fixture(&mut fixture, 160, 40).contains("Loaded saved thread"));
    }

    #[test]
    fn reopening_threads_waits_for_the_catalog_reader_and_uses_latest_query() {
        let mut fixture = Fixture::new();
        let (events, results) = mpsc::unbounded();
        fixture.state.console_event_tx = Some(events);
        let (reads, requests) = mpsc::unbounded();
        let (release, proceed) = mpsc::unbounded();
        let timeout = Duration::from_secs(2);
        crate::console::catalog_loading::with_catalog_loader(
            move |workspace, _, query| {
                reads.send(query.map(str::to_owned)).unwrap();
                proceed.recv_timeout(timeout).ok();
                Ok(paged_sessions(
                    &[(query.unwrap_or("old"), workspace)],
                    None,
                    true,
                ))
            },
            || {
                draw_surface_fixture(&mut fixture, 160, 40);
                console_key(&mut fixture, 't');
                draw_surface_fixture(&mut fixture, 160, 40);
                assert_eq!(requests.recv_timeout(timeout).unwrap(), None);
                console_key(&mut fixture, 't');
                console_key(&mut fixture, 't');
                draw_surface_fixture(&mut fixture, 160, 40);
                submit_slash(&mut fixture, "/resume intermediate");
                crate::console::actions::set_threads_query(&mut fixture.state, "latest".into());
                assert_eq!(
                    requests.recv_timeout(Duration::from_millis(50)),
                    Err(mpsc::RecvTimeoutError::Timeout)
                );
                release.send(()).unwrap();
                fixture.state.update(results.recv_timeout(timeout).unwrap());
                assert_eq!(
                    requests.recv_timeout(timeout).unwrap().as_deref(),
                    Some("latest")
                );
                release.send(()).unwrap();
                fixture.state.update(results.recv_timeout(timeout).unwrap());
                let frame = draw_surface_fixture(&mut fixture, 160, 40);
                assert!(frame.contains("› latest"), "{frame}");
                assert!(requests.is_empty());
            },
        );
    }

    #[test]
    fn threads_discards_a_browse_page_received_during_empty_search() {
        let mut fixture = Fixture::new();
        let (events, results) = mpsc::unbounded();
        fixture.state.console = Some(Default::default());
        fixture.state.console_event_tx = Some(events);
        let timeout = Duration::from_secs(2);
        let titles = std::sync::Mutex::new(
            ["First browse page", "Search page", "Restored browse page"].into_iter(),
        );
        crate::console::catalog_loading::with_catalog_loader(
            move |workspace, _, query| {
                assert_eq!(query, None);
                let title = titles.lock().unwrap().next().unwrap();
                Ok(paged_sessions(&[(title, workspace)], None, true))
            },
            || {
                crate::console::catalog_loading::request(&mut fixture.state, false);
                crate::console::actions::begin_threads_search(&mut fixture.state);
                fixture.state.update(results.recv_timeout(timeout).unwrap());
                let threads = &fixture.state.console.as_ref().unwrap().threads;
                assert!(threads.catalog.is_none());
                assert!(threads.search.as_ref().unwrap().catalog.is_none());

                fixture.state.update(results.recv_timeout(timeout).unwrap());
                assert!(draw_surface_fixture(&mut fixture, 160, 40).contains("Search page"));
                crate::console::actions::leave_search_mode(&mut fixture.state);
                fixture.state.update(results.recv_timeout(timeout).unwrap());
                assert!(
                    draw_surface_fixture(&mut fixture, 160, 40).contains("Restored browse page")
                );
            },
        );
    }

    #[test]
    fn threads_discards_a_page_from_a_closed_search_with_the_same_query() {
        let mut fixture = Fixture::new();
        let (events, results) = mpsc::unbounded();
        fixture.state.console = Some(Default::default());
        fixture.state.console_event_tx = Some(events);
        let timeout = Duration::from_secs(2);
        let titles =
            std::sync::Mutex::new(["login before closing", "login after reopening"].into_iter());
        crate::console::catalog_loading::with_catalog_loader(
            move |workspace, _, query| {
                assert_eq!(query, Some("login"));
                let title = titles.lock().unwrap().next().unwrap();
                Ok(paged_sessions(&[(title, workspace)], None, true))
            },
            || {
                crate::console::actions::set_threads_query(&mut fixture.state, "login".into());
                crate::console::actions::leave_search_mode(&mut fixture.state);
                crate::console::actions::set_threads_query(&mut fixture.state, "login".into());
                fixture.state.update(results.recv_timeout(timeout).unwrap());
                let threads = &fixture.state.console.as_ref().unwrap().threads;
                assert!(threads.search.as_ref().unwrap().catalog.is_none());

                fixture.state.update(results.recv_timeout(timeout).unwrap());
                let frame = draw_surface_fixture(&mut fixture, 160, 40);
                assert!(frame.contains("login after reopening"), "{frame}");
            },
        );
    }

    #[test]
    fn threads_refreshes_an_empty_query_result_after_backfill() {
        let mut fixture = Fixture::new();
        let (events, results) = mpsc::unbounded();
        fixture.state.console_event_tx = Some(events);
        let (release, proceed) = mpsc::bounded(1);
        let (reads, queries) = mpsc::unbounded();
        let first_read = std::sync::atomic::AtomicBool::new(true);
        crate::console::catalog_loading::with_catalog_loader(
            move |workspace, offset, query| {
                assert_eq!(offset, 0);
                reads.send(query.map(str::to_owned)).unwrap();
                let page = if first_read.swap(false, std::sync::atomic::Ordering::Relaxed) {
                    paged_sessions(&[], Some(0), false)
                } else {
                    proceed
                        .recv_timeout(std::time::Duration::from_secs(2))
                        .unwrap();
                    paged_sessions(&[("needle in history", workspace)], None, true)
                };
                Ok(page)
            },
            || {
                fixture.state.console = Some(Default::default());
                crate::console::actions::start_resume_search(&mut fixture.state, "needle".into());
                let timeout = std::time::Duration::from_secs(2);
                fixture.state.update(results.recv_timeout(timeout).unwrap());
                assert_eq!(
                    queries.recv_timeout(timeout).unwrap().as_deref(),
                    Some("needle")
                );
                assert!(
                    !fixture
                        .state
                        .console
                        .as_ref()
                        .unwrap()
                        .threads
                        .visible_catalog()
                        .unwrap()
                        .backfill_complete()
                );
                release.send(()).unwrap();
                fixture
                    .state
                    .update(results.recv_timeout(timeout).expect("backfill refresh"));
                assert_eq!(
                    queries.recv_timeout(timeout).unwrap().as_deref(),
                    Some("needle")
                );
                let catalog = fixture
                    .state
                    .console
                    .as_ref()
                    .unwrap()
                    .threads
                    .visible_catalog()
                    .unwrap();
                assert!(catalog.backfill_complete());
                assert_eq!(catalog.sessions()[0].title, "needle in history");
                let selection = &fixture.state.console.as_ref().unwrap().threads.selected_id;
                let identity =
                    crate::session_picker_actions::session_catalog_identity(&catalog.sessions()[0]);
                assert!(
                    matches!(selection, Some(crate::console::threads::RowIdentity::Saved(id)) if id == identity)
                );
            },
        );
    }

    #[test]
    fn threads_ctrl_r_retries_the_same_catalog_query_after_a_failure() {
        let mut fixture = console_threads_fixture();
        let (events, results) = mpsc::unbounded();
        fixture.state.console_event_tx = Some(events);
        let timeout = std::time::Duration::from_secs(2);
        let first = std::sync::atomic::AtomicBool::new(true);
        crate::console::catalog_loading::with_catalog_loader(
            move |workspace, offset, query| {
                assert_eq!((offset, query), (0, Some("retry")));
                if first.swap(false, std::sync::atomic::Ordering::Relaxed) {
                    Err(io::Error::other("offline index"))
                } else {
                    Ok(paged_sessions(&[("retry result", workspace)], None, true))
                }
            },
            || {
                route_surface_event(&mut fixture, Event::Paste("retry".into()));
                fixture.state.update(results.recv_timeout(timeout).unwrap());
                let frame = draw_surface_fixture(&mut fixture, 160, 40);
                assert!(
                    frame.contains("Could not load saved") && frame.contains("Ctrl+R to retry."),
                    "{frame}"
                );
                console_key(&mut fixture, 'r');
                fixture.state.update(
                    results
                        .recv_timeout(timeout)
                        .expect("retry of the current query"),
                );
                let frame = draw_surface_fixture(&mut fixture, 160, 40);
                assert!(
                    frame.contains("retry result") && !frame.contains("Ctrl+R to retry."),
                    "{frame}"
                );
            },
        );
    }

    #[test]
    fn threads_navigation_near_the_catalog_end_reads_page_two_on_the_worker() {
        use crate::console::ConsoleFocus;
        use crate::console::threads::{ConsoleEntry, RowIdentity};
        let timeout = std::time::Duration::from_secs(2);
        for key in [KeyCode::End, KeyCode::PageDown, KeyCode::Up] {
            let mut fixture = Fixture::new();
            let (events, results) = mpsc::unbounded();
            fixture.state.console_event_tx = Some(events);
            let (reads, offsets) = mpsc::unbounded();
            let mut console = crate::console::ConsoleState {
                focus: ConsoleFocus::Threads,
                ..Default::default()
            };
            // Up crosses into the final catalog row from the first entry.
            if key == KeyCode::Up {
                console.threads.selected_id =
                    Some(RowIdentity::Entry(ConsoleEntry::GoalsWorkflows));
            }
            fixture.state.console = Some(console);
            crate::console::catalog_loading::with_catalog_loader(
                move |workspace, offset, _| {
                    assert_eq!(
                        std::thread::current().name(),
                        Some("orca-tui-threads-catalog")
                    );
                    reads.send(offset).unwrap();
                    let page = if offset == 0 {
                        paged_sessions(&[("Page one thread", workspace)], Some(1), true)
                    } else {
                        paged_sessions(&[("Page two thread", workspace)], None, true)
                    };
                    Ok(page)
                },
                || {
                    draw_surface_fixture(&mut fixture, 160, 40);
                    fixture
                        .state
                        .update(results.recv_timeout(timeout).expect("first page"));
                    draw_surface_fixture(&mut fixture, 160, 40);
                    assert_eq!(offsets.recv_timeout(timeout).unwrap(), 0);
                    surface_key(&mut fixture, key, KeyModifiers::NONE);
                    fixture.state.update(
                        results
                            .recv_timeout(timeout)
                            .unwrap_or_else(|_| panic!("{key:?} requests page two")),
                    );
                    assert_eq!(offsets.recv_timeout(timeout).unwrap(), 1);
                    let threads = &fixture.state.console.as_ref().unwrap().threads;
                    let catalog = threads.catalog.as_ref().unwrap();
                    assert_eq!(
                        catalog
                            .sessions()
                            .iter()
                            .map(|session| session.title.as_str())
                            .collect::<Vec<_>>(),
                        ["Page one thread", "Page two thread"]
                    );
                },
            );
        }
    }

    #[test]
    fn threads_refresh_preserves_the_selection_on_an_already_loaded_later_page() {
        let mut fixture = console_threads_fixture();
        let (events, results) = mpsc::unbounded();
        fixture.state.console_event_tx = Some(events);
        let timeout = Duration::from_secs(2);
        crate::console::catalog_loading::with_catalog_loader(
            |workspace, offset, _| match offset {
                0 => Ok(paged_sessions(&[("first page", workspace)], Some(1), true)),
                1 => Ok(paged_sessions(&[("second page", workspace)], None, true)),
                _ => panic!("unexpected offset {offset}"),
            },
            || {
                draw_surface_fixture(&mut fixture, 160, 40);
                fixture.state.update(results.recv_timeout(timeout).unwrap());
                draw_surface_fixture(&mut fixture, 160, 40);
                surface_key(&mut fixture, KeyCode::End, KeyModifiers::NONE);
                fixture.state.update(results.recv_timeout(timeout).unwrap());
                fixture.state.console.as_mut().unwrap().threads.selected_id = Some(
                    crate::console::threads::RowIdentity::Saved("second page".into()),
                );
                assert!(draw_surface_fixture(&mut fixture, 160, 40).contains("› second page"));
                fixture.state.update(TuiEvent::SavedSessionsUpdated {
                    sessions: vec![],
                    next_offset: None,
                    backfill_complete: true,
                    notice: "Saved catalog changed".into(),
                });
                fixture.state.update(results.recv_timeout(timeout).unwrap());
                let refreshed = draw_surface_fixture(&mut fixture, 160, 40);
                assert!(refreshed.contains("› second page"), "{refreshed}");
            },
        );
    }

    #[test]
    fn threads_keeps_the_current_project_header_selected_and_collapsed_after_loading() {
        let workspace = tempfile::tempdir().unwrap();
        let mut fixture = Fixture::new();
        fixture.state.workspace_path = workspace.path().display().to_string();
        draw_surface_fixture(&mut fixture, 160, 40);
        console_key(&mut fixture, 't');
        fixture.state.console.as_mut().unwrap().focus = crate::console::ConsoleFocus::Threads;
        surface_key(&mut fixture, KeyCode::Down, KeyModifiers::NONE);
        surface_key(&mut fixture, KeyCode::Left, KeyModifiers::NONE);
        let page = paged_sessions(&[("saved", &fixture.state.workspace_path)], None, true);
        fixture.state.console.as_mut().unwrap().threads.catalog = Some(
            crate::session_catalog::SessionCatalog::from_page(&fixture.state.workspace_path, page),
        );
        let frame = draw_surface_fixture(&mut fixture, 160, 40);
        assert!(
            frame.contains("› ▸") && !frame.contains("Current conversation"),
            "{frame}"
        );
    }

    #[test]
    fn threads_selects_the_nearest_surviving_row_above_a_removed_selection() {
        let mut fixture = console_threads_fixture();
        fixture.state.replace_workflow_tasks_for_test(vec![]);
        select_saved_preview(&mut fixture, "");
        surface_key(&mut fixture, KeyCode::Down, KeyModifiers::NONE);
        assert!(draw_surface_fixture(&mut fixture, 160, 40).contains("› Saved parser tests"));
        let page = paged_sessions(
            &[
                ("inserted", "/work/demo-app"),
                ("current", "/work/demo-app"),
            ],
            None,
            true,
        );
        fixture.state.console.as_mut().unwrap().threads.catalog = Some(
            crate::session_catalog::SessionCatalog::from_page(&fixture.state.workspace_path, page),
        );
        let frame = draw_surface_fixture(&mut fixture, 160, 40);
        assert!(frame.contains("› ● current"), "{frame}");
    }

    #[test]
    fn threads_selection_survives_an_agent_task_update() {
        let mut fixture = console_threads_fixture();
        fixture.state.replace_workflow_tasks_for_test(vec![]);
        select_saved_preview(&mut fixture, "");
        surface_key(&mut fixture, KeyCode::Down, KeyModifiers::NONE);
        let frame = draw_surface_fixture(&mut fixture, 160, 40);
        assert!(frame.contains("› Saved parser tests"), "{frame}");
        let agent = console_conversation_fixture().state.workflow_tasks()[0].clone();
        fixture.state.replace_workflow_tasks_for_test(vec![agent]);
        surface_key(&mut fixture, KeyCode::Enter, KeyModifiers::NONE);
        assert!(
            matches!(fixture.action_rx.try_recv(), Ok(UserAction::ResumeSavedSession { session_id }) if session_id == "saved")
        );
    }

    #[test]
    fn paste_follows_console_column_focus_and_preserves_the_draft() {
        let mut fixture = console_threads_fixture();
        let draft = textarea_text(&fixture.textarea);
        route_surface_event(&mut fixture, Event::Paste("saved parser".into()));
        assert_eq!(
            fixture.state.console.as_ref().unwrap().threads.query,
            "saved parser"
        );
        assert_eq!(textarea_text(&fixture.textarea), draft);
        draw_surface_fixture(&mut fixture, 120, 34);
        for _ in 0..2 {
            surface_key(&mut fixture, KeyCode::Tab, KeyModifiers::NONE);
        }
        route_surface_event(&mut fixture, Event::Paste("leave the draft alone".into()));
        assert_eq!(textarea_text(&fixture.textarea), draft);
    }

    #[test]
    fn threads_lists_new_thread_current_project_first_and_entries_last() {
        let mut fixture = console_threads_fixture();
        let frame = draw_surface_fixture(&mut fixture, 160, 40);
        let mut previous = 0;
        for text in [
            "+ New thread",
            "Search threads",
            "/work/demo-app",
            "Current conversation",
            "Saved parser tests",
            "/work/tools · 1",
            "Goals & workflows",
            "Skills",
            "MCP",
            "Settings",
            "Usage",
        ] {
            let position = frame[previous..]
                .find(text)
                .unwrap_or_else(|| panic!("missing {text} in {frame}"));
            previous += position + text.len();
        }
        assert!(!frame.contains("Other project task"));
    }

    #[test]
    fn threads_search_starts_from_the_search_row() {
        let mut fixture = console_threads_fixture();
        fixture.state.console.as_mut().unwrap().focus = crate::console::ConsoleFocus::Center;
        click_console_row(&mut fixture, "Search threads", 2);
        assert!(
            fixture
                .state
                .console
                .as_ref()
                .unwrap()
                .threads
                .search
                .is_some()
        );
        let frame = draw_surface_fixture(&mut fixture, 160, 40);
        assert!(frame.contains("Search conversations"), "{frame}");
        assert!(!frame.contains("+ New thread"), "{frame}");
        assert_eq!(
            fixture.state.console.as_ref().unwrap().focus,
            crate::console::ConsoleFocus::Threads
        );
    }

    #[test]
    fn threads_search_starts_with_slash_or_printable_input() {
        for (key, modifiers, query) in [
            ('/', KeyModifiers::NONE, ""),
            ('登', KeyModifiers::NONE, "登"),
            ('L', KeyModifiers::SHIFT, "L"),
        ] {
            let mut fixture = console_threads_fixture();
            surface_key(&mut fixture, KeyCode::Char(key), modifiers);
            assert_eq!(fixture.state.console.as_ref().unwrap().threads.query, query);
            let frame = draw_surface_fixture(&mut fixture, 160, 40);
            assert!(!frame.contains("+ New thread"), "{frame}");
        }
    }

    #[test]
    fn threads_search_navigation_previews_the_selected_conversation() {
        let mut fixture = console_threads_fixture();
        route_surface_event(&mut fixture, Event::Paste("saved".into()));
        draw_surface_fixture(&mut fixture, 160, 40);
        surface_key(&mut fixture, KeyCode::Down, KeyModifiers::NONE);
        assert!(
            fixture
                .state
                .console
                .as_ref()
                .unwrap()
                .preview
                .active
                .is_some()
        );
    }

    #[test]
    fn threads_search_loads_more_matching_conversations_from_the_catalog_worker() {
        let (mut fixture, results) = preview_fixture();
        let timeout = Duration::from_secs(2);
        let (release_page, wait_for_preview) = mpsc::bounded(1);
        crate::console::catalog_loading::with_catalog_loader(
            move |workspace, offset, query| {
                assert_eq!(query, Some("login"));
                match offset {
                    0 => Ok(paged_sessions(&[("login first", workspace)], Some(1), true)),
                    1 => {
                        wait_for_preview.recv_timeout(timeout).unwrap();
                        Ok(paged_sessions(&[("login second", workspace)], None, true))
                    }
                    _ => panic!("unexpected catalog offset {offset}"),
                }
            },
            || {
                route_surface_event(&mut fixture, Event::Paste("login".into()));
                fixture.state.update(results.recv_timeout(timeout).unwrap());
                assert!(draw_surface_fixture(&mut fixture, 160, 40).contains("1 matches"));
                crate::console::preview::with_loader(
                    |_| Ok(Vec::new()),
                    || surface_key(&mut fixture, KeyCode::Down, KeyModifiers::NONE),
                );
                let deadline = std::time::Instant::now() + timeout;
                let preview = results
                    .recv_deadline(deadline)
                    .expect("preview completes first");
                assert!(matches!(
                    preview,
                    TuiEvent::ConversationPreviewLoaded { .. }
                ));
                release_page.send(()).unwrap();
                fixture.state.update(preview);
                loop {
                    let event = results
                        .recv_deadline(deadline)
                        .expect("second catalog page");
                    fixture.state.update(event);
                    let threads = &fixture.state.console.as_ref().unwrap().threads;
                    if threads.visible_catalog().unwrap().sessions().len() == 2 {
                        break;
                    }
                }
                let frame = draw_surface_fixture(&mut fixture, 160, 40);
                assert!(frame.contains("2 matches"), "{frame}");
            },
        );
    }

    #[test]
    fn threads_search_shortcut_moves_focus_from_the_composer() {
        let mut fixture = console_threads_fixture();
        fixture.state.console.as_mut().unwrap().focus = crate::console::ConsoleFocus::Center;
        let draft = textarea_text(&fixture.textarea);
        console_key(&mut fixture, 's');
        assert_eq!(
            fixture.state.console.as_ref().unwrap().focus,
            crate::console::ConsoleFocus::Threads
        );
        assert_eq!(textarea_text(&fixture.textarea), draft);
    }

    #[test]
    fn threads_search_enter_opens_the_match_and_restores_the_list() {
        let mut fixture = console_threads_fixture();
        route_surface_event(&mut fixture, Event::Paste("parser".into()));
        surface_key(&mut fixture, KeyCode::Enter, KeyModifiers::NONE);
        assert!(
            matches!(fixture.action_rx.try_recv(), Ok(UserAction::ResumeSavedSession { session_id }) if session_id == "saved")
        );
        let frame = draw_surface_fixture(&mut fixture, 160, 40);
        assert!(
            frame.contains("+ New thread") && frame.contains("Search threads"),
            "{frame}"
        );
        assert!(
            matches!(fixture.state.console.as_ref().unwrap().threads.selected_id.as_ref(), Some(crate::console::threads::RowIdentity::Saved(id)) if id == "saved")
        );
    }

    #[test]
    fn threads_search_opens_main_from_a_live_child() {
        let mut fixture = console_threads_fixture();
        fixture.state.update(TuiEvent::ChildFocusChanged {
            task_id: Some("reviewer".into()),
        });
        fixture.state.main_behind_child = Some(crate::types::SideParentStatus::Idle);
        route_surface_event(&mut fixture, Event::Paste("Current conversation".into()));
        surface_key(&mut fixture, KeyCode::Enter, KeyModifiers::NONE);
        assert!(matches!(
            fixture.action_rx.try_recv(),
            Ok(UserAction::ReturnToParentThread)
        ));
        let console = fixture.state.console.as_ref().unwrap();
        assert_eq!(console.focus, crate::console::ConsoleFocus::Center);
        assert!(console.threads.search.is_none());
    }

    #[test]
    fn threads_search_stays_open_when_main_is_busy_behind_a_child() {
        let mut fixture = console_threads_fixture();
        fixture.state.update(TuiEvent::ChildFocusChanged {
            task_id: Some("reviewer".into()),
        });
        fixture.state.main_behind_child = Some(crate::types::SideParentStatus::Running);
        route_surface_event(&mut fixture, Event::Paste("Current conversation".into()));
        surface_key(&mut fixture, KeyCode::Enter, KeyModifiers::NONE);
        assert!(fixture.action_rx.is_empty());
        let console = fixture.state.console.as_ref().unwrap();
        assert_eq!(console.focus, crate::console::ConsoleFocus::Threads);
        assert!(console.threads.search.is_some());
        assert_eq!(
            console.threads.notice.as_deref(),
            Some("Finish or stop the current turn first.")
        );
    }

    #[test]
    fn threads_search_restores_the_parent_row_of_an_opened_child() {
        let mut fixture = console_threads_fixture();
        let workspace = fixture.state.workspace_path.clone();
        route_surface_event(&mut fixture, Event::Paste("helper".into()));
        let mut page = paged_sessions(
            &[("Saved parent", &workspace), ("Saved helper", &workspace)],
            None,
            true,
        );
        page.sessions[0].storage_identity = "parent-on-disk".into();
        page.sessions[1].parent_id = Some("Saved parent".into());
        let threads = &mut fixture.state.console.as_mut().unwrap().threads;
        threads.search.as_mut().unwrap().catalog = Some(
            crate::session_catalog::SessionCatalog::from_page(&workspace, page),
        );
        draw_surface_fixture(&mut fixture, 160, 40);
        surface_key(&mut fixture, KeyCode::Down, KeyModifiers::NONE);
        surface_key(&mut fixture, KeyCode::Enter, KeyModifiers::NONE);
        let frame = draw_surface_fixture(&mut fixture, 160, 40);
        assert!(frame.contains("Saved parent"), "{frame}");
        let console = fixture.state.console.as_ref().unwrap();
        assert!(matches!(
            console.threads.selected_id.as_ref(),
            Some(crate::console::threads::RowIdentity::Saved(id)) if id == "parent-on-disk"
        ));
        assert!(frame.contains("Agent conversation, read only"), "{frame}");
    }

    #[test]
    fn threads_search_keeps_mains_saved_subagent_in_overview() {
        let mut fixture = console_threads_fixture();
        let workspace = fixture.state.workspace_path.clone();
        let mut page = paged_sessions(&[("Main’s saved helper", &workspace)], None, true);
        page.sessions[0].parent_id = Some("current".into());
        fixture
            .state
            .console
            .as_mut()
            .unwrap()
            .threads
            .catalog
            .as_mut()
            .unwrap()
            .insert_threads_summary(&page.sessions[0]);
        assert!(draw_surface_fixture(&mut fixture, 160, 40).contains("Main’s saved helper"));
        route_surface_event(&mut fixture, Event::Paste("unrelated".into()));
        let threads = &mut fixture.state.console.as_mut().unwrap().threads;
        let page = paged_sessions(&[("unrelated", &workspace)], None, true);
        threads.search.as_mut().unwrap().catalog = Some(
            crate::session_catalog::SessionCatalog::from_page(&workspace, page),
        );
        let frame = draw_surface_fixture(&mut fixture, 160, 40);
        assert!(frame.contains("Main’s saved helper"), "{frame}");
    }

    #[test]
    fn threads_search_offers_an_ordinary_agent_but_not_a_scheduled_run() {
        let mut fixture = console_threads_fixture();
        let workspace = fixture.state.workspace_path.clone();
        let temp = tempfile::tempdir().unwrap();
        let mut page = paged_sessions(
            &[
                ("Digest helper", &workspace),
                ("Digest scheduled run", &workspace),
            ],
            None,
            true,
        );
        for session in &mut page.sessions {
            session.parent_id = Some("current".into());
        }
        let run = &mut page.sessions[1];
        run.path = temp.path().join("scheduled.jsonl");
        std::fs::write(
            &run.path,
            r#"{"type":"runtime.scheduled_run.marker","ignorable":true,"version":1,"owner_session":"current","task_id":"schedule","run_id":"run","due_at_ms":0}"#,
        )
        .unwrap();

        crate::console::actions::start_resume_search(&mut fixture.state, "Digest".into());
        let threads = &mut fixture.state.console.as_mut().unwrap().threads;
        threads.search.as_mut().unwrap().catalog = Some(
            crate::session_catalog::SessionCatalog::from_page(&workspace, page),
        );
        let frame = draw_surface_fixture(&mut fixture, 160, 40);
        assert!(frame.contains("Digest helper"), "{frame}");
        assert!(!frame.contains("Digest scheduled run"), "{frame}");
    }

    #[test]
    fn center_closes_a_selection_preview_after_opening_a_search_result() {
        let mut fixture = console_threads_fixture();
        route_surface_event(&mut fixture, Event::Paste("other".into()));
        surface_key(&mut fixture, KeyCode::Enter, KeyModifiers::NONE);
        let opened = draw_surface_fixture(&mut fixture, 160, 40);
        assert!(
            opened.contains("Open Orca in /work/tools to work there"),
            "{opened}"
        );

        click_console_row(&mut fixture, "Saved parser tests", 2);
        let selected = draw_surface_fixture(&mut fixture, 160, 40);
        assert!(selected.contains("Preview · Enter to switch"), "{selected}");
        surface_key(&mut fixture, KeyCode::Tab, KeyModifiers::NONE);
        let center = draw_surface_fixture(&mut fixture, 160, 40);
        assert!(!center.contains("Preview · Enter to switch"), "{center}");
    }

    #[test]
    fn threads_can_collapse_a_project_after_opening_its_search_result() {
        let mut fixture = console_threads_fixture();
        route_surface_event(&mut fixture, Event::Paste("other".into()));
        surface_key(&mut fixture, KeyCode::Enter, KeyModifiers::NONE);
        let opened = draw_surface_fixture(&mut fixture, 160, 40);
        assert!(opened.contains("▾ /work/tools"), "{opened}");
        assert!(opened.contains("Other project task"), "{opened}");

        surface_key(&mut fixture, KeyCode::Tab, KeyModifiers::NONE);
        surface_key(&mut fixture, KeyCode::Tab, KeyModifiers::NONE);
        surface_key(&mut fixture, KeyCode::Up, KeyModifiers::NONE);
        surface_key(&mut fixture, KeyCode::Left, KeyModifiers::NONE);
        let collapsed = draw_surface_fixture(&mut fixture, 160, 40);
        assert!(collapsed.contains("▸ /work/tools"), "{collapsed}");
        assert!(!collapsed.contains("Other project task"), "{collapsed}");
    }

    #[test]
    fn threads_search_escape_restores_the_earlier_selection() {
        let mut fixture = console_threads_fixture();
        surface_key(&mut fixture, KeyCode::End, KeyModifiers::NONE);
        route_surface_event(&mut fixture, Event::Paste("parser".into()));
        surface_key(&mut fixture, KeyCode::Esc, KeyModifiers::NONE);
        let frame = draw_surface_fixture(&mut fixture, 160, 40);
        assert!(frame.contains("› Usage"), "{frame}");
        assert_eq!(
            fixture.state.console.as_ref().unwrap().focus,
            crate::console::ConsoleFocus::Threads
        );
        surface_key(&mut fixture, KeyCode::Esc, KeyModifiers::NONE);
        assert_eq!(
            fixture.state.console.as_ref().unwrap().focus,
            crate::console::ConsoleFocus::Center
        );
    }

    #[test]
    fn threads_search_backspace_on_empty_restores_the_list() {
        let mut fixture = console_threads_fixture();
        click_console_row(&mut fixture, "Search threads", 2);
        let active = draw_surface_fixture(&mut fixture, 160, 40);
        assert!(active.contains("Search conversations"), "{active}");
        surface_key(&mut fixture, KeyCode::Backspace, KeyModifiers::NONE);
        let full = draw_surface_fixture(&mut fixture, 160, 40);
        assert!(
            full.contains("+ New thread") && full.contains("Search threads"),
            "{full}"
        );
    }

    #[test]
    fn threads_search_clear_keeps_search_open() {
        let mut fixture = console_threads_fixture();
        route_surface_event(&mut fixture, Event::Paste("parser".into()));
        console_key(&mut fixture, 'u');
        let frame = draw_surface_fixture(&mut fixture, 160, 40);
        assert!(
            frame.contains("Search conversations") && frame.contains("4 matches"),
            "{frame}"
        );
        assert!(!frame.contains("+ New thread"), "{frame}");
    }

    #[test]
    fn threads_search_highlights_case_insensitive_wide_matches_and_counts_rows() {
        let mut fixture = console_threads_fixture();
        let workspace = fixture.state.workspace_path.clone();
        let mut page = paged_sessions(&[("login", &workspace)], None, true);
        page.sessions[0].title = "検証 Login登場".into();
        fixture.state.console.as_mut().unwrap().threads.catalog = Some(
            crate::session_catalog::SessionCatalog::from_page(&workspace, page),
        );
        route_surface_event(&mut fixture, Event::Paste("LOGIN登".into()));
        let frame = draw_surface_fixture(&mut fixture, 160, 40);
        assert!(frame.contains("1 matches"), "{frame}");
        let buffer = draw_fixture_buffer(&mut fixture, 160, 40);
        let y = frame
            .lines()
            .position(|line| line.contains("Login登"))
            .unwrap_or_else(|| panic!("{frame}")) as u16;
        for x in [7, 8, 9, 10, 11, 12] {
            assert_eq!(buffer[(x, y)].fg, fixture.theme.warning, "cell {x},{y}");
        }
        assert_ne!(buffer[(14, y)].fg, fixture.theme.warning);
    }

    #[test]
    fn threads_search_highlights_the_whole_letter_for_a_partial_lowercase_match() {
        let mut fixture = console_threads_fixture();
        let workspace = fixture.state.workspace_path.clone();
        let page = paged_sessions(&[("İstanbul", &workspace)], None, true);
        fixture.state.console.as_mut().unwrap().threads.catalog = Some(
            crate::session_catalog::SessionCatalog::from_page(&workspace, page),
        );
        route_surface_event(&mut fixture, Event::Paste("i".into()));
        let frame = draw_surface_fixture(&mut fixture, 160, 40);
        let y = frame
            .lines()
            .position(|line| line.contains("İstanbul"))
            .unwrap() as u16;
        let buffer = draw_fixture_buffer(&mut fixture, 160, 40);
        assert_eq!(buffer[(2, y)].symbol(), "İ");
        assert_eq!(buffer[(2, y)].fg, fixture.theme.warning);
        assert_ne!(buffer[(3, y)].fg, fixture.theme.warning);
    }

    #[test]
    fn ctrl_s_in_the_conversation_opens_sessions_ready_to_type() {
        let _home = crate::test_support::isolate_orca_home();
        let mut fixture = Fixture::new();
        console_key(&mut fixture, 's');
        assert_eq!(
            fixture
                .state
                .command_surface
                .as_ref()
                .map(|surface| surface.kind),
            Some(SurfaceKind::Sessions)
        );
        surface_key(&mut fixture, KeyCode::Char('l'), KeyModifiers::NONE);
        assert_eq!(fixture.state.command_surface.as_ref().unwrap().query, "l");
        assert!(textarea_text(&fixture.textarea).is_empty());
    }

    #[test]
    fn ctrl_s_opens_sessions_when_the_console_is_hidden_after_resize() {
        let _home = crate::test_support::isolate_orca_home();
        let mut fixture = console_threads_fixture();
        draw_surface_fixture(&mut fixture, 90, 30);
        assert_eq!(
            fixture.state.console_layout(),
            crate::console::ConsoleLayout::Off
        );
        assert!(fixture.state.console.is_some());

        console_key(&mut fixture, 's');
        assert_eq!(
            fixture.state.command_surface.as_ref().map(|page| page.kind),
            Some(SurfaceKind::Sessions)
        );
        assert!(
            fixture
                .state
                .console
                .as_ref()
                .unwrap()
                .threads
                .search
                .is_none()
        );
    }

    #[test]
    fn ctrl_s_in_goals_and_workflows_stops_the_selected_run() {
        let mut fixture = console_threads_fixture();
        crate::surfaces::goals_workflows::open_workflows_for_test(&mut fixture.state);
        console_key(&mut fixture, 's');
        assert!(matches!(
            fixture.action_rx.try_recv(),
            Ok(UserAction::StopTask { .. })
        ));
    }

    #[test]
    fn threads_search_click_previews_then_opens_read_only_results() {
        for (query, title, banner) in [
            ("helper", "Saved helper", "Agent conversation, read only"),
            (
                "other",
                "Other project task",
                "Open Orca in /work/tools to work there",
            ),
        ] {
            let mut fixture = console_threads_fixture();
            route_surface_event(&mut fixture, Event::Paste(query.into()));
            click_console_row(&mut fixture, title, 2);
            assert!(
                fixture
                    .state
                    .console
                    .as_ref()
                    .unwrap()
                    .preview
                    .active
                    .is_some()
            );
            let preview = draw_surface_fixture(&mut fixture, 160, 40);
            assert!(
                preview.contains(banner) && preview.contains("1 matches"),
                "{preview}"
            );
            click_console_row(&mut fixture, title, 2);
            let after_click = fixture.state.console.as_ref().unwrap();
            assert!(
                after_click
                    .preview
                    .active
                    .as_ref()
                    .is_some_and(|preview| preview.saved_agent == (query == "helper")),
                "focus={:?} search={} preview={:?}",
                after_click.focus,
                after_click.threads.search.is_some(),
                after_click
                    .preview
                    .active
                    .as_ref()
                    .map(|preview| preview.saved_agent),
            );
            let opened = draw_surface_fixture(&mut fixture, 160, 40);
            assert!(
                opened.contains(banner) && opened.contains("+ New thread"),
                "{opened}"
            );
            assert!(opened.contains(title), "{opened}");
            assert_eq!(
                fixture.state.console.as_ref().unwrap().focus,
                crate::console::ConsoleFocus::Center
            );
            assert!(fixture.action_rx.is_empty());
        }
    }

    #[test]
    fn threads_search_shortcut_leaves_composer_menus_open() {
        let mut fixture = console_threads_fixture();
        fixture.state.console.as_mut().unwrap().focus = crate::console::ConsoleFocus::Center;
        fixture.textarea = TextArea::default();
        surface_key(&mut fixture, KeyCode::Char('/'), KeyModifiers::NONE);
        assert!(fixture.state.slash_menu.is_some());
        console_key(&mut fixture, 's');
        assert!(fixture.state.slash_menu.is_some());
        assert_eq!(
            fixture.state.console.as_ref().unwrap().focus,
            crate::console::ConsoleFocus::Center
        );
    }

    #[test]
    fn threads_search_filters_titles_across_projects() {
        let mut fixture = console_threads_fixture();
        for character in "other".chars() {
            surface_key(&mut fixture, KeyCode::Char(character), KeyModifiers::NONE);
        }
        let frame = draw_surface_fixture(&mut fixture, 160, 40);
        assert!(frame.contains("Other project task"), "{frame}");
        assert!(!frame.contains("Saved parser tests"), "{frame}");
    }

    #[test]
    fn threads_search_matches_conversation_titles_only() {
        let mut fixture = console_threads_fixture();
        let (events, results) = mpsc::unbounded();
        fixture.state.console_event_tx = Some(events);
        let mut page = paged_sessions(
            &[
                ("saved", "/work/demo-app"),
                ("helper", "/work/demo-app"),
                ("sibling", "/work/demo-app"),
            ],
            None,
            true,
        );
        page.sessions[0].title = "Saved parser tests".into();
        page.sessions[1].title = "Saved helper".into();
        page.sessions[1].parent_id = Some("saved".into());
        page.sessions[2].title = "Unrelated child".into();
        page.sessions[2].parent_id = Some("saved".into());
        crate::console::catalog_loading::with_catalog_loader(
            move |_, offset, query| {
                assert_eq!((offset, query), (0, Some("Saved helper")));
                Ok(page.clone())
            },
            || {
                route_surface_event(&mut fixture, Event::Paste("Saved helper".into()));
                fixture
                    .state
                    .update(results.recv_timeout(Duration::from_secs(2)).unwrap());
                let frame = draw_surface_fixture(&mut fixture, 160, 40);
                assert!(frame.contains("agent of Saved parser tests"), "{frame}");
                assert!(frame.contains("1 matches"), "{frame}");
                assert_eq!(
                    frame
                        .lines()
                        .filter(|line| line.contains("Saved helper") && !line.starts_with('⌕'))
                        .count(),
                    1,
                    "{frame}"
                );
            },
        );
    }

    fn click_console_row(fixture: &mut Fixture, text: &str, column: u16) {
        let frame = draw_surface_fixture(fixture, 160, 40);
        let row = frame
            .lines()
            .position(|line| {
                line.contains(text)
                    && (column >= 100 || text == "Search threads" || !line.starts_with('⌕'))
            })
            .unwrap_or_else(|| panic!("missing {text} in {frame}"));
        route_surface_event(fixture, mouse_down(column, row as u16));
    }

    #[test]
    fn only_the_pending_console_command_can_restore_its_previous_status() {
        let mut fixture = console_threads_fixture();
        click_console_row(&mut fixture, "+ New thread", 2);
        assert!(matches!(
            fixture.action_rx.try_recv(),
            Ok(UserAction::NewSession)
        ));
        assert_eq!(fixture.state.status, AppStatus::Running);
        let unrelated = UserAction::ForegroundTask {
            task_id: "task".into(),
        };
        fixture
            .state
            .update(unrelated.command_refused("Other action refused".into()));
        assert_eq!(fixture.state.status, AppStatus::Running);
        fixture
            .state
            .update(UserAction::NewSession.command_refused("New thread refused".into()));
        assert_eq!(fixture.state.status, AppStatus::Idle);

        click_console_row(&mut fixture, "+ New thread", 2);
        fixture.state.update(TuiEvent::TurnStarted {
            turn: 1,
            task: None,
            started_at_ms: None,
        });
        assert!(fixture.state.pending_console_command.is_none());
        fixture
            .state
            .update(UserAction::NewSession.command_refused("A later request was refused".into()));
        assert_eq!(fixture.state.status, AppStatus::Running);
    }

    #[test]
    fn threads_default_new_thread_works_with_enter_and_click() {
        for click in [false, true] {
            let mut fixture = console_threads_fixture();
            if click {
                click_console_row(&mut fixture, "+ New thread", 2);
            } else {
                surface_key(&mut fixture, KeyCode::Enter, KeyModifiers::NONE);
            }
            assert!(
                matches!(fixture.action_rx.try_recv(), Ok(UserAction::NewSession)),
                "click={click}"
            );
        }
    }

    #[test]
    fn threads_running_notice_is_under_new_thread_until_selection_moves() {
        for click in [false, true] {
            let mut fixture = console_threads_fixture();
            fixture.state.enter_running();
            let before = fixture.state.transcript.messages.len();
            if click {
                click_console_row(&mut fixture, "+ New thread", 2);
            } else {
                surface_key(&mut fixture, KeyCode::Enter, KeyModifiers::NONE);
            }
            assert!(fixture.action_rx.is_empty());
            assert_eq!(fixture.state.transcript.messages.len(), before);
            let frame = draw_surface_fixture(&mut fixture, 160, 40);
            let left = |line: &str| line.chars().take(34).collect::<String>().trim().to_owned();
            let lines: Vec<_> = frame.lines().map(left).collect();
            let new = lines
                .iter()
                .position(|line| line.contains("+ New thread"))
                .unwrap();
            let search = lines
                .iter()
                .position(|line| line.contains("Search threads"))
                .unwrap();
            assert_eq!(
                lines[new + 1..search].join(" "),
                "The current conversation is still running. Finish or stop it to start a new thread."
            );
            surface_key(&mut fixture, KeyCode::Up, KeyModifiers::NONE);
            assert!(
                draw_surface_fixture(&mut fixture, 160, 40).contains("The current conversation is")
            );
            surface_key(&mut fixture, KeyCode::Down, KeyModifiers::NONE);
            assert!(
                !draw_surface_fixture(&mut fixture, 160, 40)
                    .contains("The current conversation is")
            );
        }
    }

    #[test]
    fn threads_click_toggles_projects_and_opens_entries() {
        for (label, kind) in [
            ("Goals & workflows", SurfaceKind::GoalsWorkflows),
            ("Skills", SurfaceKind::Skills),
            ("MCP", SurfaceKind::Mcp),
            ("Settings", SurfaceKind::ModelMode),
        ] {
            let mut fixture = console_threads_fixture();
            click_console_row(&mut fixture, "▸ /work/tools", 2);
            assert!(draw_surface_fixture(&mut fixture, 160, 40).contains("Other project task"));
            click_console_row(&mut fixture, "▾ /work/tools", 2);
            assert!(!draw_surface_fixture(&mut fixture, 160, 40).contains("Other project task"));
            click_console_row(&mut fixture, label, 2);
            assert_eq!(
                fixture.state.command_surface.as_ref().map(|page| page.kind),
                Some(kind)
            );
        }
    }

    #[test]
    fn threads_click_previews_then_switches_the_selected_conversation() {
        let mut fixture = console_threads_fixture();
        click_console_row(&mut fixture, "Saved parser tests", 2);
        assert!(fixture.action_rx.is_empty());
        assert!(draw_surface_fixture(&mut fixture, 160, 40).contains("Preview · Enter to switch"));
        click_console_row(&mut fixture, "Saved parser tests", 2);
        assert!(
            matches!(fixture.action_rx.try_recv(), Ok(UserAction::ResumeSavedSession { session_id }) if session_id == "saved")
        );
    }

    #[test]
    fn threads_click_replaces_shell_output_with_the_saved_preview() {
        let mut fixture = console_threads_fixture();
        open_overview_shell(&mut fixture);
        click_console_row(&mut fixture, "Saved parser tests", 2);
        let frame = draw_surface_fixture(&mut fixture, 160, 40);
        assert!(frame.contains("Preview · Enter to switch"), "{frame}");
        assert!(!crate::console::overview::shell_output_open(&fixture.state));
        click_console_row(&mut fixture, "Saved parser tests", 2);
        assert!(matches!(
            fixture.action_rx.try_recv(),
            Ok(UserAction::ResumeSavedSession { session_id }) if session_id == "saved"
        ));
    }

    #[test]
    fn threads_main_row_returns_from_an_agent_on_enter_or_second_click() {
        for click in [false, true] {
            let mut fixture = console_threads_fixture();
            fixture.state.update(TuiEvent::ChildFocusChanged {
                task_id: Some("reviewer".into()),
            });
            click_console_row(&mut fixture, "Current conversation", 2);
            assert!(fixture.action_rx.is_empty());
            if click {
                click_console_row(&mut fixture, "Current conversation", 2);
            } else {
                surface_key(&mut fixture, KeyCode::Enter, KeyModifiers::NONE);
            }
            assert!(matches!(
                fixture.action_rx.try_recv(),
                Ok(UserAction::ReturnToParentThread)
            ));
            assert_eq!(
                fixture.state.console.as_ref().unwrap().focus,
                crate::console::ConsoleFocus::Center
            );
        }
    }

    #[test]
    fn threads_keeps_the_main_row_while_viewing_a_child() {
        let mut fixture = console_threads_fixture();
        fixture.state.update(TuiEvent::ChildFocusChanged {
            task_id: Some("reviewer".into()),
        });
        fixture.state.replace_session_identity_for_test(
            Some("reviewer-thread".into()),
            Some("Focused child title".into()),
        );
        let buffer = draw_fixture_buffer(&mut fixture, 160, 40);
        let left = (1..40)
            .map(|y| (0..34).map(|x| buffer[(x, y)].symbol()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            left.contains("● Current conversation") && !left.contains("Focused child title"),
            "{left}"
        );
    }

    #[test]
    fn threads_shows_conversations_without_agent_rows() {
        let mut fixture = console_threads_fixture();
        let frame = draw_surface_fixture(&mut fixture, 160, 40);
        let lines: Vec<_> = frame
            .lines()
            .map(|line| line.chars().take(34).collect::<String>())
            .collect();
        assert!(lines.iter().any(|line| line.contains("Saved parser tests")));
        assert!(
            !lines
                .iter()
                .any(|line| line.contains("Saved helper") || line.contains("Review the test case")),
            "{lines:?}"
        );
    }

    #[test]
    fn enter_on_an_entry_opens_its_page_in_the_center() {
        let mut fixture = console_threads_fixture();
        surface_key(&mut fixture, KeyCode::End, KeyModifiers::NONE);
        for _ in 0..2 {
            surface_key(&mut fixture, KeyCode::Up, KeyModifiers::NONE);
        }
        surface_key(&mut fixture, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(
            fixture.state.command_surface.as_ref().unwrap().kind,
            SurfaceKind::Mcp
        );
        assert_eq!(
            fixture.state.console.as_ref().unwrap().focus,
            crate::console::ConsoleFocus::Center
        );
    }

    #[test]
    fn tab_cycles_focus_and_yields_to_the_slash_menu_and_completion() {
        use crate::console::ConsoleFocus::{Center, Details, Threads};
        let mut fixture = console_threads_fixture();
        draw_surface_fixture(&mut fixture, 120, 34);
        for focus in [Threads, Center, Details, Threads, Center] {
            assert_eq!(fixture.state.console.as_ref().unwrap().focus, focus);
            if focus == Details {
                let frame = draw_surface_fixture(&mut fixture, 120, 34);
                assert!(frame.contains("Overview"));
            }
            surface_key(&mut fixture, KeyCode::Tab, KeyModifiers::NONE);
        }
        fixture.state.console.as_mut().unwrap().focus = Center;
        fixture.textarea = TextArea::default();
        surface_key(&mut fixture, KeyCode::Char('/'), KeyModifiers::NONE);
        assert!(fixture.state.slash_menu.is_some());
        surface_key(&mut fixture, KeyCode::Tab, KeyModifiers::NONE);
        assert_eq!(fixture.state.console.as_ref().unwrap().focus, Center);
        fixture.state.slash_menu = None;
        fixture.state.mention.phase = Some(orca_file_search::SearchPhase::Searching);
        surface_key(&mut fixture, KeyCode::Tab, KeyModifiers::NONE);
        assert_eq!(fixture.state.console.as_ref().unwrap().focus, Center);
    }

    #[test]
    fn side_columns_open_help_with_function_and_control_keys_and_search_with_question_mark() {
        use crate::console::ConsoleFocus::{Details, Threads};
        for focus in [Threads, Details] {
            for (key, mods) in [
                (KeyCode::F(1), KeyModifiers::NONE),
                (KeyCode::Char('k'), KeyModifiers::CONTROL),
            ] {
                let mut fixture = console_threads_fixture();
                fixture.state.console.as_mut().unwrap().focus = focus;
                surface_key(&mut fixture, key, mods);
                assert_eq!(
                    fixture
                        .state
                        .command_surface
                        .as_ref()
                        .map(|surface| surface.kind),
                    Some(SurfaceKind::Help),
                    "{focus:?} {key:?}"
                );
            }
        }
        let mut fixture = console_threads_fixture();
        surface_key(&mut fixture, KeyCode::Char('?'), KeyModifiers::SHIFT);
        assert_eq!(fixture.state.console.as_ref().unwrap().threads.query, "?");
        assert!(fixture.state.command_surface.is_none());
        surface_key(
            &mut fixture,
            KeyCode::Char('€'),
            KeyModifiers::CONTROL | KeyModifiers::ALT,
        );
        let expected = if cfg!(windows) { "?€" } else { "?" };
        assert_eq!(
            fixture.state.console.as_ref().unwrap().threads.query,
            expected
        );
    }

    #[test]
    fn esc_in_threads_clears_search_then_focuses_the_center() {
        use crate::console::ConsoleFocus::{Center, Threads};
        let mut fixture = console_threads_fixture();
        surface_key(&mut fixture, KeyCode::Char('t'), KeyModifiers::NONE);
        surface_key(&mut fixture, KeyCode::Esc, KeyModifiers::NONE);
        let console = fixture.state.console.as_ref().unwrap();
        assert!(console.threads.query.is_empty());
        assert_eq!(console.focus, Threads);
        surface_key(&mut fixture, KeyCode::Esc, KeyModifiers::NONE);
        assert_eq!(fixture.state.console.as_ref().unwrap().focus, Center);
        assert!(!textarea_text(&fixture.textarea).is_empty());
    }

    #[test]
    fn threads_rows_fit_cjk_titles_at_minimum_width() {
        let mut fixture = console_threads_fixture();
        let baseline = draw_fixture_buffer(&mut fixture, 100, 24);
        let mut page = paged_sessions(
            &[
                ("cjk", "/work/demo-app"),
                ("other", "/项目/非常长的目录名非常长的目录名非常长的目录名"),
            ],
            None,
            true,
        );
        page.sessions[0].title = "这个测试检查窗口宽度变化后是否正确显示中文标题".into();
        page.sessions[0].model = Some("an-extremely-long-model-name".into());
        page.sessions[0].updated_at = chrono::Utc::now() - chrono::TimeDelta::minutes(5);
        fixture.state.console.as_mut().unwrap().threads.catalog = Some(
            crate::session_catalog::SessionCatalog::from_page(&fixture.state.workspace_path, page),
        );
        let buffer = draw_fixture_buffer(&mut fixture, 100, 24);
        let left = (1..24)
            .map(|y| (0..27).map(|x| buffer[(x, y)].symbol()).collect::<String>())
            .collect::<Vec<_>>();
        let title = left
            .iter()
            .position(|row| row.replace(' ', "").starts_with("这个测试"))
            .unwrap();
        assert!(left[title].trim_end().ends_with('…'));
        assert_eq!(left[title + 1].trim(), "5 min ago");
        for y in [title as u16 + 1, title as u16 + 2] {
            assert_eq!(buffer[(27, y)].symbol(), "│");
            for x in 28..31 {
                assert_eq!(buffer[(x, y)], baseline[(x, y)], "center cell {x},{y}");
            }
        }
        assert!(
            left.iter()
                .any(|row| row.contains('项') && row.trim_end().ends_with("· 1"))
        );
    }

    #[test]
    fn an_approval_arriving_while_threads_has_focus_moves_focus_to_the_center() {
        use crate::console::ConsoleFocus::{Center, Details, Threads};
        for focus in [Threads, Details] {
            let mut fixture = console_threads_fixture();
            fixture.state.console.as_mut().unwrap().focus = focus;
            fixture.state.update(TuiEvent::ApprovalNeeded {
                key: TuiInteractionKey::new(
                    orca_core::cancel::OperationIdAllocator::new().allocate(),
                    "approval",
                    TuiInteractionKind::Approval,
                ),
                tool: "read_file".into(),
                target: None,
                preview: None,
            });
            assert_eq!(fixture.state.console.as_ref().unwrap().focus, Center);
            surface_key(&mut fixture, KeyCode::Char('y'), KeyModifiers::NONE);
            assert!(matches!(
                fixture.action_rx.try_recv(),
                Ok(UserAction::RespondToInteraction { .. })
            ));
        }
    }

    #[test]
    fn a_questionnaire_replaces_the_two_column_overlay_and_receives_input() {
        use crate::console::ConsoleFocus::{Center, Details, Threads};
        for focus in [Threads, Details] {
            let mut fixture = console_threads_fixture();
            fixture.state.console.as_mut().unwrap().focus = focus;
            draw_surface_fixture(&mut fixture, 120, 34);
            fixture.state.update(TuiEvent::UserInputRequested {
                key: TuiInteractionKey::new(
                    orca_core::cancel::OperationIdAllocator::new().allocate(),
                    "questionnaire",
                    TuiInteractionKind::UserInput,
                ),
                questionnaire: crate::protocol::TuiUserInputQuestionnaire::single(
                    "Choose the test scope",
                    vec!["Focused".into(), "Full".into()],
                ),
            });
            assert_eq!(fixture.state.console.as_ref().unwrap().focus, Center);
            let frame = draw_surface_fixture(&mut fixture, 120, 34);
            assert!(
                frame.contains("Choose the test scope")
                    && frame.contains("Focused")
                    && frame.contains("Threads"),
                "{frame}"
            );
            surface_key(&mut fixture, KeyCode::Char('t'), KeyModifiers::CONTROL);
            assert!(matches!(
                fixture.state.user_input_dialog.as_ref().unwrap().mode(),
                crate::user_input_dialog::UserInputDialogMode::Chat { .. }
            ));
        }
    }

    fn preview_fixture() -> (Fixture, mpsc::Receiver<TuiEvent>) {
        let mut fixture = console_threads_fixture();
        let (events, results) = mpsc::unbounded();
        fixture.state.console_event_tx = Some(events);
        (fixture, results)
    }

    fn select_saved_preview(fixture: &mut Fixture, query: &str) {
        let threads = &mut fixture.state.console.as_mut().unwrap().threads;
        threads.query = query.to_owned();
        threads.query_cursor = query.len();
        threads.search = None;
        threads.selected = 0;
        threads.selected_id = None;
        threads.scroll = 0;
        for _ in 0..2 {
            surface_key(fixture, KeyCode::Down, KeyModifiers::NONE);
        }
    }

    fn load_preview(fixture: &mut Fixture, results: &mpsc::Receiver<TuiEvent>, query: &str) {
        crate::console::preview::with_loader(
            |session| {
                assert_eq!(
                    std::thread::current().name(),
                    Some("orca-tui-conversation-preview")
                );
                Ok(vec![crate::transcript_state::ChatMessage::Assistant(
                    format!("Saved transcript for {session}"),
                )])
            },
            || select_saved_preview(fixture, query),
        );
        fixture.state.update(
            results
                .recv_timeout(std::time::Duration::from_secs(2))
                .unwrap(),
        );
    }

    #[test]
    fn threads_previews_each_history_when_two_share_a_session_id() {
        let (mut fixture, results) = preview_fixture();
        let workspace = fixture.state.workspace_path.clone();
        let mut page = paged_sessions(
            &[("first saved", &workspace), ("second saved", &workspace)],
            None,
            true,
        );
        for session in &mut page.sessions {
            session.session_id = "current".into();
        }
        let threads = &mut fixture.state.console.as_mut().unwrap().threads;
        threads.catalog = Some(crate::session_catalog::SessionCatalog::from_page(
            &workspace, page,
        ));
        crate::console::preview::with_loader(
            |selector| {
                Ok(vec![crate::transcript_state::ChatMessage::Assistant(
                    format!("Transcript for {selector}"),
                )])
            },
            || {
                select_saved_preview(&mut fixture, "saved");
                for (index, selector) in ["first saved", "second saved"].into_iter().enumerate() {
                    if index > 0 {
                        surface_key(&mut fixture, KeyCode::Down, KeyModifiers::NONE);
                    }
                    fixture
                        .state
                        .update(results.recv_timeout(Duration::from_secs(2)).unwrap());
                    let frame = draw_surface_fixture(&mut fixture, 160, 40);
                    assert!(
                        frame.contains(&format!("Transcript for {selector}")),
                        "{frame}"
                    );
                }
            },
        );
        surface_key(&mut fixture, KeyCode::Enter, KeyModifiers::NONE);
        assert!(
            matches!(fixture.action_rx.try_recv(), Ok(UserAction::ResumeSavedSession { session_id }) if session_id == "second saved")
        );
    }

    #[test]
    fn selecting_another_session_shows_its_preview_after_loading() {
        let (mut fixture, results) = preview_fixture();
        load_preview(&mut fixture, &results, "saved parser");
        let frame = draw_surface_fixture(&mut fixture, 160, 40);
        assert!(
            frame.contains("Preview · Enter to switch")
                && frame.contains("Saved transcript for saved"),
            "{frame}"
        );
        assert!(frame.contains("Add the regression case"), "{frame}");
        assert!(!frame.contains("Completing a finished todo"), "{frame}");
        surface_key(&mut fixture, KeyCode::Tab, KeyModifiers::NONE);
        assert!(draw_surface_fixture(&mut fixture, 160, 40).contains("Completing a finished todo"));
    }

    #[test]
    fn threads_keeps_a_selected_conversation_when_it_becomes_current_and_saved_again() {
        let mut fixture = console_threads_fixture();
        select_saved_preview(&mut fixture, "saved parser");
        assert!(draw_surface_fixture(&mut fixture, 160, 40).contains("› Saved parser tests"));
        fixture.state.replace_session_identity_for_test(
            Some("saved".into()),
            Some("Saved parser tests".into()),
        );
        assert!(draw_surface_fixture(&mut fixture, 160, 40).contains("› ● Saved parser tests"));
        fixture.state.replace_session_identity_for_test(
            Some("next".into()),
            Some("Next conversation".into()),
        );
        assert!(draw_surface_fixture(&mut fixture, 160, 40).contains("› Saved parser tests"));
    }

    #[test]
    fn threads_refreshes_the_preview_after_resuming_and_leaving_a_saved_session() {
        use crate::console::ConsoleFocus;
        let (mut fixture, results) = preview_fixture();
        load_preview(&mut fixture, &results, "saved parser");
        surface_key(&mut fixture, KeyCode::Enter, KeyModifiers::NONE);
        assert!(matches!(
            fixture.action_rx.try_recv(),
            Ok(UserAction::ResumeSavedSession { .. })
        ));
        fixture
            .state
            .replace_session_identity_for_test(Some("saved".into()), None);
        fixture
            .state
            .push_message(crate::transcript_state::ChatMessage::Assistant(
                "New turn".into(),
            ));
        fixture
            .state
            .replace_session_identity_for_test(Some("next".into()), None);
        let timeout = std::time::Duration::from_secs(2);
        let mut revised = paged_sessions(&[("saved", "/work/demo-app")], None, true);
        revised.sessions[0].title = "Saved parser revised".into();
        revised.sessions[0].updated_at = chrono::Utc::now() + chrono::TimeDelta::seconds(1);
        crate::console::catalog_loading::with_catalog_loader(
            move |_, offset, query| {
                assert_eq!(offset, 0);
                assert_eq!(query, Some("saved parser"));
                Ok(revised.clone())
            },
            || {
                fixture.state.update(TuiEvent::NewSessionStarted);
                fixture.state.update(
                    results
                        .recv_timeout(timeout)
                        .expect("new session refreshes Threads"),
                );
                crate::console::preview::with_loader(
                    |_| {
                        Ok(vec![crate::transcript_state::ChatMessage::Assistant(
                            "New turn in saved conversation".into(),
                        )])
                    },
                    || {
                        fixture.state.console.as_mut().unwrap().focus = ConsoleFocus::Threads;
                        draw_surface_fixture(&mut fixture, 160, 40);
                        fixture.state.update(
                            results
                                .recv_timeout(timeout)
                                .expect("new revision reloads preview"),
                        );
                    },
                );
                let frame = draw_surface_fixture(&mut fixture, 160, 40);
                assert!(
                    frame.contains("› Saved parser revised")
                        && frame.contains("New turn in saved conversation"),
                    "{frame}"
                );
                fixture.state.update(TuiEvent::SavedSessionsUpdated {
                    sessions: vec![],
                    next_offset: None,
                    backfill_complete: true,
                    notice: "Saved catalog changed".into(),
                });
                fixture.state.update(
                    results
                        .recv_timeout(timeout)
                        .expect("catalog update refreshes Threads"),
                );
            },
        );
    }

    #[test]
    fn holding_down_keeps_only_the_latest_large_preview_and_limits_first_paint() {
        let (mut fixture, results) = preview_fixture();
        fixture.state.replace_workflow_tasks_for_test(vec![]);
        let page = paged_sessions(
            &[
                ("a", "/work/demo-app"),
                ("b", "/work/demo-app"),
                ("c", "/work/demo-app"),
                ("d", "/work/demo-app"),
                ("e", "/work/demo-app"),
            ],
            None,
            true,
        );
        fixture.state.console.as_mut().unwrap().threads.catalog = Some(
            crate::session_catalog::SessionCatalog::from_page(&fixture.state.workspace_path, page),
        );
        let (started, starts) = mpsc::unbounded();
        let (release, proceed) = mpsc::unbounded();
        let timeout = std::time::Duration::from_secs(2);
        crate::console::preview::with_loader(
            move |session| {
                started.send(session.to_owned()).unwrap();
                proceed.recv_timeout(timeout).unwrap();
                Ok((0..250)
                    .map(|index| {
                        crate::transcript_state::ChatMessage::Assistant(format!(
                            "{session} message {index} {}",
                            "x".repeat(10_000)
                        ))
                    })
                    .collect())
            },
            || {
                select_saved_preview(&mut fixture, "");
                surface_key(&mut fixture, KeyCode::Down, KeyModifiers::NONE);
                assert_eq!(starts.recv_timeout(timeout).unwrap(), "a");
                for _ in 0..4 {
                    surface_key(&mut fixture, KeyCode::Down, KeyModifiers::NONE);
                }
                assert_eq!(
                    starts.recv_timeout(std::time::Duration::from_millis(80)),
                    Err(mpsc::RecvTimeoutError::Timeout)
                );
                release.send(()).unwrap();
                fixture.state.update(results.recv_timeout(timeout).unwrap());
                assert_eq!(starts.recv_timeout(timeout).unwrap(), "e");
                release.send(()).unwrap();
                fixture.state.update(results.recv_timeout(timeout).unwrap());
                let frame = draw_surface_fixture(&mut fixture, 160, 40);
                let laid_out = fixture
                    .state
                    .console
                    .as_ref()
                    .unwrap()
                    .preview
                    .laid_out_messages();
                assert!(
                    (1..=200).contains(&laid_out),
                    "laid out {laid_out} messages"
                );
                assert!(
                    frame.contains("Earlier messages are not shown in the preview."),
                    "{frame}"
                );
                assert!(
                    frame.contains("e message 50") && !frame.contains("a message"),
                    "{frame}"
                );
            },
        );
    }

    #[test]
    fn a_late_preview_result_for_an_old_selection_is_dropped() {
        let (mut fixture, results) = preview_fixture();
        crate::console::preview::with_loader(
            |session| {
                Ok(vec![crate::transcript_state::ChatMessage::Assistant(
                    session.into(),
                )])
            },
            || {
                select_saved_preview(&mut fixture, "saved parser");
                let previous = results
                    .recv_timeout(std::time::Duration::from_secs(2))
                    .unwrap();
                console_key(&mut fixture, 'u');
                select_saved_preview(&mut fixture, "other project");
                fixture.state.update(previous);
                let current = results
                    .recv_timeout(std::time::Duration::from_secs(2))
                    .unwrap();
                fixture.state.update(current);
            },
        );
        let frame = draw_surface_fixture(&mut fixture, 160, 40);
        assert!(
            frame.contains("Preview · Open Orca in /work/tools to work there"),
            "{frame}"
        );
        assert!(
            frame.lines().any(|line| line.contains("●  other")),
            "{frame}"
        );
        assert!(
            !frame.lines().any(|line| line.contains("●  saved")),
            "{frame}"
        );
    }

    #[test]
    fn previewing_while_a_turn_runs_keeps_streaming_into_the_current_conversation() {
        let (mut fixture, results) = preview_fixture();
        fixture.state.enter_running();
        load_preview(&mut fixture, &results, "saved parser");
        fixture.state.update(TuiEvent::MessageDelta(
            "Live response still streaming\n\n".into(),
        ));
        assert!(
            !draw_surface_fixture(&mut fixture, 160, 40).contains("Live response still streaming")
        );
        surface_key(&mut fixture, KeyCode::Enter, KeyModifiers::NONE);
        assert!(fixture.action_rx.is_empty());
        let frame = draw_surface_fixture(&mut fixture, 160, 40);
        assert!(
            frame.contains("Finish or stop the current turn first."),
            "{frame}"
        );
        surface_key(&mut fixture, KeyCode::Tab, KeyModifiers::NONE);
        assert!(
            draw_surface_fixture(&mut fixture, 160, 40).contains("Live response still streaming")
        );
    }

    #[test]
    fn enter_on_a_preview_switches_like_resume() {
        let (mut fixture, results) = preview_fixture();
        load_preview(&mut fixture, &results, "saved parser");
        surface_key(&mut fixture, KeyCode::Enter, KeyModifiers::NONE);
        assert!(
            matches!(fixture.action_rx.try_recv(), Ok(UserAction::ResumeSavedSession { session_id }) if session_id == "saved")
        );
        assert_eq!(fixture.state.status, AppStatus::Running);
    }

    #[test]
    fn oversized_saved_conversation_can_switch_without_loading_a_preview() {
        let (mut fixture, results) = preview_fixture();
        crate::console::preview::with_loader(
            |_| Err("This conversation is too large to preview.".into()),
            || select_saved_preview(&mut fixture, "saved"),
        );
        fixture
            .state
            .update(results.recv_timeout(Duration::from_secs(2)).unwrap());
        let frame = draw_surface_fixture(&mut fixture, 160, 40);
        assert!(
            frame.contains("This conversation is too large to preview."),
            "{frame}"
        );
        surface_key(&mut fixture, KeyCode::Enter, KeyModifiers::NONE);
        assert!(
            matches!(fixture.action_rx.try_recv(), Ok(UserAction::ResumeSavedSession { session_id }) if session_id == "saved")
        );
    }

    #[test]
    fn threads_and_preview_display_readable_windows_project_paths() {
        for (raw, display) in [
            (r"\\?\C:\work\tools", r"C:\work\tools"),
            (r"\\?\UNC\server\share\tools", r"\\server\share\tools"),
        ] {
            let display = if cfg!(windows) { display } else { raw };
            let mut fixture = console_threads_fixture();
            let page = paged_sessions(&[("saved project", raw)], None, true);
            fixture.state.console.as_mut().unwrap().threads.catalog =
                Some(crate::session_catalog::SessionCatalog::from_page(
                    &fixture.state.workspace_path,
                    page,
                ));
            let threads = draw_surface_fixture(&mut fixture, 160, 40);
            assert!(threads.contains(display), "{threads}");
            select_saved_preview(&mut fixture, "saved project");
            let preview = draw_surface_fixture(&mut fixture, 160, 40);
            assert!(
                preview.contains(&format!("Preview · Open Orca in {display}")),
                "{preview}"
            );
            if cfg!(windows) {
                assert!(!threads.contains(raw), "{threads}");
                assert!(!preview.contains(raw), "{preview}");
            }
            let catalog = fixture
                .state
                .console
                .as_ref()
                .unwrap()
                .threads
                .catalog
                .as_ref()
                .unwrap();
            assert_eq!(catalog.sessions()[0].cwd, raw);
        }
    }

    #[test]
    fn a_forked_conversation_can_switch_from_its_preview() {
        let (mut fixture, results) = preview_fixture();
        let mut page = paged_sessions(&[("forked parser", "/work/demo-app")], None, true);
        page.sessions[0].parent_id = Some("source".into());
        page.sessions[0].forked = true;
        fixture.state.console.as_mut().unwrap().threads.catalog = Some(
            crate::session_catalog::SessionCatalog::from_page(&fixture.state.workspace_path, page),
        );
        load_preview(&mut fixture, &results, "forked parser");
        surface_key(&mut fixture, KeyCode::Enter, KeyModifiers::NONE);
        assert!(
            matches!(fixture.action_rx.try_recv(), Ok(UserAction::ResumeSavedSession { session_id }) if session_id == "forked parser")
        );
    }

    #[test]
    fn another_projects_preview_refuses_to_switch_and_names_its_path() {
        let (mut fixture, results) = preview_fixture();
        load_preview(&mut fixture, &results, "other project");
        surface_key(&mut fixture, KeyCode::Enter, KeyModifiers::NONE);
        assert!(fixture.action_rx.is_empty());
        let frame = draw_surface_fixture(&mut fixture, 160, 40);
        assert!(
            frame.contains("Preview · Open Orca in /work/tools to work there"),
            "{frame}"
        );
    }

    #[test]
    fn enter_on_a_preview_reports_the_hosted_runtime_refusal() {
        let _home = crate::test_support::isolate_orca_home();
        let directory = tempfile::tempdir().unwrap();
        let mut run_config = test_run_config();
        run_config.cwd = Some(directory.path().to_owned());
        run_config.history_mode = orca_core::config::HistoryMode::Record;
        let runtime = orca_runtime::runtime_host::RuntimeHost::start().unwrap();
        let host = runtime.handle();
        let current = host
            .start_thread(run_config.clone(), "Current conversation")
            .unwrap();
        let current_id = current.session_id().unwrap().to_owned();
        current
            .typed_surface()
            .set_goal(
                &current_id,
                "Keep working on the parser".into(),
                chrono::Utc::now().timestamp(),
            )
            .unwrap();
        let (mut fixture, results) = preview_fixture();
        fixture
            .state
            .replace_session_identity_for_test(Some(current_id.clone()), None);
        load_preview(&mut fixture, &results, "saved parser");
        surface_key(&mut fixture, KeyCode::Enter, KeyModifiers::NONE);
        let UserAction::ResumeSavedSession { session_id } = fixture.action_rx.try_recv().unwrap()
        else {
            panic!("expected a resume request");
        };
        let config = Arc::new(Mutex::new(run_config));
        let (root_events, runtime_events) = mpsc::unbounded();
        let mut events = root_events.clone();
        let mut attachment = crate::protocol::SessionAttachmentId::new(1);
        let routing = Arc::new(Mutex::new(
            crate::attachment_routing::AttachmentRouting::new(attachment),
        ));
        let mut current = Some(current);
        crate::hosted_session_lifecycle::handle_hosted_session_action(
            crate::hosted_session_lifecycle::HostedSessionAction::ResumeSaved { session_id },
            &mut current,
            &host,
            &config,
            &fixture.preloaded,
            &crate::bridge::PendingWorkflowNotifications::new(),
            &root_events,
            &mut events,
            &mut attachment,
            &routing,
            &crate::operation_controller::TuiSurfaceTaskControl::isolated_for_test(),
        );
        let refusal = runtime_events.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(
            matches!(&refusal, TuiEvent::OperationRejected(text) if text == "current conversation has active work")
        );
        fixture.state.update(refusal);
        assert_eq!(
            fixture.state.current_session_id(),
            Some(current_id.as_str())
        );
        assert_eq!(fixture.state.status, AppStatus::Idle);
        assert!(
            draw_surface_fixture(&mut fixture, 160, 40)
                .contains("current conversation has active work")
        );
        current.unwrap().shutdown().unwrap();
        runtime.shutdown().unwrap();
    }

    #[test]
    fn a_missing_session_file_shows_an_inline_error() {
        let (mut fixture, results) = preview_fixture();
        let before = fixture.state.transcript.messages.len();
        crate::console::preview::with_loader(
            |_| Err("Saved conversation is missing.".into()),
            || select_saved_preview(&mut fixture, "saved parser"),
        );
        fixture.state.update(
            results
                .recv_timeout(std::time::Duration::from_secs(2))
                .unwrap(),
        );
        let frame = draw_surface_fixture(&mut fixture, 160, 40);
        assert!(frame.contains("Saved conversation is missing."), "{frame}");
        assert_eq!(fixture.state.transcript.messages.len(), before);
    }

    #[test]
    fn golden_console_preview() {
        for (query, kind) in [
            ("saved parser", "console-preview-160x40"),
            ("other project", "console-preview-other-project-160x40"),
        ] {
            let (mut fixture, results) = preview_fixture();
            load_preview(&mut fixture, &results, query);
            let frame = draw_surface_fixture(&mut fixture, 160, 40);
            crate::test_support::assert_golden(kind, &frame);
        }
    }

    #[test]
    fn surfaces_without_a_selection_offer_only_view_hints() {
        let mut fixture = usage_fixture();
        submit_slash(&mut fixture, "/status");
        route_surface_event(&mut fixture, Event::Paste("zzzz".into()));
        let frame = draw_surface_fixture(&mut fixture, 160, 40);
        assert!(!frame.contains("Ctrl+Y to copy the value"), "{frame}");
        assert!(
            frame.contains("Tab to switch tabs") && frame.contains("Esc to close"),
            "{frame}"
        );
    }

    #[test]
    fn mcp_enter_keeps_the_filtered_server_in_panel_and_pages() {
        for (width, height) in [(90, 30), (120, 34), (160, 40)] {
            let mut fixture = mcp_surface_fixture();
            draw_surface_fixture(&mut fixture, width, height);
            if width >= 100 {
                console_key(&mut fixture, 'o');
            }
            route_surface_event(&mut fixture, Event::Paste("docs".into()));
            let before = draw_surface_fixture(&mut fixture, width, height);
            assert_eq!(
                before.contains("/mcp__docs__summarize"),
                width == 160,
                "{before}"
            );
            surface_key(&mut fixture, KeyCode::Enter, KeyModifiers::NONE);
            let after = draw_surface_fixture(&mut fixture, width, height);
            assert!(after.contains("/mcp__docs__summarize"), "{after}");
            let surface = fixture.state.command_surface.as_ref().unwrap();
            let view =
                crate::surfaces::view(&fixture.state, surface, surface.input_width(&fixture.state));
            assert_eq!(surface.query, "docs");
            assert_eq!(view.items[surface.selected].id, "docs");
            assert_eq!(surface.detail_open, width < 160);
        }
    }

    #[test]
    fn a_page_in_the_console_draws_its_detail_in_the_details_column() {
        let mut fixture = mcp_surface_fixture();
        draw_surface_fixture(&mut fixture, 160, 40);
        console_key(&mut fixture, 'o');
        let buffer = draw_fixture_buffer(&mut fixture, 160, 40);
        let details = (1..40)
            .map(|y| {
                (113..160)
                    .map(|x| buffer[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect::<Vec<_>>();
        assert!(
            details
                .iter()
                .any(|row| row.contains("/mcp__docs__summarize")),
            "{details:?}"
        );
        let area = fixture.state.painted_surface_area.unwrap();
        assert_eq!((area.x, area.y, area.width, area.height), (35, 1, 77, 39));
        assert!(fixture.state.viewport.input_area.is_none());
    }

    #[test]
    fn escape_closes_a_page_with_external_details_after_growing_the_terminal() {
        let mut fixture = saved_sessions_fixture();
        draw_surface_fixture(&mut fixture, 120, 34);
        console_key(&mut fixture, 'o');
        draw_surface_fixture(&mut fixture, 120, 34);
        surface_key(&mut fixture, KeyCode::Char(' '), KeyModifiers::NONE);
        assert!(fixture.state.command_surface.as_ref().unwrap().detail_open);
        draw_surface_fixture(&mut fixture, 160, 40);
        surface_key(&mut fixture, KeyCode::Esc, KeyModifiers::NONE);
        assert!(fixture.state.command_surface.is_none());
    }

    #[test]
    fn external_details_do_not_arm_the_narrow_preview() {
        for (mut fixture, key) in [
            (saved_sessions_fixture(), KeyCode::Char(' ')),
            (mcp_surface_fixture(), KeyCode::Enter),
        ] {
            draw_surface_fixture(&mut fixture, 160, 40);
            console_key(&mut fixture, 'o');
            let wide = draw_surface_fixture(&mut fixture, 160, 40);
            assert!(!wide.contains("Space to preview"));
            surface_key(&mut fixture, key, KeyModifiers::NONE);
            assert!(!fixture.state.command_surface.as_ref().unwrap().detail_open);
            let narrow = draw_surface_fixture(&mut fixture, 120, 34);
            assert!(narrow.contains("Space to preview"), "{narrow}");
            surface_key(&mut fixture, key, KeyModifiers::NONE);
            assert!(draw_surface_fixture(&mut fixture, 120, 34).contains("Space to return"));
            draw_surface_fixture(&mut fixture, 160, 40);
            assert!(draw_surface_fixture(&mut fixture, 120, 34).contains("Space to preview"));
        }
    }

    #[test]
    fn surface_width_decisions_follow_the_painted_width() {
        let mut fixture = saved_sessions_fixture();
        draw_surface_fixture(&mut fixture, 120, 34);
        console_key(&mut fixture, 'o');
        draw_surface_fixture(&mut fixture, 120, 34);
        assert_eq!(fixture.state.painted_surface_area.unwrap().width, 92);
        surface_key(&mut fixture, KeyCode::Char(' '), KeyModifiers::NONE);
        let frame = draw_surface_fixture(&mut fixture, 120, 34);
        assert!(
            frame.contains("History Healthy") && !frame.contains("Fix auth refresh"),
            "{frame}"
        );
    }

    #[test]
    fn slash_command_in_the_console_opens_in_the_center() {
        let mut fixture = Fixture::new();
        draw_surface_fixture(&mut fixture, 160, 40);
        console_key(&mut fixture, 't');
        submit_slash(&mut fixture, "/status");
        let frame = draw_surface_fixture(&mut fixture, 160, 40);
        assert!(
            frame.lines().nth(1).unwrap().contains("Usage & status"),
            "{frame}"
        );
        assert!(fixture.state.viewport.transcript_area.is_none());
        assert_eq!(fixture.state.command_surface.as_ref().unwrap().tab, 1);
    }

    #[test]
    fn resume_in_the_console_focuses_the_threads_search() {
        let mut fixture = console_threads_fixture();
        fixture.state.console.as_mut().unwrap().focus = crate::console::ConsoleFocus::Center;
        submit_slash(&mut fixture, "/resume todo");
        let console = fixture.state.console.as_ref().unwrap();
        assert_eq!(console.focus, crate::console::ConsoleFocus::Threads);
        assert_eq!(console.threads.query, "todo");
        assert!(fixture.state.command_surface.is_none());
        let frame = draw_surface_fixture(&mut fixture, 160, 40);
        assert!(
            frame.contains("No matches") && !frame.contains("+ New thread"),
            "{frame}"
        );
    }

    #[test]
    fn resume_query_waits_then_selects_a_matching_conversation() {
        for navigate in [false, true] {
            let mut fixture = console_threads_fixture();
            fixture.state.console.as_mut().unwrap().focus = crate::console::ConsoleFocus::Center;
            let (events, results) = mpsc::unbounded();
            fixture.state.console_event_tx = Some(events);
            let (release, proceed) = mpsc::bounded(1);
            let timeout = Duration::from_secs(2);
            crate::console::catalog_loading::with_catalog_loader(
                move |workspace, _, query| {
                    assert_eq!(query, Some("parser"));
                    proceed.recv_timeout(timeout).unwrap();
                    Ok(paged_sessions(&[("parser", workspace)], None, true))
                },
                || {
                    submit_slash(&mut fixture, "/resume parser");
                    let frame = draw_surface_fixture(&mut fixture, 160, 40);
                    assert!(frame.contains("Searching…"), "{frame}");
                    surface_key(&mut fixture, KeyCode::Enter, KeyModifiers::NONE);
                    assert!(fixture.action_rx.is_empty(), "Enter must wait for search");
                    if navigate {
                        surface_key(&mut fixture, KeyCode::Home, KeyModifiers::NONE);
                    }
                    release.send(()).unwrap();
                    fixture.state.update(results.recv_timeout(timeout).unwrap());
                    draw_surface_fixture(&mut fixture, 160, 40);
                    surface_key(&mut fixture, KeyCode::Enter, KeyModifiers::NONE);
                    let action = fixture.action_rx.try_recv().unwrap();
                    assert!(
                        matches!(action, UserAction::ResumeSavedSession { session_id } if session_id == "parser")
                    );
                },
            );
        }
    }

    fn focus_overview(fixture: &mut Fixture) {
        use crate::console::ConsoleFocus::Details;
        while fixture.state.console.as_ref().unwrap().focus != Details {
            surface_key(fixture, KeyCode::Tab, KeyModifiers::NONE);
        }
    }

    fn open_overview_shell(fixture: &mut Fixture) {
        let mut tasks = fixture.state.workflow_tasks().to_vec();
        tasks.push(
            serde_json::from_value(serde_json::json!({
                "id": "shell", "type": "shell", "status": "completed",
                "description": "Shell command", "createdAtMs": 1,
            }))
            .unwrap(),
        );
        fixture.state.apply_workflow_tasks_for_test(tasks);
        click_console_row(fixture, "Shell command · done", 117);
        assert!(crate::console::overview::shell_output_open(&fixture.state));
    }

    #[test]
    fn overview_shell_output_scrolls_and_reopens_at_the_top() {
        use crate::transcript_state::ChatMessage;
        let mut fixture = console_threads_fixture();
        fixture.state.push_message(ChatMessage::ToolCall {
            id: "command".into(),
            name: "bash".into(),
            status: "completed".into(),
            target: None,
            output: Some(
                serde_json::json!({
                    "task_id": "shell", "state": "completed", "return_reason": "completed",
                    "output": (0..64).map(|n| format!("Output line {n:02}\n")).collect::<String>(),
                })
                .to_string(),
            ),
            diff: None,
            kind: None,
            expanded: true,
        });
        open_overview_shell(&mut fixture);
        let frame = draw_surface_fixture(&mut fixture, 160, 40);
        assert!(
            frame.contains("Output line 00") && !frame.contains("Output line 63"),
            "{frame}"
        );
        surface_key(&mut fixture, KeyCode::PageDown, KeyModifiers::NONE);
        let frame = draw_surface_fixture(&mut fixture, 160, 40);
        assert!(
            frame.contains("Output line 63") && !frame.contains("Output line 00"),
            "{frame}"
        );
        fixture
            .route(
                BatchedInputEvent::ScrollAt {
                    lines: -3,
                    column: 60,
                    row: 5,
                },
                Instant::now(),
                || Ok(()),
            )
            .unwrap();
        assert!(!draw_surface_fixture(&mut fixture, 160, 40).contains("Output line 63"));
        click_console_row(&mut fixture, "Shell command · done", 117);
        assert!(draw_surface_fixture(&mut fixture, 160, 40).contains("Output line 00"));
    }

    #[test]
    fn overview_drills_into_review_plan_and_usage_by_keyboard_or_click() {
        for click in [false, true] {
            for (steps, label, detail, back) in [
                (0, "Review", "src/parser.rs", KeyCode::Left),
                (1, "Plan", "Add a regression case", KeyCode::Esc),
                (2, "Usage", "Cache hit rate", KeyCode::Left),
            ] {
                let mut fixture = console_threads_fixture();
                set_usage_totals(&mut fixture, 100, 0.5);
                crate::console::review::fixture_snapshot(&mut fixture.state);
                focus_overview(&mut fixture);
                let frame = draw_surface_fixture(&mut fixture, 160, 40);
                assert!(
                    frame.contains("Review · +1 −1")
                        && frame.contains("Plan · 2 steps")
                        && frame.contains("Usage · $0.50 · cache 90%"),
                    "{frame}"
                );
                if click {
                    click_console_row(&mut fixture, &format!("{label} ·"), 117);
                } else {
                    for _ in 0..steps {
                        surface_key(&mut fixture, KeyCode::Down, KeyModifiers::NONE);
                    }
                    surface_key(&mut fixture, KeyCode::Enter, KeyModifiers::NONE);
                }
                let frame = draw_surface_fixture(&mut fixture, 160, 40);
                assert!(
                    frame.contains(&format!("← Overview · {label}")) && frame.contains(detail),
                    "{frame}"
                );
                if label == "Review" {
                    surface_key(&mut fixture, KeyCode::Enter, KeyModifiers::NONE);
                    assert!(draw_surface_fixture(&mut fixture, 160, 40).contains("new parser"));
                    surface_key(&mut fixture, KeyCode::Esc, KeyModifiers::NONE);
                    assert!(
                        draw_surface_fixture(&mut fixture, 160, 40).contains("← Overview · Review")
                    );
                }
                surface_key(&mut fixture, back, KeyModifiers::NONE);
                assert!(!draw_surface_fixture(&mut fixture, 160, 40).contains("← Overview"));
            }
        }
    }

    #[test]
    fn overview_live_agent_opens_its_conversation_with_enter_or_click() {
        for click in [false, true] {
            let mut fixture = console_threads_fixture();
            focus_overview(&mut fixture);
            if click {
                click_console_row(&mut fixture, "Review the test case · running", 117);
            } else {
                for _ in 0..4 {
                    surface_key(&mut fixture, KeyCode::Down, KeyModifiers::NONE);
                }
                surface_key(&mut fixture, KeyCode::Enter, KeyModifiers::NONE);
            }
            assert!(
                matches!(fixture.action_rx.try_recv(), Ok(UserAction::FocusChildThread { task_id, expected_revision: 7 }) if task_id == "reviewer")
            );
        }
    }

    #[test]
    fn overview_items_and_conversation_changes_replace_shell_output() {
        for label in [
            "Review the test case · running",
            "Usage ·",
            "Background workflow · running",
            "Saved helper",
        ] {
            let mut fixture = console_threads_fixture();
            let mut tasks = fixture.state.workflow_tasks().to_vec();
            tasks.push(
                serde_json::from_value(serde_json::json!({
                    "id": "workflow", "type": "workflow", "status": "running",
                    "description": "Background workflow", "createdAtMs": 2,
                }))
                .unwrap(),
            );
            fixture.state.replace_workflow_tasks_for_test(tasks);
            if label == "Saved helper" {
                fixture
                    .state
                    .replace_session_identity_for_test(Some("saved".into()), None);
            }
            open_overview_shell(&mut fixture);
            click_console_row(&mut fixture, label, 117);
            assert!(
                !crate::console::overview::shell_output_open(&fixture.state),
                "{label}"
            );
            if label == "Saved helper" {
                assert!(
                    draw_surface_fixture(&mut fixture, 160, 40)
                        .contains("Agent conversation, read only")
                );
            }
        }

        let mut fixture = console_threads_fixture();
        open_overview_shell(&mut fixture);
        fixture.state.update(TuiEvent::ChildFocusChanged {
            task_id: Some("reviewer".into()),
        });
        assert!(!crate::console::overview::shell_output_open(&fixture.state));
    }

    #[test]
    fn overview_returns_from_tasks_workspace_to_the_open_agent() {
        let mut fixture = console_threads_fixture();
        let mut tasks = fixture.state.workflow_tasks().to_vec();
        tasks.push(
            serde_json::from_value(serde_json::json!({
                "id": "workflow", "type": "workflow", "status": "running",
                "description": "Background workflow", "createdAtMs": 1,
            }))
            .unwrap(),
        );
        fixture.state.replace_workflow_tasks_for_test(tasks);
        fixture.state.update(TuiEvent::ChildFocusChanged {
            task_id: Some("reviewer".into()),
        });
        click_console_row(&mut fixture, "Background workflow · running", 117);
        assert_eq!(fixture.state.panel_mode, crate::types::PanelMode::Agents);
        click_console_row(&mut fixture, "Review the test case · running · open", 117);
        assert_eq!(
            fixture.state.panel_mode,
            crate::types::PanelMode::Conversation
        );
        assert_eq!(
            fixture.state.console.as_ref().unwrap().focus,
            crate::console::ConsoleFocus::Center
        );
        assert!(
            draw_surface_fixture(&mut fixture, 160, 40).contains("← Main · Review the test case")
        );
        assert!(fixture.action_rx.is_empty());
    }

    #[test]
    fn overview_keeps_parent_agents_visible_while_a_child_is_open() {
        let mut fixture = console_threads_fixture();
        fixture.state.main_session_behind_child = fixture.state.surface_session.clone();
        fixture.state.background_workflow_tasks = fixture.state.workflow_tasks().to_vec();
        fixture.state.set_conversation_target(
            orca_core::conversation::ConversationTarget::subagent("reviewer"),
        );
        fixture.state.focused_workflow_tasks.clear();
        fixture.state.console.as_mut().unwrap().details_tab = crate::console::DetailsTab::Overview;
        focus_overview(&mut fixture);
        let frame = draw_surface_fixture(&mut fixture, 160, 40);
        assert!(
            frame.contains("Subagents · 1")
                && frame.contains("Review the test case · running · open"),
            "{frame}"
        );

        fixture.state.background_workflow_tasks[0].description =
            "mock_stream_release_marker with a long agent title".into();
        let frame = draw_surface_fixture(&mut fixture, 148, 40);
        let row = frame
            .lines()
            .find(|line| line.contains("●   mock_stream"))
            .expect("the Overview shows the open agent");
        assert!(row.ends_with("… · running · open"), "{row}");
    }

    #[test]
    fn clicking_child_header_returns_to_main() {
        let mut fixture = console_threads_fixture();
        fixture.state.main_session_behind_child = fixture.state.surface_session.clone();
        fixture.state.set_conversation_target(
            orca_core::conversation::ConversationTarget::subagent("reviewer"),
        );
        fixture.state.console.as_mut().unwrap().details_tab = crate::console::DetailsTab::Overview;
        draw_surface_fixture(&mut fixture, 160, 40);
        route_surface_event(&mut fixture, mouse_down(117, 1));
        assert!(
            fixture.action_rx.is_empty(),
            "Overview is outside the child header"
        );
        route_surface_event(&mut fixture, mouse_down(2, 1));
        assert!(
            fixture.action_rx.is_empty(),
            "Threads is outside the child header"
        );
        let mut config = fixture.config.clone();
        let shared = fixture.shared_config.clone();
        crate::console::actions::handle_column_click(
            &mut fixture.state,
            match mouse_down(36, 1) {
                Event::Mouse(mouse) => mouse,
                _ => unreachable!(),
            },
            &mut config,
            &shared,
            &fixture.action_tx,
        );
        assert!(matches!(
            fixture.action_rx.try_recv(),
            Ok(UserAction::ReturnToParentThread)
        ));
    }

    #[test]
    fn console_thread_switch_from_agent_after_main_ends() {
        use crate::types::SideParentStatus;

        for (completion, expected) in [
            ("success", SideParentStatus::Finished),
            ("failed", SideParentStatus::Failed),
            ("interrupted", SideParentStatus::Interrupted),
            ("running", SideParentStatus::Running),
        ] {
            for preview in [false, true] {
                let (mut fixture, results) = preview_fixture();
                fixture.state.update(TuiEvent::FinishedChildProjection {
                    task_id: "reviewer".into(),
                    main_status: SideParentStatus::Running,
                    projection: None,
                    closed_queue: None,
                });
                if completion != "running" {
                    let event = TuiEvent::SessionCompleted {
                        status: completion.into(),
                    };
                    let parent_status =
                        crate::attachment_routing::side_parent_status_for_event(&event).unwrap();
                    fixture
                        .state
                        .update(TuiEvent::SideParentStatusChanged(parent_status));
                }
                assert_eq!(fixture.state.main_behind_child, Some(expected));
                assert_eq!(fixture.state.status, AppStatus::Idle);

                if preview {
                    load_preview(&mut fixture, &results, "saved parser");
                    surface_key(&mut fixture, KeyCode::Enter, KeyModifiers::NONE);
                } else {
                    click_console_row(&mut fixture, "+ New thread", 2);
                }
                if expected == SideParentStatus::Running {
                    assert!(fixture.action_rx.is_empty());
                    let frame = draw_surface_fixture(&mut fixture, 160, 40);
                    let notice = if preview {
                        "Finish or stop the current turn first."
                    } else {
                        "The current conversation is"
                    };
                    assert!(frame.contains(notice), "{frame}");
                    continue;
                }

                assert!(
                    matches!(
                        fixture.action_rx.try_recv(),
                        Ok(UserAction::ReturnToParentThread)
                    ),
                    "main={completion}, preview={preview}"
                );
                let session_id = if preview {
                    assert!(matches!(
                        fixture.action_rx.try_recv(),
                        Ok(UserAction::ResumeSavedSession { session_id }) if session_id == "saved"
                    ));
                    "saved"
                } else {
                    assert!(matches!(
                        fixture.action_rx.try_recv(),
                        Ok(UserAction::NewSession)
                    ));
                    "new"
                };
                assert_eq!(fixture.state.status, AppStatus::Running);
                fixture
                    .state
                    .update(TuiEvent::SessionProjectionReset(Box::new(
                        crate::surface_projection::SurfaceProjectionState {
                            cursor: crate::surface_projection::test_surface_cursor(1),
                            session_id: Some(session_id.into()),
                            title: "Another conversation".into(),
                            usage_revision: 1,
                            usage: Default::default(),
                            context_revision: 1,
                            context_used_tokens: 0,
                            context_limit_tokens: 128_000,
                            workflow_tasks: vec![],
                            current_goal: None,
                            foreground_operation_id: None,
                            recoverable_operation_id: None,
                            goal_presentation: None,
                            session_presentation: None,
                            mcp_catalog: Default::default(),
                        },
                    )));
                if !preview {
                    fixture.state.update(TuiEvent::NewSessionStarted);
                }
                assert_eq!(fixture.state.current_session_id(), Some(session_id));
                assert!(fixture.state.conversation_target().task_id().is_none());
                assert_eq!(fixture.state.status, AppStatus::Idle);
            }
        }
    }

    #[test]
    fn overview_saved_agent_from_the_preview_is_read_only() {
        let (mut fixture, results) = preview_fixture();
        let catalog = fixture
            .state
            .console
            .as_mut()
            .unwrap()
            .threads
            .catalog
            .as_mut()
            .unwrap();
        let mut sessions = catalog.sessions().to_vec();
        let mut sibling = paged_sessions(&[("saved-sibling", "/work/demo-app")], None, true)
            .sessions
            .remove(0);
        sibling.parent_id = Some("saved".into());
        sibling.title = "Saved reviewer".into();
        sessions.push(sibling);
        catalog.replace_page(orca_runtime::history::SessionSummaryPage {
            sessions,
            next_offset: None,
            backfill_complete: true,
        });
        load_preview(&mut fixture, &results, "saved parser");
        assert!(draw_surface_fixture(&mut fixture, 160, 40).contains("Subagents · 2"));
        crate::console::preview::with_loader(
            |session| {
                Ok(vec![crate::transcript_state::ChatMessage::Assistant(
                    format!("Transcript for {session}"),
                )])
            },
            || click_console_row(&mut fixture, "Saved helper", 117),
        );
        fixture
            .state
            .update(results.recv_timeout(Duration::from_secs(2)).unwrap());
        let frame = draw_surface_fixture(&mut fixture, 160, 40);
        assert!(
            frame.contains("Preview · Agent conversation, read only")
                && frame.contains("Transcript for saved-child")
                && frame.contains("Saved reviewer"),
            "{frame}"
        );
        crate::console::preview::with_loader(
            |session| {
                Ok(vec![crate::transcript_state::ChatMessage::Assistant(
                    format!("Transcript for {session}"),
                )])
            },
            || click_console_row(&mut fixture, "Saved reviewer", 117),
        );
        fixture
            .state
            .update(results.recv_timeout(Duration::from_secs(2)).unwrap());
        let frame = draw_surface_fixture(&mut fixture, 160, 40);
        assert!(
            frame.contains("Transcript for saved-sibling") && frame.contains("Saved helper"),
            "{frame}"
        );
        let draft = textarea_text(&fixture.textarea);
        route_surface_event(&mut fixture, Event::Paste("read-only input".into()));
        surface_key(&mut fixture, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(textarea_text(&fixture.textarea), draft);
        assert!(
            fixture.action_rx.is_empty(),
            "saved agents must stay read only"
        );
        surface_key(&mut fixture, KeyCode::Esc, KeyModifiers::NONE);
        assert!(
            !draw_surface_fixture(&mut fixture, 160, 40).contains("Agent conversation, read only")
        );
    }

    #[test]
    fn overview_collapses_sections_and_toggles_the_full_background_task_list() {
        let mut fixture = console_threads_fixture();
        let mut tasks = fixture.state.workflow_tasks().to_vec();
        for n in 1..=6 {
            tasks.push(serde_json::from_value(serde_json::json!({
                "id": format!("task-{n}"), "type": if n == 1 { "shell" } else { "workflow" },
                "status": "running", "description": format!("Background job {n}"), "createdAtMs": n,
                "publicationRevision": n,
            })).unwrap());
        }
        fixture.state.replace_workflow_tasks_for_test(tasks);
        focus_overview(&mut fixture);
        let frame = draw_surface_fixture(&mut fixture, 160, 40);
        assert!(
            frame.contains("▾ Background tasks · 6")
                && frame.contains("Background job 5")
                && !frame.contains("Background job 6"),
            "{frame}"
        );
        click_console_row(&mut fixture, "▾ Subagents", 117);
        assert!(draw_surface_fixture(&mut fixture, 160, 40).contains("▸ Subagents · 1"));
        click_console_row(&mut fixture, "▾ Background tasks", 117);
        let frame = draw_surface_fixture(&mut fixture, 160, 40);
        assert!(
            frame.contains("▸ Background tasks · 6")
                && !frame.contains("Background job 5")
                && !frame.contains("See all")
        );
        surface_key(&mut fixture, KeyCode::Enter, KeyModifiers::NONE);
        click_console_row(&mut fixture, "Background job 2", 117);
        assert!(draw_surface_fixture(&mut fixture, 160, 40).contains("Focus Background job 2"));
        surface_key(&mut fixture, KeyCode::Esc, KeyModifiers::NONE);
        click_console_row(&mut fixture, "See all", 117);
        let frame = draw_surface_fixture(&mut fixture, 160, 40);
        assert!(frame.contains("Background job 6"), "{frame}");
        assert!(frame.contains("Show fewer"), "{frame}");

        click_console_row(&mut fixture, "Show fewer", 117);
        let frame = draw_surface_fixture(&mut fixture, 160, 40);
        assert!(!frame.contains("Background job 6"), "{frame}");
        assert!(frame.contains("See all"), "{frame}");

        surface_key(&mut fixture, KeyCode::Enter, KeyModifiers::NONE);
        let frame = draw_surface_fixture(&mut fixture, 160, 40);
        assert!(frame.contains("Background job 6"), "{frame}");
        assert!(frame.contains("Show fewer"), "{frame}");

        surface_key(&mut fixture, KeyCode::Enter, KeyModifiers::NONE);
        let frame = draw_surface_fixture(&mut fixture, 160, 40);
        assert!(!frame.contains("Background job 6"), "{frame}");
        assert!(frame.contains("See all"), "{frame}");
    }

    #[test]
    fn overview_hides_empty_sections_and_plan() {
        let mut fixture = Fixture::new();
        draw_surface_fixture(&mut fixture, 160, 40);
        console_key(&mut fixture, 't');
        let frame = draw_surface_fixture(&mut fixture, 160, 40);
        assert!(
            frame.contains("Review · No changes")
                && !frame.contains("Subagents ·")
                && !frame.contains("Background tasks ·")
                && !frame.contains("Plan ·"),
            "{frame}"
        );
        crate::test_support::assert_golden("console-overview-160x40", &frame);
    }

    #[test]
    fn cost_in_the_console_opens_overview_usage() {
        let mut fixture = console_threads_fixture();
        fixture.state.console.as_mut().unwrap().focus = crate::console::ConsoleFocus::Center;
        submit_slash(&mut fixture, "/cost");
        let console = fixture.state.console.as_ref().unwrap();
        assert_eq!(console.focus, crate::console::ConsoleFocus::Details);
        assert_eq!(console.details_tab, crate::console::DetailsTab::Usage);
        assert!(fixture.state.command_surface.is_none());
        let frame = draw_surface_fixture(&mut fixture, 160, 40);
        assert!(frame.contains("← Overview · Usage"));
    }

    #[test]
    fn ctrl_o_round_trip_keeps_query_tab_selection_and_form() {
        let mut fixture = mcp_surface_fixture();
        draw_surface_fixture(&mut fixture, 160, 40);
        surface_key(&mut fixture, KeyCode::Down, KeyModifiers::NONE);
        surface_key(&mut fixture, KeyCode::Enter, KeyModifiers::NONE);
        route_surface_event(&mut fixture, Event::Paste("work notes".into()));
        surface_key(&mut fixture, KeyCode::Tab, KeyModifiers::NONE);
        fixture.state.command_surface.as_mut().unwrap().query = "notes".into();
        let expected = fixture.state.command_surface.as_ref().unwrap();
        let selection = (
            expected.tab,
            expected.selected,
            expected.form.as_ref().unwrap().focus,
        );
        console_key(&mut fixture, 'o');
        draw_surface_fixture(&mut fixture, 160, 40);
        assert_eq!(fixture.state.painted_surface_area.unwrap().y, 1);
        console_key(&mut fixture, 'o');
        let frame = draw_surface_fixture(&mut fixture, 160, 40);
        assert!(frame.contains("work notes"), "{frame}");
        assert!(fixture.state.painted_surface_area.unwrap().y > 1);
        let surface = fixture.state.command_surface.as_ref().unwrap();
        assert_eq!(surface.query, "notes");
        assert_eq!(
            (
                surface.tab,
                surface.selected,
                surface.form.as_ref().unwrap().focus
            ),
            selection
        );
    }

    #[test]
    fn console_model_form_keeps_the_full_approval_choices_visible() {
        let mut fixture = usage_fixture();
        draw_surface_fixture(&mut fixture, 160, 40);
        console_key(&mut fixture, 't');
        submit_slash(&mut fixture, "/model");
        let frame = draw_surface_fixture(&mut fixture, 160, 40);
        assert!(frame.contains("○ plan"), "{frame}");
    }

    #[test]
    fn threads_usage_entry_opens_overview_usage() {
        for click in [false, true] {
            let mut fixture = console_threads_fixture();
            if click {
                let frame = draw_surface_fixture(&mut fixture, 160, 40);
                let row = frame
                    .lines()
                    .position(|line| line.chars().take(34).collect::<String>().trim() == "Usage")
                    .unwrap();
                route_surface_event(&mut fixture, mouse_down(2, row as u16));
            } else {
                surface_key(&mut fixture, KeyCode::End, KeyModifiers::NONE);
                surface_key(&mut fixture, KeyCode::Enter, KeyModifiers::NONE);
            }
            let frame = draw_surface_fixture(&mut fixture, 160, 40);
            assert!(frame.contains("← Overview · Usage"), "{frame}");
            assert!(fixture.state.command_surface.is_none());
        }
    }

    #[test]
    fn golden_console_pages() {
        let mcp = mcp_surface_fixture();
        let mut model = usage_fixture();
        submit_slash(&mut model, "/model");
        for (mut fixture, width, height, golden) in [
            (mcp, 160, 40, "console-page-mcp-160x40"),
            (model, 160, 40, "console-page-model-160x40"),
            (
                saved_sessions_fixture(),
                120,
                34,
                "console-page-sessions-120x34",
            ),
        ] {
            fixture.state.workspace_path = "/work/demo-app".into();
            draw_surface_fixture(&mut fixture, width, height);
            console_key(&mut fixture, 'o');
            let frame = draw_surface_fixture(&mut fixture, width, height);
            if width == 120 {
                assert!(
                    frame.contains("Fix auth refresh")
                        && frame.contains("Review the release checklist")
                        && frame.contains("Space to preview"),
                    "{frame}"
                );
                surface_key(&mut fixture, KeyCode::Char(' '), KeyModifiers::NONE);
                let detail = draw_surface_fixture(&mut fixture, width, height);
                assert!(
                    detail.contains("History Healthy")
                        && detail.contains("Space to return")
                        && !detail.contains("Fix auth refresh"),
                    "{detail}"
                );
            }
            crate::test_support::assert_golden(golden, &frame);
        }
    }

    #[test]
    fn top_bar_shows_review_diff_stats() {
        let mut fixture = console_conversation_fixture();
        draw_surface_fixture(&mut fixture, 160, 40);
        console_key(&mut fixture, 't');
        crate::console::review::fixture_snapshot(&mut fixture.state);
        let frame = draw_surface_fixture(&mut fixture, 160, 40);
        let top = frame.lines().next().unwrap();
        assert!(
            top.contains("git:review-demo") && top.contains("+1 −1"),
            "{frame}"
        );
        surface_key(&mut fixture, KeyCode::Tab, KeyModifiers::NONE);
        surface_key(&mut fixture, KeyCode::Enter, KeyModifiers::NONE);
        let review = draw_surface_fixture(&mut fixture, 160, 40);
        assert!(review.contains("← Overview · Review"));
        crate::test_support::assert_golden("console-review-160x40", &review);
        surface_key(&mut fixture, KeyCode::Enter, KeyModifiers::NONE);
        let frame = draw_surface_fixture(&mut fixture, 160, 40);
        assert!(
            frame.contains("new parser") && frame.contains("Esc to return"),
            "{frame}"
        );
        crate::test_support::assert_golden("console-review-diff-160x40", &frame);
    }

    #[test]
    fn golden_console_review_actions() {
        let mut fixture = console_conversation_fixture();
        draw_surface_fixture(&mut fixture, 160, 40);
        console_key(&mut fixture, 't');
        crate::console::review::fixture_review_groups(&mut fixture.state);
        draw_surface_fixture(&mut fixture, 160, 40);
        surface_key(&mut fixture, KeyCode::Tab, KeyModifiers::NONE);
        surface_key(&mut fixture, KeyCode::Enter, KeyModifiers::NONE);
        let groups = draw_surface_fixture(&mut fixture, 160, 40);
        assert!(
            groups.contains("Staged")
                && groups.contains("Changes")
                && groups.contains("s to unstage file")
        );
        crate::test_support::assert_golden("console-review-groups-160x40", &groups);
        surface_key(&mut fixture, KeyCode::Down, KeyModifiers::NONE);
        surface_key(&mut fixture, KeyCode::Enter, KeyModifiers::NONE);
        surface_key(&mut fixture, KeyCode::Down, KeyModifiers::NONE);
        let hunk = draw_surface_fixture(&mut fixture, 160, 40);
        assert!(hunk.contains("new fallback") && hunk.contains("s to stage hunk"));
        crate::test_support::assert_golden("console-review-hunk-160x40", &hunk);
    }

    #[test]
    fn golden_console_review_push_confirm() {
        let mut fixture = console_conversation_fixture();
        draw_surface_fixture(&mut fixture, 160, 40);
        console_key(&mut fixture, 't');
        crate::console::review::fixture_push(&mut fixture.state);
        draw_surface_fixture(&mut fixture, 160, 40);
        surface_key(&mut fixture, KeyCode::Tab, KeyModifiers::NONE);
        surface_key(&mut fixture, KeyCode::Enter, KeyModifiers::NONE);
        surface_key(&mut fixture, KeyCode::Char('p'), KeyModifiers::NONE);
        let frame = draw_surface_fixture(&mut fixture, 160, 40);
        assert!(
            frame.contains("Push review-demo") && frame.contains("2 commits to origin/review-demo")
        );
        crate::test_support::assert_golden("console-review-push-confirm-160x40", &frame);
    }

    #[test]
    fn ctrl_j_adds_a_body_line() {
        let mut fixture = console_conversation_fixture();
        draw_surface_fixture(&mut fixture, 160, 40);
        console_key(&mut fixture, 't');
        crate::console::review::fixture_review_groups(&mut fixture.state);
        draw_surface_fixture(&mut fixture, 160, 40);
        surface_key(&mut fixture, KeyCode::Tab, KeyModifiers::NONE);
        surface_key(&mut fixture, KeyCode::Enter, KeyModifiers::NONE);
        surface_key(&mut fixture, KeyCode::Char('c'), KeyModifiers::NONE);
        for character in "Update parser".chars() {
            surface_key(&mut fixture, KeyCode::Char(character), KeyModifiers::NONE);
        }
        surface_key(&mut fixture, KeyCode::Char('j'), KeyModifiers::CONTROL);
        surface_key(&mut fixture, KeyCode::Char('j'), KeyModifiers::CONTROL);
        for character in "Handle a missing token".chars() {
            surface_key(&mut fixture, KeyCode::Char(character), KeyModifiers::NONE);
        }
        let form = draw_surface_fixture(&mut fixture, 160, 40);
        let summary = form
            .lines()
            .position(|line| line.contains("Message  Update parser"));
        let body = form
            .lines()
            .position(|line| line.contains("Handle a missing token"));
        assert_eq!(
            summary.zip(body).map(|(summary, body)| body - summary),
            Some(2),
            "{form}"
        );
        crate::test_support::assert_golden("console-review-commit-form-160x40", &form);
    }

    fn review_comment_fixture() -> Fixture {
        let mut fixture = console_conversation_fixture();
        draw_surface_fixture(&mut fixture, 160, 40);
        console_key(&mut fixture, 't');
        crate::console::review::fixture_snapshot(&mut fixture.state);
        draw_surface_fixture(&mut fixture, 160, 40);
        surface_key(&mut fixture, KeyCode::Tab, KeyModifiers::NONE);
        surface_key(&mut fixture, KeyCode::Enter, KeyModifiers::NONE);
        draw_surface_fixture(&mut fixture, 160, 40);
        surface_key(&mut fixture, KeyCode::Enter, KeyModifiers::NONE);
        assert!(draw_surface_fixture(&mut fixture, 160, 40).contains("new parser"));
        fixture
    }

    #[test]
    fn help_and_global_shortcuts_work_with_review_focused() {
        let mut fixture = review_comment_fixture();
        surface_key(&mut fixture, KeyCode::F(1), KeyModifiers::NONE);
        assert_eq!(
            fixture.state.command_surface.as_ref().unwrap().kind,
            SurfaceKind::Help
        );
        surface_key(&mut fixture, KeyCode::Esc, KeyModifiers::NONE);
        assert!(draw_surface_fixture(&mut fixture, 160, 40).contains("new parser"));
        surface_key(&mut fixture, KeyCode::Char('/'), KeyModifiers::CONTROL);
        assert!(matches!(
            fixture.action_rx.try_recv(),
            Ok(UserAction::ToggleSideConversation)
        ));
        console_key(&mut fixture, 's');
        let console = fixture.state.console.as_ref().unwrap();
        assert_eq!(console.focus, crate::console::ConsoleFocus::Threads);
        assert!(console.threads.search.is_some() && console.threads.query.is_empty());
        assert!(fixture.state.review_write.is_none());
        assert!(fixture.action_rx.is_empty());
        surface_key(&mut fixture, KeyCode::Tab, KeyModifiers::NONE);
        surface_key(&mut fixture, KeyCode::Tab, KeyModifiers::NONE);
        assert!(draw_surface_fixture(&mut fixture, 160, 40).contains("new parser"));
        surface_key(&mut fixture, KeyCode::Char('t'), KeyModifiers::CONTROL);
        assert!(fixture.state.console.is_none());
    }

    #[test]
    fn enter_on_a_hunk_appends_a_quote_to_the_main_draft() {
        let mut fixture = review_comment_fixture();
        let original = textarea_text(&fixture.textarea);
        surface_key(&mut fixture, KeyCode::Enter, KeyModifiers::NONE);
        let draft = textarea_text(&fixture.textarea);
        assert!(
            draft.starts_with(&format!(
                "{original}\n\nIn `src/parser.rs` lines 1–1:\n\n```diff\n"
            )),
            "{draft:?}"
        );
        assert!(draft.contains("+new parser\n```\n\n"), "{draft:?}");
        assert_eq!(
            fixture.state.console.as_ref().unwrap().focus,
            crate::console::ConsoleFocus::Center
        );
        assert!(fixture.action_rx.is_empty());
    }

    #[test]
    fn a_review_comment_returns_to_main_from_an_opened_search_preview() {
        let mut fixture = console_threads_fixture();
        route_surface_event(&mut fixture, Event::Paste("other".into()));
        surface_key(&mut fixture, KeyCode::Enter, KeyModifiers::NONE);
        let preview = draw_surface_fixture(&mut fixture, 160, 40);
        assert!(
            preview.contains("Open Orca in /work/tools to work there"),
            "{preview}"
        );

        crate::console::review::fixture_snapshot(&mut fixture.state);
        surface_key(&mut fixture, KeyCode::Tab, KeyModifiers::NONE);
        surface_key(&mut fixture, KeyCode::Enter, KeyModifiers::NONE);
        surface_key(&mut fixture, KeyCode::Enter, KeyModifiers::NONE);
        let diff = draw_surface_fixture(&mut fixture, 160, 40);
        assert!(diff.contains("new parser"), "{diff}");
        surface_key(&mut fixture, KeyCode::Enter, KeyModifiers::NONE);

        assert!(textarea_text(&fixture.textarea).contains("+new parser"));
        let conversation = draw_surface_fixture(&mut fixture, 160, 40);
        assert!(conversation.contains("+new parser"), "{conversation}");
        assert!(!conversation.contains("Open Orca in /work/tools to work there"));
    }

    #[test]
    fn a_hunk_comment_from_an_agent_view_returns_to_main_first() {
        let mut fixture = review_comment_fixture();
        fixture.state.main_session_behind_child = fixture.state.surface_session.clone();
        fixture.state.set_conversation_target(
            orca_core::conversation::ConversationTarget::subagent("reviewer"),
        );
        surface_key(&mut fixture, KeyCode::Enter, KeyModifiers::NONE);
        assert!(matches!(
            fixture.action_rx.try_recv(),
            Ok(UserAction::ReturnToParentThread)
        ));
        assert!(!textarea_text(&fixture.textarea).contains("+new parser"));
        crate::runtime_event_actions::handle_runtime_event(
            TuiEvent::ChildFocusChanged { task_id: None },
            &mut fixture.state,
            &fixture.action_tx,
            &Default::default(),
            &mut fixture.textarea,
            &mut fixture.vim,
            &fixture.theme,
            &mut fixture.presentation,
        );
        assert!(textarea_text(&fixture.textarea).contains("+new parser"));
        assert_eq!(
            fixture.state.console.as_ref().unwrap().focus,
            crate::console::ConsoleFocus::Center
        );
        assert!(fixture.action_rx.is_empty());
    }

    #[test]
    fn a_side_hunk_comment_returns_to_main_and_keeps_both_drafts() {
        use crate::surface_projection::{SurfaceProjectionState, test_surface_cursor};
        use orca_runtime::surface::SurfaceThreadId;

        let mut fixture = review_comment_fixture();
        let projection = |seed| {
            let mut cursor = test_surface_cursor(2);
            let mut bytes = *cursor.thread_id.as_bytes();
            bytes[15] = seed;
            cursor.thread_id = SurfaceThreadId::try_from_bytes(bytes).unwrap();
            SurfaceProjectionState {
                cursor,
                session_id: Some(format!("session-{seed}")),
                title: "Fixture".into(),
                usage_revision: 1,
                usage: Default::default(),
                context_revision: 1,
                context_used_tokens: 0,
                context_limit_tokens: 100,
                workflow_tasks: vec![],
                current_goal: None,
                foreground_operation_id: None,
                recoverable_operation_id: None,
                goal_presentation: None,
                session_presentation: None,
                mcp_catalog: Default::default(),
            }
        };
        let main = projection(1);
        let side = projection(2);
        fixture
            .state
            .update(TuiEvent::SurfaceProjectionSynced(Box::new(main.clone())));
        let parent_thread_id = fixture.state.surface_session.thread_id().unwrap();
        let receive = |fixture: &mut Fixture, event| {
            crate::runtime_event_actions::handle_runtime_event(
                event,
                &mut fixture.state,
                &fixture.action_tx,
                &Default::default(),
                &mut fixture.textarea,
                &mut fixture.vim,
                &fixture.theme,
                &mut fixture.presentation,
            )
        };
        let side_changed = |active| TuiEvent::SideConversationChanged {
            active,
            available: true,
            parent_thread_id: parent_thread_id.clone(),
            parent_title: "Main".into(),
            parent_status: crate::types::SideParentStatus::Idle,
        };
        fixture.textarea = TextArea::from(["main draft"]);
        receive(
            &mut fixture,
            TuiEvent::SessionProjectionReset(Box::new(side.clone())),
        );
        receive(&mut fixture, side_changed(true));
        fixture.textarea = TextArea::from(["side draft"]);
        surface_key(&mut fixture, KeyCode::Enter, KeyModifiers::NONE);
        assert!(matches!(
            fixture.action_rx.try_recv(),
            Ok(UserAction::ToggleSideConversation)
        ));
        assert_eq!(textarea_text(&fixture.textarea), "side draft");
        surface_key(&mut fixture, KeyCode::Enter, KeyModifiers::NONE);
        let frame = draw_surface_fixture(&mut fixture, 200, 40);
        assert!(
            frame
                .lines()
                .nth(1)
                .unwrap()
                .contains("Comment already on its way to main."),
            "{frame}"
        );
        assert!(fixture.action_rx.is_empty());
        receive(
            &mut fixture,
            TuiEvent::SessionProjectionReset(Box::new(main)),
        );
        receive(&mut fixture, side_changed(false));
        let draft = textarea_text(&fixture.textarea);
        assert!(
            draft.starts_with("main draft\n\nIn `src/parser.rs`"),
            "{draft:?}"
        );
        assert!(draft.contains("+new parser"));
        assert!(!draw_surface_fixture(&mut fixture, 200, 40).contains("on its way to main"));
        assert!(matches!(
            fixture.state.submission_target(false).destination,
            crate::protocol::MessageTarget::Main
        ));
        receive(
            &mut fixture,
            TuiEvent::SessionProjectionReset(Box::new(side)),
        );
        receive(&mut fixture, side_changed(true));
        assert_eq!(textarea_text(&fixture.textarea), "side draft");
    }

    #[test]
    fn a_refused_side_hunk_comment_is_reported_and_dropped() {
        let mut fixture = review_comment_fixture();
        let main_thread = fixture.state.surface_session.thread_id().unwrap();
        let receive = |fixture: &mut Fixture, event| {
            crate::runtime_event_actions::handle_runtime_event(
                event,
                &mut fixture.state,
                &fixture.action_tx,
                &Default::default(),
                &mut fixture.textarea,
                &mut fixture.vim,
                &fixture.theme,
                &mut fixture.presentation,
            )
        };
        let side_changed = |active| TuiEvent::SideConversationChanged {
            active,
            available: true,
            parent_thread_id: main_thread.clone(),
            parent_title: "Main".into(),
            parent_status: crate::types::SideParentStatus::Idle,
        };
        receive(&mut fixture, side_changed(true));
        surface_key(&mut fixture, KeyCode::Enter, KeyModifiers::NONE);
        assert!(matches!(
            fixture.action_rx.try_recv(),
            Ok(UserAction::ToggleSideConversation)
        ));

        let reason = "failed to switch to the main conversation: unavailable";
        receive(
            &mut fixture,
            TuiEvent::SideConversationToggleRejected {
                message: reason.into(),
                ends_operation: true,
            },
        );
        let frame = draw_surface_fixture(&mut fixture, 240, 40);
        assert!(frame.lines().nth(1).unwrap().contains(reason), "{frame}");

        let draft = textarea_text(&fixture.textarea);
        receive(&mut fixture, side_changed(false));
        assert_eq!(textarea_text(&fixture.textarea), draft);
    }

    #[test]
    fn a_repeated_enter_keeps_the_review_quote_in_the_draft() {
        let mut fixture = review_comment_fixture();
        fixture.state.enter_running();
        surface_key(&mut fixture, KeyCode::Enter, KeyModifiers::NONE);
        let draft = textarea_text(&fixture.textarea);
        route_surface_event(
            &mut fixture,
            Event::Key(KeyEvent::new_with_kind(
                KeyCode::Enter,
                KeyModifiers::NONE,
                crossterm::event::KeyEventKind::Repeat,
            )),
        );
        assert!(fixture.action_rx.is_empty());
        assert!(draft.contains("+new parser"));
        assert_eq!(textarea_text(&fixture.textarea), draft);
        surface_key(&mut fixture, KeyCode::Enter, KeyModifiers::NONE);
        assert!(matches!(
            fixture.action_rx.try_recv(),
            Ok(UserAction::QueuePrompt { .. })
        ));
    }

    #[test]
    fn a_hunk_comment_while_running_appends_to_the_draft() {
        let mut fixture = review_comment_fixture();
        fixture.state.enter_running();
        surface_key(&mut fixture, KeyCode::Enter, KeyModifiers::NONE);
        assert!(textarea_text(&fixture.textarea).contains("+new parser"));
        assert!(fixture.action_rx.is_empty());
        surface_key(&mut fixture, KeyCode::Enter, KeyModifiers::NONE);
        assert!(matches!(
            fixture.action_rx.try_recv(),
            Ok(UserAction::QueuePrompt { .. })
        ));
    }

    #[test]
    fn escape_in_small_screen_fallback_keeps_the_hidden_review_diff_open() {
        let mut fixture = console_conversation_fixture();
        draw_surface_fixture(&mut fixture, 160, 40);
        console_key(&mut fixture, 't');
        crate::console::review::fixture_snapshot(&mut fixture.state);
        draw_surface_fixture(&mut fixture, 160, 40);
        surface_key(&mut fixture, KeyCode::Tab, KeyModifiers::NONE);
        surface_key(&mut fixture, KeyCode::Enter, KeyModifiers::NONE);
        let review = draw_surface_fixture(&mut fixture, 160, 40);
        assert!(review.contains("← Overview · Review"));
        surface_key(&mut fixture, KeyCode::Enter, KeyModifiers::NONE);
        assert!(draw_surface_fixture(&mut fixture, 160, 40).contains("new parser"));
        draw_surface_fixture(&mut fixture, 99, 30);
        surface_key(&mut fixture, KeyCode::Esc, KeyModifiers::NONE);
        assert!(textarea_text(&fixture.textarea).is_empty());
        assert!(draw_surface_fixture(&mut fixture, 160, 40).contains("new parser"));
    }

    #[cfg(unix)]
    #[test]
    fn ctrl_c_stops_the_foreground_command_after_review_loads() {
        use std::process::{Command, Stdio};

        let directory = tempfile::tempdir().unwrap();
        if !crate::console::review::init_test_repository(directory.path()) {
            return;
        }
        let mut command = Command::new("sleep");
        command
            .arg("30")
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        orca_tools::process::prepare_non_interactive_command(&mut command);
        let (child, job, _) = orca_tools::process::spawn_user_trusted(
            command,
            "foreground command",
            directory.path(),
        )
        .unwrap();
        let pid = child.id();
        let foreground = std::thread::spawn(move || {
            orca_tools::process::wait_for_child_output_with_timeout(
                child,
                job,
                Duration::from_secs(3),
            )
            .unwrap()
        });
        let interrupt = orca_tools::process::global_process_interrupt_handle();
        let deadline = Instant::now() + Duration::from_secs(2);
        while interrupt.current() != Some(pid) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(interrupt.current(), Some(pid));

        let mut fixture = Fixture::new();
        fixture.state.workspace_path = directory.path().display().to_string();
        fixture.state.console = Some(Default::default());
        fixture.state.enter_running();
        let (events, results) = mpsc::unbounded();
        fixture.state.console_event_tx = Some(events);
        crate::console::review::with_worker(|| crate::console::review::refresh(&mut fixture.state));
        assert!(matches!(
            results.recv_timeout(Duration::from_secs(2)).unwrap(),
            TuiEvent::ReviewLoaded {
                result: Ok(Some(_)),
                ..
            }
        ));
        crate::workspace_status::snapshot(directory.path());

        let (event_tx, _event_rx) = mpsc::unbounded();
        let (_dispatcher, _commands) = crate::action_dispatcher::TuiActionDispatcher::spawn(
            fixture.action_rx.clone(),
            event_tx,
            crate::operation_controller::TuiSurfaceTaskControl::new(),
            1,
            1,
        )
        .unwrap();
        surface_key(&mut fixture, KeyCode::Char('c'), KeyModifiers::CONTROL);
        let output = foreground.join().unwrap();
        assert!(
            !output.timed_out,
            "Ctrl+C should have stopped the foreground command"
        );
        assert!(!output.status.success());
    }

    #[test]
    fn review_refreshes_after_a_turn_completes() {
        let directory = tempfile::tempdir().unwrap();
        if !crate::console::review::init_test_repository(directory.path()) {
            return;
        }
        let mut fixture = Fixture::new();
        let (events, results) = mpsc::unbounded();
        fixture.state.console_event_tx = Some(events);
        fixture.state.workspace_path = directory
            .path()
            .canonicalize()
            .unwrap()
            .display()
            .to_string();
        let timeout = Duration::from_secs(4);
        crate::console::review::with_worker(|| {
            draw_surface_fixture(&mut fixture, 160, 40);
            console_key(&mut fixture, 't');
            fixture.state.update(results.recv_timeout(timeout).unwrap());
            assert!(draw_surface_fixture(&mut fixture, 160, 40).contains("Review · No changes"));
            click_console_row(&mut fixture, "Review · No changes", 117);
            fixture.state.update(results.recv_timeout(timeout).unwrap());
            assert!(
                draw_surface_fixture(&mut fixture, 160, 40)
                    .contains("No changes in the working tree.")
            );
            std::fs::write(directory.path().join("new-file.txt"), "new file").unwrap();
            fixture.state.update(TuiEvent::SessionCompleted {
                status: "success".into(),
            });
            fixture.state.update(results.recv_timeout(timeout).unwrap());
            assert!(draw_surface_fixture(&mut fixture, 160, 40).contains("new-file.txt"));
            std::fs::remove_file(directory.path().join("new-file.txt")).unwrap();
            surface_key(&mut fixture, KeyCode::Char('r'), KeyModifiers::NONE);
            fixture.state.update(results.recv_timeout(timeout).unwrap());
            assert!(
                draw_surface_fixture(&mut fixture, 160, 40)
                    .contains("No changes in the working tree.")
            );
        });
    }

    fn begin_usage_turn(fixture: &mut Fixture) {
        fixture.state.update(TuiEvent::TurnStarted {
            started_at_ms: None,
            turn: 1,
            task: None,
        });
    }

    fn set_usage_totals(fixture: &mut Fixture, tokens: u64, cost: f64) {
        fixture.state.update(TuiEvent::AcpMetricsUpdated(
            crate::protocol::AcpMetricsSnapshot {
                usage: orca_core::cost_types::UsageTotals {
                    input_tokens: tokens,
                    output_tokens: tokens / 10,
                    cache_tokens: tokens * 9 / 10,
                    estimated_cost_usd: cost,
                    ..Default::default()
                },
                context_used_tokens: 1_500,
                context_limit_tokens: 10_000,
            },
        ));
    }

    #[test]
    fn turn_usage_records_each_completed_operation() {
        let mut fixture = console_conversation_fixture();
        set_usage_totals(&mut fixture, 100, 0.5);
        for (tokens, cost) in [(100, 0.0123), (200, 0.0246)] {
            begin_usage_turn(&mut fixture);
            fixture.state.update(TuiEvent::OperationUsageFinalized(
                orca_core::cost_types::UsageTotals {
                    input_tokens: tokens,
                    output_tokens: tokens / 10,
                    cache_tokens: tokens * 9 / 10,
                    estimated_cost_usd: cost,
                    ..Default::default()
                },
            ));
            fixture.state.update(TuiEvent::SessionCompleted {
                status: "success".into(),
            });
        }
        set_usage_totals(&mut fixture, 400, 0.5369);
        let turns = fixture.state.surface_metrics.turns();
        assert_eq!(turns.len(), 2);
        assert_eq!(
            (
                turns[0].index,
                turns[0].input_tokens,
                turns[0].output_tokens,
                turns[0].cache_tokens
            ),
            (1, 100, 10, 90)
        );
        assert_eq!(
            (
                turns[1].index,
                turns[1].input_tokens,
                turns[1].output_tokens,
                turns[1].cache_tokens
            ),
            (2, 200, 20, 180)
        );
        assert!((turns[1].cost_usd - 0.0246).abs() < 1e-9);
        draw_surface_fixture(&mut fixture, 160, 40);
        console_key(&mut fixture, 't');
        crate::console::actions::focus_usage(&mut fixture.state);
        let frame = draw_surface_fixture(&mut fixture, 160, 40);
        assert!(
            frame.contains("#2") && frame.contains("$0.0123") && frame.contains("90% cached"),
            "{frame}"
        );
        crate::test_support::assert_golden("console-usage-160x40", &frame);
    }

    #[test]
    fn turn_usage_ignores_agent_views_and_resets_on_switch() {
        let mut fixture = Fixture::new();
        let activate = |state: &mut AppState, id| {
            let event = crate::protocol::AttachedTuiEvent {
                attachment: Some(crate::protocol::SessionAttachmentId::new(id)),
                event: TuiEvent::SessionAttachmentActivated,
            };
            crate::attachment_routing::accept_attached_tui_event(
                state,
                TuiEvent::Attached(Box::new(event)),
            )
            .unwrap();
        };
        activate(&mut fixture.state, 1);
        let main = crate::surface_projection::SurfaceProjectionState {
            cursor: crate::surface_projection::test_surface_cursor(2),
            session_id: Some("main".into()),
            title: "Main session".into(),
            usage_revision: 1,
            usage: Default::default(),
            context_revision: 1,
            context_used_tokens: 0,
            context_limit_tokens: 128_000,
            workflow_tasks: vec![],
            current_goal: None,
            foreground_operation_id: None,
            recoverable_operation_id: None,
            goal_presentation: None,
            session_presentation: None,
            mcp_catalog: Default::default(),
        };
        fixture
            .state
            .update(TuiEvent::SessionProjectionReset(Box::new(main.clone())));
        begin_usage_turn(&mut fixture);
        set_usage_totals(&mut fixture, 100, 1.0);
        fixture.state.update(TuiEvent::OperationUsageFinalized(
            orca_core::cost_types::UsageTotals {
                input_tokens: 100,
                ..Default::default()
            },
        ));
        fixture.state.update(TuiEvent::SessionCompleted {
            status: "success".into(),
        });
        assert_eq!(fixture.state.surface_metrics.turns().len(), 1);
        begin_usage_turn(&mut fixture);
        activate(&mut fixture.state, 2);
        fixture.state.update(TuiEvent::FinishedChildProjection {
            task_id: "reviewer".into(),
            main_status: crate::types::SideParentStatus::Idle,
            projection: None,
            closed_queue: None,
        });
        assert_eq!(
            fixture.state.conversation_target().task_id(),
            Some("reviewer")
        );
        assert_eq!(
            fixture.state.surface_metrics.turns().len(),
            1,
            "entry keeps completed turns"
        );
        set_usage_totals(&mut fixture, 200, 2.0);
        fixture.state.update(TuiEvent::SessionCompleted {
            status: "success".into(),
        });
        activate(&mut fixture.state, 1);
        fixture.state.update(TuiEvent::ReturnedMainProjection(
            Box::new(main.clone()),
            None,
        ));
        assert!(fixture.state.conversation_target().task_id().is_none());
        fixture.state.update(TuiEvent::SessionCompleted {
            status: "success".into(),
        });
        let turns = fixture.state.surface_metrics.turns();
        assert_eq!(turns.len(), 1);
        assert_eq!(turns[0].input_tokens, 100);
        activate(&mut fixture.state, 3);
        let replacement = crate::surface_projection::SurfaceProjectionState {
            session_id: Some("replacement".into()),
            ..main
        };
        fixture
            .state
            .update(TuiEvent::SessionProjectionReset(Box::new(replacement)));
        assert!(fixture.state.surface_metrics.turns().is_empty());
    }

    #[test]
    fn plan_tab_falls_back_to_the_last_archived_plan() {
        use orca_core::plan_types::{PlanItem, PlanStatus};
        let mut fixture = console_conversation_fixture();
        fixture.state.clear_plan_panel();
        for step in ["Old plan contents", "Latest archived task"] {
            fixture
                .state
                .push_message(crate::transcript_state::ChatMessage::PlanUpdate {
                    explanation: Some("Check the todo parser".into()),
                    plan: vec![PlanItem {
                        step: step.into(),
                        status: PlanStatus::Completed,
                    }],
                });
        }
        draw_surface_fixture(&mut fixture, 160, 40);
        console_key(&mut fixture, 't');
        surface_key(&mut fixture, KeyCode::Tab, KeyModifiers::NONE);
        surface_key(&mut fixture, KeyCode::Down, KeyModifiers::NONE);
        surface_key(&mut fixture, KeyCode::Enter, KeyModifiers::NONE);
        let buffer = draw_fixture_buffer(&mut fixture, 160, 40);
        let details = (1..40)
            .map(|row| {
                (113..160)
                    .map(|column| buffer[(column, row)].symbol())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            details.contains("Latest archived task") && !details.contains("Old plan contents"),
            "{details}"
        );
        let frame = draw_surface_fixture(&mut fixture, 160, 40);
        crate::test_support::assert_golden("console-plan-160x40", &frame);
    }

    #[test]
    fn golden_console_threads() {
        let mut fixture = console_threads_fixture();
        let frame = draw_surface_fixture(&mut fixture, 160, 40);
        crate::test_support::assert_golden("console-overview-agents-160x40", &frame);
        fixture.state.replace_workflow_tasks_for_test(vec![]);
        let frame = draw_surface_fixture(&mut fixture, 160, 40);
        crate::test_support::assert_golden("console-threads-160x40", &frame);
    }

    #[test]
    fn golden_console_threads_search() {
        for (name, query, width, height) in [
            ("console-threads-search-160x40", "saved", 160, 40),
            ("console-threads-search-empty-160x40", "", 160, 40),
            ("console-threads-search-120x34", "saved", 120, 34),
        ] {
            let mut fixture = console_threads_fixture();
            fixture.state.replace_workflow_tasks_for_test(vec![]);
            surface_key(&mut fixture, KeyCode::Char('/'), KeyModifiers::NONE);
            if !query.is_empty() {
                route_surface_event(&mut fixture, Event::Paste(query.into()));
            }
            let frame = draw_surface_fixture(&mut fixture, width, height);
            crate::test_support::assert_golden(name, &frame);
        }
    }

    #[test]
    fn golden_console_overview_agent_open() {
        let mut fixture = console_threads_fixture();
        fixture.state.main_session_behind_child = fixture.state.surface_session.clone();
        fixture.state.background_workflow_tasks = fixture.state.workflow_tasks().to_vec();
        fixture.state.set_conversation_target(
            orca_core::conversation::ConversationTarget::subagent("reviewer"),
        );
        fixture.state.focused_workflow_tasks.clear();
        fixture.state.console.as_mut().unwrap().focus = crate::console::ConsoleFocus::Details;
        fixture.state.console.as_mut().unwrap().details_tab = crate::console::DetailsTab::Overview;
        let frame = draw_surface_fixture(&mut fixture, 160, 40);
        let mut columns = frame.lines().nth(1).unwrap().split('│');
        assert_eq!(columns.next().unwrap().trim_end(), "Threads");
        let center = columns.next().unwrap();
        assert!(center.starts_with("← Main · Review the test case · running"));
        assert!(center.ends_with("Esc to return"), "{center}");

        let narrow =
            crate::console::overview::child_header(&fixture.state, &fixture.theme, 39).unwrap();
        assert_eq!(
            narrow.to_string(),
            "← Main · Review the test case · running"
        );
        crate::test_support::assert_golden("console-overview-agent-open-160x40", &frame);
    }

    #[test]
    fn two_columns_draw_overview_over_the_center_when_focused() {
        let mut fixture = console_conversation_fixture();
        draw_surface_fixture(&mut fixture, 120, 34);
        console_key(&mut fixture, 't');
        surface_key(&mut fixture, KeyCode::Tab, KeyModifiers::NONE);
        let frame = draw_surface_fixture(&mut fixture, 120, 34);
        assert!(
            frame.contains("Overview") && !frame.contains("Completing a finished todo"),
            "{frame}"
        );
        crate::test_support::assert_golden("console-two-overview-120x34", &frame);
        surface_key(&mut fixture, KeyCode::Down, KeyModifiers::NONE);
        surface_key(&mut fixture, KeyCode::Enter, KeyModifiers::NONE);
        let frame = draw_surface_fixture(&mut fixture, 120, 34);
        assert!(frame.contains("Add a regression case"));
        fixture.state.full_access_confirmation = Some(crate::types::FullAccessConfirmation {
            reply_id: None,
            selected: 1,
            model: None,
            reasoning_effort: None,
        });
        let blocked = draw_surface_fixture(&mut fixture, 120, 34);
        assert!(
            blocked.contains("Enable Full Access?") && !blocked.contains("Overview"),
            "{blocked}"
        );
        fixture.state.full_access_confirmation = None;
        assert!(draw_surface_fixture(&mut fixture, 120, 34).contains("Overview"));
        crate::test_support::assert_golden("console-two-plan-120x34", &frame);
    }

    #[test]
    fn shrinking_below_the_threshold_shows_the_conversation_view_and_growing_restores_the_console()
    {
        use crate::console::ConsoleFocus;
        let (mut fixture, results) = preview_fixture();
        load_preview(&mut fixture, &results, "saved parser");
        assert!(draw_surface_fixture(&mut fixture, 160, 40).contains("Saved transcript for saved"));
        for (width, height) in [(99, 30), (160, 23)] {
            route_surface_event(&mut fixture, Event::Resize(width, height));
            let fallback = draw_surface_fixture(&mut fixture, width, height);
            assert!(
                fallback.contains("Completing a finished todo") && !fallback.contains("Preview ·"),
                "{fallback}"
            );
            route_surface_event(&mut fixture, Event::Resize(160, 40));
            let restored = draw_surface_fixture(&mut fixture, 160, 40);
            let console = fixture.state.console.as_ref().unwrap();
            assert_eq!(console.focus, ConsoleFocus::Threads);
            assert_eq!(console.threads.query, "saved parser");
            assert!(
                restored.contains("› Saved parser tests")
                    && restored.contains("Saved transcript for saved"),
                "{restored}"
            );
            assert!(results.is_empty());
        }
    }

    #[test]
    fn shrinking_with_a_console_page_open_keeps_its_query_and_selection() {
        let mut fixture = mcp_surface_fixture();
        draw_surface_fixture(&mut fixture, 160, 40);
        console_key(&mut fixture, 'o');
        surface_key(&mut fixture, KeyCode::BackTab, KeyModifiers::SHIFT);
        route_surface_event(&mut fixture, Event::Paste("summarize".into()));
        draw_surface_fixture(&mut fixture, 160, 40);
        let identity = |fixture: &Fixture| {
            let surface = fixture.state.command_surface.as_ref().unwrap();
            let view =
                crate::surfaces::view(&fixture.state, surface, surface.input_width(&fixture.state));
            (
                surface.tab,
                surface.query.clone(),
                surface.selected,
                view.items.get(surface.selected).map(|item| item.id.clone()),
            )
        };
        let initial = identity(&fixture);
        assert!(initial.3.is_some());
        route_surface_event(&mut fixture, mouse_down(10, 5));
        assert_eq!(
            fixture.state.console.as_ref().unwrap().focus,
            crate::console::ConsoleFocus::Center
        );
        for (width, height, page) in [(90, 30, false), (160, 40, true)] {
            route_surface_event(&mut fixture, Event::Resize(width, height));
            let frame = draw_surface_fixture(&mut fixture, width, height);
            assert!(
                frame.contains("summarize") && frame.contains("MCP"),
                "{frame}"
            );
            assert_eq!(identity(&fixture), initial);
            assert_eq!(
                fixture.state.command_surface.as_ref().unwrap().painted_page,
                page
            );
        }
        surface_key(&mut fixture, KeyCode::Esc, KeyModifiers::NONE);
        assert!(
            fixture
                .state
                .command_surface
                .as_ref()
                .unwrap()
                .query
                .is_empty()
        );
        surface_key(&mut fixture, KeyCode::Esc, KeyModifiers::NONE);
        assert!(fixture.state.command_surface.is_none() && fixture.state.console.is_some());

        let mut fixture = mcp_surface_fixture();
        draw_surface_fixture(&mut fixture, 160, 40);
        console_key(&mut fixture, 'o');
        surface_key(&mut fixture, KeyCode::End, KeyModifiers::NONE);
        surface_key(&mut fixture, KeyCode::Enter, KeyModifiers::NONE);
        route_surface_event(&mut fixture, Event::Paste("work notes".into()));
        for (width, height, page) in [(90, 30, false), (160, 40, true)] {
            route_surface_event(&mut fixture, Event::Resize(width, height));
            let frame = draw_surface_fixture(&mut fixture, width, height);
            assert!(frame.contains("work notes"), "{frame}");
            assert_eq!(
                fixture.state.command_surface.as_ref().unwrap().painted_page,
                page
            );
        }
    }

    #[test]
    fn golden_responsive_console_layouts() {
        let mut fixture = console_conversation_fixture();
        draw_surface_fixture(&mut fixture, 160, 40);
        console_key(&mut fixture, 't');
        for (width, height, golden) in [
            (140, 30, "console-three-140x30"),
            (120, 34, "console-two-120x34"),
            (100, 24, "console-two-100x24"),
            (99, 30, "console-off-99x30"),
            (160, 23, "console-off-160x23"),
        ] {
            route_surface_event(&mut fixture, Event::Resize(width, height));
            let frame = draw_surface_fixture(&mut fixture, width, height);
            crate::test_support::assert_golden(golden, &frame);
        }
    }

    #[test]
    fn centered_dialogs_stay_centered_on_the_frame_in_the_console() {
        let mut fixture = console_conversation_fixture();
        let confirmation = crate::types::FullAccessConfirmation {
            reply_id: None,
            selected: 1,
            model: None,
            reasoning_effort: None,
        };
        fixture.state.full_access_confirmation = Some(confirmation.clone());
        let normal = draw_surface_fixture(&mut fixture, 160, 40);
        let position = |view: &str| {
            view.lines().enumerate().find_map(|(row, text)| {
                text.find("Enable Full Access?")
                    .map(|x| (row, unicode_width::UnicodeWidthStr::width(&text[..x])))
            })
        };
        fixture.state.full_access_confirmation = None;
        console_key(&mut fixture, 't');
        fixture.state.full_access_confirmation = Some(confirmation);
        let console = draw_surface_fixture(&mut fixture, 160, 40);
        assert!(position(&normal).is_some());
        assert_eq!(position(&console), position(&normal));
    }

    #[test]
    fn wheel_over_the_center_scrolls_the_conversation() {
        let mut fixture = Fixture::new();
        for line in 0..60 {
            fixture
                .state
                .push_message(crate::transcript_state::ChatMessage::User(format!(
                    "Message {line}"
                )));
        }
        draw_surface_fixture(&mut fixture, 160, 40);
        console_key(&mut fixture, 't');
        draw_surface_fixture(&mut fixture, 160, 40);
        let area = fixture
            .state
            .viewport
            .transcript_area
            .expect("painted transcript");
        assert_eq!((area.x, area.y, area.width), (35, 1, 77));
        let offset = fixture.state.viewport.scroll_offset;
        for column in [10, 159, 40] {
            fixture
                .route(
                    BatchedInputEvent::ScrollAt {
                        lines: -3,
                        column,
                        row: area.y + 2,
                    },
                    Instant::now(),
                    || Ok(()),
                )
                .unwrap();
            assert_eq!(
                fixture.state.viewport.scroll_offset,
                if column == 40 { offset - 3 } else { offset }
            );
        }
    }

    #[test]
    fn option_row_shows_the_mode_key_only_when_it_can_cycle() {
        let mut fixture = Fixture::new();
        draw_surface_fixture(&mut fixture, 160, 40);
        console_key(&mut fixture, 't');
        fixture.state.status = AppStatus::Compacting;
        let frame = draw_surface_fixture(&mut fixture, 160, 40);
        assert!(!frame.contains("⇧Tab"), "{frame}");
        fixture.state.status = AppStatus::Idle;
        submit_slash(&mut fixture, "/model");
        assert_eq!(
            fixture.state.command_surface.as_ref().unwrap().kind,
            SurfaceKind::ModelMode
        );
        let frame = draw_surface_fixture(&mut fixture, 160, 40);
        assert!(!frame.contains("⇧Tab"), "{frame}");
    }

    #[test]
    fn option_row_click_opens_model_and_mode() {
        let mut fixture = Fixture::new();
        draw_surface_fixture(&mut fixture, 160, 40);
        console_key(&mut fixture, 't');
        let frame = draw_surface_fixture(&mut fixture, 160, 40);
        assert!(frame.lines().last().unwrap().contains("⇧Tab"), "{frame}");
        route_surface_event(&mut fixture, mouse_down(20, 39));
        assert!(fixture.state.command_surface.is_none());
        route_surface_event(&mut fixture, mouse_down(40, 39));
        assert_eq!(
            fixture.state.command_surface.as_ref().unwrap().kind,
            SurfaceKind::ModelMode
        );
        assert!(fixture.state.console.is_some());
    }

    #[test]
    fn console_slash_popup_uses_the_painted_center() {
        let mut fixture = Fixture::new();
        draw_surface_fixture(&mut fixture, 160, 40);
        console_key(&mut fixture, 't');
        surface_key(&mut fixture, KeyCode::Char('/'), KeyModifiers::NONE);
        let buffer = draw_fixture_buffer(&mut fixture, 160, 40);
        let row = (1..39)
            .find(|&y| {
                (35..112)
                    .map(|x| buffer[(x, y)].symbol())
                    .collect::<String>()
                    .contains("/new")
            })
            .expect("slash menu item");
        assert!(crate::ui::slash_menu_hit_index(&fixture.state, 37, row).is_some());
        assert!(!crate::ui::composer_popup_contains(&fixture.state, 34, row));
    }

    #[test]
    fn golden_console_conversation() {
        let mut fixture = console_conversation_fixture();
        fixture.state.workspace_path = "/work/demo-app".into();
        fixture.state.workspace_git =
            Some(crate::workspace_status::GitIdentity::Branch("main".into()));
        draw_surface_fixture(&mut fixture, 160, 40);
        console_key(&mut fixture, 't');
        let frame = draw_surface_fixture(&mut fixture, 160, 40);
        assert!(frame.contains("Review the test case"), "{frame}");
        crate::test_support::assert_golden("console-conversation-160x40", &frame);
    }

    #[test]
    fn ctrl_o_in_the_console_center_still_expands_tool_output() {
        let mut fixture = Fixture::new();
        draw_surface_fixture(&mut fixture, 160, 40);
        console_key(&mut fixture, 't');
        assert!(fixture.state.console.is_some());
        fixture
            .state
            .push_message(crate::transcript_state::ChatMessage::ToolCall {
                id: "call".into(),
                name: "bash".into(),
                target: None,
                status: "completed".into(),
                output: Some("one\ntwo\nthree\nfour".into()),
                diff: None,
                kind: None,
                expanded: false,
            });
        surface_key(&mut fixture, KeyCode::Char('o'), KeyModifiers::CONTROL);
        assert!(matches!(
            fixture.state.transcript.messages.last(),
            Some(crate::transcript_state::ChatMessage::ToolCall { expanded: true, .. })
        ));
    }

    #[test]
    fn approval_arriving_while_a_surface_is_open_takes_the_slot_and_keeps_the_draft() {
        use crate::protocol::TuiUserInputQuestionnaire;
        use orca_core::cancel::OperationIdAllocator;
        use orca_runtime::runtime_permission::RuntimePermissionRequestKind;

        let key =
            |kind| TuiInteractionKey::new(OperationIdAllocator::new().allocate(), "request", kind);
        for event in [
            TuiEvent::ApprovalNeeded {
                key: key(TuiInteractionKind::Approval),
                tool: "bash".into(),
                target: None,
                preview: None,
            },
            TuiEvent::PermissionApprovalNeeded {
                key: key(TuiInteractionKind::Permission),
                tool: "web_fetch".into(),
                target: None,
                preview: None,
                permission_kind: RuntimePermissionRequestKind::NetworkBlock,
            },
            TuiEvent::UserInputRequested {
                key: key(TuiInteractionKind::UserInput),
                questionnaire: TuiUserInputQuestionnaire::single("Choose one", vec!["Yes".into()]),
            },
            TuiEvent::UserInputRequested {
                key: key(TuiInteractionKind::UserInput),
                questionnaire: TuiUserInputQuestionnaire::single("Describe the change", vec![]),
            },
            TuiEvent::McpElicitationRequested {
                key: key(TuiInteractionKind::McpElicitation),
                server_name: "github".into(),
                mode: crate::protocol::TuiMcpElicitationMode::Form,
                message: "Provide a title".into(),
                url: None,
                requested_schema_json: None,
            },
            TuiEvent::SessionCompleted {
                status: "success".into(),
            },
        ] {
            let mut fixture = surface_fixture(2);
            draw_surface_fixture(&mut fixture, 80, 24);
            fixture.state.confirm = Some(ConfirmRequest {
                title: "Old action?".into(),
                body: vec![],
                confirm_label: "Run".into(),
                action: UserAction::Submit("old".into(), Default::default()).into(),
            });
            assert!(fixture.state.surface_geometry.is_some());
            let expected = match &event {
                TuiEvent::ApprovalNeeded { .. } => "Approve · bash".to_string(),
                TuiEvent::PermissionApprovalNeeded { .. } => {
                    "Network Permission Required".to_string()
                }
                TuiEvent::UserInputRequested { questionnaire, .. } => {
                    questionnaire.questions[0].question.clone()
                }
                TuiEvent::McpElicitationRequested { .. } => "Provide a title".to_string(),
                _ => {
                    fixture.state.approval_mode = ApprovalMode::Plan;
                    fixture.state.enter_running();
                    fixture.state.update(TuiEvent::MessageDelta(
                        "<proposed_plan>\n# Plan\n1. Inspect\n</proposed_plan>".into(),
                    ));
                    "The plan is ready".to_string()
                }
            };
            fixture.state.update(event);
            assert!(fixture.state.command_surface.is_none(), "{expected}");
            assert!(fixture.state.confirm.is_none(), "{expected}");
            assert!(fixture.state.surface_geometry.is_none(), "{expected}");
            let frame = draw_surface_fixture(&mut fixture, 100, 24);
            assert!(
                frame.contains(&expected),
                "{expected} missing from\n{frame}"
            );
            assert_eq!(textarea_text(&fixture.textarea), "hello");
        }
    }

    #[test]
    fn paste_into_an_open_surface_fills_its_search_field() {
        let mut fixture = surface_fixture(3);
        route_surface_event(&mut fixture, Event::Paste("Session\r\n  02".into()));
        let surface = fixture.state.command_surface.as_ref().unwrap();
        assert_eq!(surface.query, "Session 02");
        assert_eq!(surface.query_cursor, "Session 02".len());
        assert_eq!(textarea_text(&fixture.textarea), "hello");
    }

    #[test]
    fn resizing_with_a_surface_open_keeps_the_selection() {
        let mut fixture = surface_fixture(40);
        draw_surface_fixture(&mut fixture, 120, 34);
        surface_key(&mut fixture, KeyCode::End, KeyModifiers::NONE);
        route_surface_event(&mut fixture, Event::Resize(80, 24));
        let frame = draw_surface_fixture(&mut fixture, 80, 24);
        assert_eq!(fixture.state.command_surface.as_ref().unwrap().selected, 39);
        assert!(frame.contains("Session 39"));
    }

    #[test]
    fn clicking_a_row_selects_it_and_clicking_it_again_runs_the_primary_action() {
        let mut fixture = surface_fixture(4);
        let frame = draw_surface_fixture(&mut fixture, 80, 24);
        let row = frame
            .lines()
            .position(|line| line.contains("Session 01"))
            .unwrap() as u16;
        let geometry = fixture.state.surface_geometry.as_ref().unwrap();
        assert_eq!(surface_hit_index(geometry, 5, row), Some(1));
        assert_eq!(surface_hit_index(geometry, 5, row + 1), Some(1));
        route_surface_event(&mut fixture, mouse_down(5, row));
        assert_eq!(fixture.state.command_surface.as_ref().unwrap().selected, 1);
        assert!(fixture.action_rx.try_recv().is_err());
        route_surface_event(&mut fixture, mouse_down(5, row));
        assert!(
            matches!(fixture.action_rx.try_recv(), Ok(UserAction::Submit(text, ..)) if text == "1")
        );
    }

    #[test]
    fn clicking_a_tab_switches_to_it() {
        let mut fixture = surface_fixture(4);
        draw_surface_fixture(&mut fixture, 80, 24);
        let geometry = fixture.state.surface_geometry.as_ref().unwrap();
        let tab_area = geometry.area;
        crate::command_surface_actions::click_command_surface(
            &mut fixture.state,
            tab_area.x + 22,
            tab_area.y + 1,
        );

        assert_eq!(fixture.state.command_surface.as_ref().unwrap().tab, 1);
    }

    #[test]
    fn filter_then_click_in_one_batch_ignores_stale_rows() {
        let mut fixture = surface_fixture(4);
        let frame = draw_surface_fixture(&mut fixture, 80, 24);
        let row = frame
            .lines()
            .position(|line| line.contains("Session 01"))
            .unwrap() as u16;

        surface_key(&mut fixture, KeyCode::Char('0'), KeyModifiers::NONE);
        surface_key(&mut fixture, KeyCode::Char('3'), KeyModifiers::NONE);
        route_surface_event(&mut fixture, mouse_down(5, row));

        assert!(fixture.state.command_surface.is_some());
        assert!(fixture.action_rx.try_recv().is_err());
        assert!(fixture.state.surface_geometry.is_none());
    }

    #[test]
    fn click_after_surface_data_changes_does_not_select_a_new_item_in_an_old_row() {
        let mut fixture = surface_fixture(4);
        let frame = draw_surface_fixture(&mut fixture, 80, 24);
        let row = frame
            .lines()
            .position(|line| line.contains("Session 01"))
            .unwrap() as u16;
        let SurfaceData::Fixture(items) = &mut fixture.state.command_surface.as_mut().unwrap().data
        else {
            unreachable!()
        };
        items[1].id = "new-item".into();
        items[1].title = "New item".into();

        route_surface_event(&mut fixture, mouse_down(5, row));

        assert_eq!(fixture.state.command_surface.as_ref().unwrap().selected, 0);
        assert!(fixture.action_rx.try_recv().is_err());
        assert!(fixture.state.surface_geometry.is_none());
    }

    #[test]
    fn wheel_over_a_surface_scrolls_its_list_not_the_transcript() {
        let mut fixture = surface_fixture(40);
        let frame = draw_surface_fixture(&mut fixture, 80, 24);
        let row = frame
            .lines()
            .position(|line| line.contains("First thread"))
            .unwrap() as u16;
        fixture.state.viewport.total_lines = 100;
        fixture.state.viewport.visible_height = 12;
        fixture.state.viewport.scroll_offset = 20;
        route_surface_event(
            &mut fixture,
            Event::Mouse(MouseEvent {
                kind: MouseEventKind::ScrollDown,
                column: 5,
                row,
                modifiers: KeyModifiers::NONE,
            }),
        );
        assert!(fixture.state.command_surface.as_ref().unwrap().scroll > 0);
        assert_eq!(fixture.state.viewport.scroll_offset, 20);
        fixture
            .route(BatchedInputEvent::ScrollLines(3), Instant::now(), || Ok(()))
            .unwrap();
        assert_eq!(fixture.state.command_surface.as_ref().unwrap().scroll, 2);
        assert_eq!(fixture.state.viewport.scroll_offset, 20);
    }

    #[test]
    fn wheel_over_the_transcript_scrolls_it_while_a_surface_is_open() {
        let mut fixture = saved_sessions_fixture();
        fixture
            .state
            .push_message(crate::transcript_state::ChatMessage::System {
                text: "Transcript target row".into(),
                expanded: false,
            });
        let frame = draw_surface_fixture(&mut fixture, 80, 24);
        let row = frame
            .lines()
            .position(|line| line.contains("Transcript target row"))
            .unwrap() as u16;
        fixture.state.viewport.total_lines = 100;
        fixture.state.viewport.visible_height = 12;
        fixture.state.viewport.scroll_offset = 20;
        surface_key(&mut fixture, KeyCode::Down, KeyModifiers::NONE);
        let selected = selected_session_id(&fixture);
        let event = Event::Mouse(MouseEvent {
            kind: MouseEventKind::ScrollDown,
            column: 1,
            row,
            modifiers: KeyModifiers::NONE,
        });
        let batch = crate::input_event_actions::coalesce_input_events([event], 3, |x, y| (x, y));
        for input in batch {
            fixture.route(input, Instant::now(), || Ok(())).unwrap();
        }

        assert_ne!(fixture.state.viewport.scroll_offset, 20);
        assert_eq!(selected_session_id(&fixture), selected);
    }

    #[test]
    fn coalesced_wheel_over_the_image_viewer_keeps_conversation_scroll_behavior() {
        let mut fixture = Fixture::new();
        let mut png = Vec::new();
        image::DynamicImage::ImageRgba8(image::RgbaImage::from_pixel(
            1,
            1,
            image::Rgba([0, 0, 0, 255]),
        ))
        .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
        .unwrap();
        fixture.state.image_viewer = Some(
            crate::image_preview::ImageViewerState::open(crate::composer_images::TuiImage {
                label: "Preview".into(),
                media_type: "image/png".into(),
                encoded: Some(std::sync::Arc::from(png)),
                width: 1,
                height: 1,
                source_name: None,
            })
            .unwrap(),
        );
        fixture.state.viewport.total_lines = 100;
        fixture.state.viewport.visible_height = 12;
        fixture.state.viewport.scroll_offset = 20;
        let batch = crate::input_event_actions::coalesce_input_events(
            [Event::Mouse(MouseEvent {
                kind: MouseEventKind::ScrollDown,
                column: 5,
                row: 5,
                modifiers: KeyModifiers::NONE,
            })],
            3,
            |x, y| (x, y),
        );

        for input in batch {
            fixture.route(input, Instant::now(), || Ok(())).unwrap();
        }

        assert_ne!(fixture.state.viewport.scroll_offset, 20);
    }

    #[test]
    fn surface_shortcuts_avoid_reserved_keys_and_each_other() {
        for (label, shortcuts) in SurfaceKind::ALL
            .into_iter()
            .map(|kind| (kind.title(), crate::surfaces::shortcuts(kind)))
            .chain([("Threads", crate::console::threads::SHORTCUTS)])
        {
            let mut seen = std::collections::HashSet::new();
            for &(key, _) in shortcuts {
                let key = key.to_ascii_lowercase();
                assert!(!"bcnopu".contains(key), "{label} uses {key}");
                assert!(seen.insert(key), "{label} repeats {key}");
            }
        }
    }

    #[test]
    fn confirm_request_renders_centered_and_enter_dispatches_its_action() {
        let mut fixture = surface_fixture(2);
        fixture.state.confirm = Some(ConfirmRequest {
            title: "Restore files?".into(),
            body: vec!["Use the selected checkpoint.".into()],
            confirm_label: "Restore".into(),
            action: UserAction::Submit("confirmed".into(), Default::default()).into(),
        });
        let frame = draw_surface_fixture(&mut fixture, 100, 24);
        let (row, line) = frame
            .lines()
            .enumerate()
            .find(|(_, line)| line.contains("Restore files?"))
            .unwrap();
        assert!((6..12).contains(&row));
        assert!(line.starts_with(' '));
        assert!(frame.contains("Enter to confirm · Esc to cancel"));
        surface_key(&mut fixture, KeyCode::Enter, KeyModifiers::NONE);
        assert!(fixture.state.confirm.is_none());
        assert!(
            matches!(fixture.action_rx.try_recv(), Ok(UserAction::Submit(text, ..)) if text == "confirmed")
        );
    }

    #[test]
    fn a_repeated_enter_does_not_confirm() {
        let mut fixture = surface_fixture(2);
        fixture.state.confirm = Some(ConfirmRequest {
            title: "Restore files?".into(),
            body: vec!["Restore the selected files.".into()],
            confirm_label: "Restore".into(),
            action: UserAction::Submit("confirmed".into(), Default::default()).into(),
        });
        draw_surface_fixture(&mut fixture, 80, 24);

        route_surface_event(
            &mut fixture,
            Event::Key(KeyEvent::new_with_kind(
                KeyCode::Enter,
                KeyModifiers::NONE,
                crossterm::event::KeyEventKind::Repeat,
            )),
        );

        assert!(fixture.state.confirm.is_some());
        assert!(fixture.action_rx.try_recv().is_err());
    }

    #[test]
    fn enter_before_the_confirmation_is_drawn_does_not_confirm() {
        let mut fixture = surface_fixture(2);
        fixture.state.confirm = Some(ConfirmRequest {
            title: "Restore files?".into(),
            body: vec![],
            confirm_label: "Restore".into(),
            action: UserAction::Submit("confirmed".into(), Default::default()).into(),
        });

        surface_key(&mut fixture, KeyCode::Enter, KeyModifiers::NONE);

        assert!(fixture.state.confirm.is_some());
        assert!(fixture.action_rx.try_recv().is_err());
    }

    #[test]
    fn enter_after_a_frame_without_the_confirmation_action_does_not_confirm() {
        let mut fixture = surface_fixture(2);
        fixture.state.confirm = Some(ConfirmRequest {
            title: "Restore files?".into(),
            body: vec!["Use the selected checkpoint.".into()],
            confirm_label: "Restore".into(),
            action: UserAction::Submit("confirmed".into(), Default::default()).into(),
        });
        let frame = draw_surface_fixture(&mut fixture, 80, 4);
        assert!(!frame.contains("  Restore  "), "{frame}");
        surface_key(&mut fixture, KeyCode::Enter, KeyModifiers::NONE);
        assert!(fixture.state.confirm.is_some());
        assert!(fixture.action_rx.try_recv().is_err());
    }

    #[test]
    fn confirm_label_and_hints_stay_visible_at_twelve_rows() {
        let mut fixture = surface_fixture(2);
        fixture.state.confirm = Some(ConfirmRequest {
            title: "Restore files?".into(),
            body: vec!["Long explanation. ".repeat(80)],
            confirm_label: "Restore".into(),
            action: UserAction::Submit("confirmed".into(), Default::default()).into(),
        });

        let frame = draw_surface_fixture(&mut fixture, 80, 12);

        assert!(frame.contains("Restore"), "{frame}");
        assert!(frame.contains("Enter to confirm"), "{frame}");
        assert!(frame.contains("Esc to cancel"), "{frame}");
        assert!(frame.contains('…'), "{frame}");
    }

    #[test]
    fn session_reset_clears_the_surface_confirmation_and_geometry() {
        let mut fixture = surface_fixture(2);
        draw_surface_fixture(&mut fixture, 80, 24);
        fixture.state.confirm = Some(ConfirmRequest {
            title: "Old action?".into(),
            body: vec![],
            confirm_label: "Run".into(),
            action: UserAction::Submit("old".into(), Default::default()).into(),
        });

        fixture.state.update(TuiEvent::NewSessionStarted);

        assert!(fixture.state.command_surface.is_none());
        assert!(fixture.state.confirm.is_none());
        assert!(fixture.state.surface_geometry.is_none());
    }

    #[test]
    fn restoring_session_history_clears_the_surface_confirmation_and_geometry() {
        let mut fixture = surface_fixture(2);
        draw_surface_fixture(&mut fixture, 80, 24);
        fixture.state.confirm = Some(ConfirmRequest {
            title: "Old action?".into(),
            body: Vec::new(),
            confirm_label: "Run".into(),
            action: UserAction::Submit("old".into(), Default::default()).into(),
        });

        fixture.state.update(TuiEvent::HistoryLoaded {
            agent_lines: Default::default(),
            messages: Vec::new(),
            plan: None,
            label: "Resumed saved conversation.".into(),
        });

        assert!(fixture.state.command_surface.is_none());
        assert!(fixture.state.confirm.is_none());
        assert!(fixture.state.surface_geometry.is_none());
    }

    #[test]
    fn full_access_confirmation_cancels_the_surface_confirmation() {
        let mut fixture = surface_fixture(2);
        fixture.state.confirm = Some(ConfirmRequest {
            title: "Old action?".into(),
            body: Vec::new(),
            confirm_label: "Run".into(),
            action: UserAction::Submit("old".into(), Default::default()).into(),
        });

        crate::full_access_confirmation_actions::request_settings_change(
            &mut fixture.state,
            &fixture.action_tx,
            None,
            None,
            Some(ApprovalMode::FullAuto),
        );

        assert!(fixture.state.command_surface.is_none());
        assert!(fixture.state.confirm.is_none());
        assert!(fixture.state.full_access_confirmation.is_some());
    }

    #[test]
    fn help_opens_as_a_searchable_surface() {
        for (key, modifiers) in [
            (KeyCode::Char('?'), KeyModifiers::NONE),
            (KeyCode::F(1), KeyModifiers::NONE),
            (KeyCode::Char('k'), KeyModifiers::CONTROL),
        ] {
            let mut fixture = Fixture::new();
            surface_key(&mut fixture, key, modifiers);
            let surface = fixture
                .state
                .command_surface
                .as_ref()
                .expect("Help surface");
            assert_eq!(surface.kind, SurfaceKind::Help);
            surface_key(&mut fixture, KeyCode::Tab, KeyModifiers::NONE);
            for character in "rewind".chars() {
                surface_key(&mut fixture, KeyCode::Char(character), KeyModifiers::NONE);
            }
            let frame = draw_surface_fixture(&mut fixture, 110, 40);
            assert!(frame.contains("/rewind"), "{frame}");
            assert!(
                !frame
                    .lines()
                    .skip_while(|line| !line.starts_with("Help  "))
                    .any(|line| line.contains("/resume")),
                "{frame}"
            );
        }
    }

    #[test]
    fn golden_help_commands_tab() {
        let mut fixture = Fixture::new();
        surface_key(&mut fixture, KeyCode::F(1), KeyModifiers::NONE);
        surface_key(&mut fixture, KeyCode::Tab, KeyModifiers::NONE);
        let frame = draw_surface_fixture(&mut fixture, 120, 34);
        assert!(frame.contains("Search commands"), "{frame}");
        crate::test_support::assert_golden("surface-help-commands", &frame);
    }

    #[test]
    fn help_shift_tab_cycles_approval_mode() {
        let mut fixture = Fixture::new();
        fixture.state.approval_mode = ApprovalMode::Suggest;
        surface_key(&mut fixture, KeyCode::BackTab, KeyModifiers::SHIFT);
        let UserAction::SetModel(intent) = fixture.action_rx.try_recv().unwrap() else {
            panic!("expected settings action");
        };
        assert_eq!(
            crate::slash_command_actions::decode_settings_intent(&intent)
                .unwrap()
                .approval_mode,
            Some(ApprovalMode::AutoEdit)
        );
    }

    #[test]
    fn help_keys_are_backed_by_registered_bindings() {
        let mut fixture = Fixture::new();
        surface_key(&mut fixture, KeyCode::F(1), KeyModifiers::NONE);
        let surface = fixture
            .state
            .command_surface
            .as_ref()
            .expect("Help surface");
        let view = crate::surfaces::view(&fixture.state, surface, 110);
        assert!(view.items.iter().any(|item| {
            item.title == "ctrl+t"
                && item
                    .meta
                    .iter()
                    .any(|meta| meta.text == "open or close the console")
        }));
        assert!(view.items.iter().any(|item| {
            item.title == "ctrl+s"
                && item
                    .meta
                    .iter()
                    .any(|meta| meta.text == "search conversations")
        }));
        for item in view.items {
            let hint = crate::shortcuts::shortcut_hints()
                .find(|hint| {
                    hint.keys == item.title && item.meta.iter().any(|meta| meta.text == hint.action)
                })
                .expect("help row comes from the shortcut registry");
            assert!(
                hint.has_registered_binding
                    || hint.scope == crate::shortcuts::ShortcutScope::ImageViewer
            );
        }
    }

    #[test]
    fn help_search_owns_paste_and_escape_keeps_the_composer() {
        let mut fixture = Fixture::new();
        surface_key(&mut fixture, KeyCode::F(1), KeyModifiers::NONE);
        fixture.textarea.insert_str("hello ");
        route_surface_event(&mut fixture, Event::Paste("world".into()));
        assert_eq!(textarea_text(&fixture.textarea), "hello ");
        assert_eq!(
            fixture.state.command_surface.as_ref().unwrap().query,
            "world"
        );
        surface_key(&mut fixture, KeyCode::Esc, KeyModifiers::NONE);
        assert!(
            fixture
                .state
                .command_surface
                .as_ref()
                .unwrap()
                .query
                .is_empty()
        );
        surface_key(&mut fixture, KeyCode::Esc, KeyModifiers::NONE);
        assert!(fixture.state.command_surface.is_none());
        assert_eq!(textarea_text(&fixture.textarea), "hello ");
    }

    #[test]
    fn a_late_plan_proposal_takes_the_composer_slot_from_help() {
        let mut fixture = Fixture::new();
        fixture.state.approval_mode = ApprovalMode::Plan;
        fixture.state.enter_running();
        surface_key(&mut fixture, KeyCode::Char('?'), KeyModifiers::NONE);
        assert_eq!(
            fixture.state.command_surface.as_ref().unwrap().kind,
            SurfaceKind::Help
        );
        fixture.textarea.insert_str("keep this draft");
        fixture
            .state
            .update(TuiEvent::ProposedPlanDelta("Inspect the workspace".into()));
        fixture.state.update(TuiEvent::SessionCompleted {
            status: "success".into(),
        });
        assert!(fixture.state.command_surface.is_none());
        assert!(fixture.state.plan_approval_dialog.is_some());
        assert_eq!(textarea_text(&fixture.textarea), "keep this draft");
    }

    #[test]
    fn blocking_layer_input_matrix() {
        use crate::command_surface::ConfirmRequest;
        use crate::types::{BlockingLayer as Layer, FullAccessConfirmation};
        use Layer::*;
        #[derive(Debug, PartialEq, Eq)]
        enum Effect {
            Inert,
            Close,
            Exit,
            Find,
            DraftPaste,
            ComposerClick,
            TranscriptWheel,
            PlanWheel,
            SurfaceQuestion,
            SurfacePaste,
            Answer,
            Implement,
            Settings,
            Submit,
            ConsoleToggle,
            QuestionnaireEdit,
        }
        use Effect::*;
        // Columns: Enter, Esc, ?, Ctrl+F, paste, composer click, coalesced wheel, Ctrl+T, Ctrl+O.
        let expected = [
            (
                Setup,
                [Exit, Exit, Inert, Inert, Inert, Inert, TranscriptWheel],
            ),
            (
                FullAccess,
                [Settings, Close, Inert, Inert, Inert, Inert, TranscriptWheel],
            ),
            (
                Approval,
                [Answer, Answer, Inert, Inert, Inert, Inert, TranscriptWheel],
            ),
            (
                PlanApproval,
                [Implement, Close, Inert, Inert, DraftPaste, Inert, PlanWheel],
            ),
            (
                Recovery,
                [
                    Close,
                    Close,
                    Inert,
                    Find,
                    DraftPaste,
                    ComposerClick,
                    TranscriptWheel,
                ],
            ),
            (
                Questionnaire,
                [
                    Answer,
                    Answer,
                    QuestionnaireEdit,
                    Inert,
                    QuestionnaireEdit,
                    Inert,
                    TranscriptWheel,
                ],
            ),
            (
                ImageViewer,
                [
                    Inert,
                    Close,
                    Inert,
                    Inert,
                    DraftPaste,
                    Inert,
                    TranscriptWheel,
                ],
            ),
            (Confirm, [Submit, Close, Inert, Inert, Inert, Inert, Inert]),
            (
                CommandSurface,
                [
                    Submit,
                    Close,
                    SurfaceQuestion,
                    Inert,
                    SurfacePaste,
                    Inert,
                    TranscriptWheel,
                ],
            ),
        ];
        let events = [
            Event::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
            Event::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)),
            Event::Key(KeyEvent::new(KeyCode::Char('?'), KeyModifiers::NONE)),
            Event::Key(KeyEvent::new(KeyCode::Char('f'), KeyModifiers::CONTROL)),
            Event::Paste("pasted".into()),
            mouse_down(3, 20),
            Event::Mouse(MouseEvent {
                kind: MouseEventKind::ScrollDown,
                column: 3,
                row: 2,
                modifiers: KeyModifiers::NONE,
            }),
            Event::Key(KeyEvent::new(KeyCode::Char('t'), KeyModifiers::CONTROL)),
            Event::Key(KeyEvent::new(KeyCode::Char('o'), KeyModifiers::CONTROL)),
        ];
        let mut mismatches = Vec::new();
        for (layer, effects) in expected {
            for (column, (event, expected)) in events
                .iter()
                .zip(effects.into_iter().chain([
                    if layer == Questionnaire {
                        QuestionnaireEdit
                    } else {
                        Inert
                    },
                    if layer == CommandSurface {
                        ConsoleToggle
                    } else {
                        Inert
                    },
                ]))
                .enumerate()
            {
                let mut fixture = if matches!(layer, Confirm | CommandSurface) {
                    surface_fixture(2)
                } else {
                    Fixture::new()
                };
                fixture.textarea = TextArea::default();
                if matches!(column, 0 | 5) {
                    fixture.textarea.insert_str("draft");
                }
                let state = &mut fixture.state;
                let key = |kind| {
                    TuiInteractionKey::new(
                        orca_core::cancel::OperationIdAllocator::new().allocate(),
                        "request",
                        kind,
                    )
                };
                match layer {
                    Setup => {
                        state.status = AppStatus::Setup;
                        state.setup_selection = crate::setup_actions::SETUP_EXIT_SELECTION;
                    }
                    FullAccess => {
                        state.full_access_confirmation = Some(FullAccessConfirmation {
                            reply_id: None,
                            selected: 0,
                            model: None,
                            reasoning_effort: None,
                        })
                    }
                    Approval => state.update(TuiEvent::ApprovalNeeded {
                        key: key(TuiInteractionKind::Approval),
                        tool: "bash".into(),
                        target: None,
                        preview: None,
                    }),
                    PlanApproval => {
                        state.plan_approval_dialog = Some(PlanApprovalDialog {
                            plan: "A plan".into(),
                            selected: 0,
                        })
                    }
                    Recovery => state.recovery_prompt_visible = true,
                    Questionnaire => state.update(TuiEvent::UserInputRequested {
                        key: key(TuiInteractionKind::UserInput),
                        questionnaire: crate::protocol::TuiUserInputQuestionnaire::single(
                            "Pick one",
                            vec!["Yes".into()],
                        ),
                    }),
                    ImageViewer => {
                        let mut png = std::io::Cursor::new(Vec::new());
                        image::DynamicImage::new_rgba8(1, 1)
                            .write_to(&mut png, image::ImageFormat::Png)
                            .unwrap();
                        state.image_viewer = Some(
                            crate::image_preview::ImageViewerState::open(
                                crate::composer_images::TuiImage {
                                    label: "Preview".into(),
                                    media_type: "image/png".into(),
                                    encoded: Some(png.into_inner().into()),
                                    width: 1,
                                    height: 1,
                                    source_name: None,
                                },
                            )
                            .unwrap(),
                        );
                    }
                    Confirm => {
                        state.confirm = Some(ConfirmRequest {
                            title: "Run?".into(),
                            body: vec![],
                            confirm_label: "Run".into(),
                            action: UserAction::Submit("confirmed".into(), Default::default())
                                .into(),
                        })
                    }
                    CommandSurface => {}
                }
                assert_eq!(state.blocking_layer(), Some(layer));
                if column >= 7 {
                    state.console = Some(Default::default());
                }
                draw_surface_fixture(&mut fixture, 100, 24);
                let state = &mut fixture.state;
                if layer == Recovery {
                    state.viewport.input_area = Some(Rect::new(0, 19, 100, 4));
                }
                state.viewport.total_lines = 100;
                state.viewport.visible_height = 12;
                state.viewport.scroll_offset = 20;
                while fixture.action_rx.try_recv().is_ok() {}
                let cursor = fixture.textarea.cursor();
                let text = textarea_text(&fixture.textarea);
                let before_question = format!("{:?}", fixture.state.user_input_dialog);
                let mut exit = None;
                for event in
                    crate::input_event_actions::coalesce_input_events([event.clone()], 3, |x, y| {
                        (x, y)
                    })
                {
                    exit = fixture.route(event, Instant::now(), || Ok(())).unwrap();
                }
                let state = &fixture.state;
                let effects = match fixture.action_rx.try_recv().ok() {
                    Some(UserAction::RespondToInteraction { .. }) => Answer,
                    Some(UserAction::ImplementApprovedPlan { .. }) => Implement,
                    Some(UserAction::SetModel(_)) => Settings,
                    Some(UserAction::Submit(_, ..) | UserAction::SubmitWithMentions { .. }) => {
                        Submit
                    }
                    Some(action) => panic!("{layer:?} column {column}: unexpected {action:?}"),
                    None if exit.is_some() => Exit,
                    None if column >= 7 && state.console.is_none() => ConsoleToggle,
                    None if state.transcript.search.open => Find,
                    None if state.blocking_layer() != Some(layer) => Close,
                    None if textarea_text(&fixture.textarea) == "pasted" => DraftPaste,
                    None if state.viewport.composer_mouse_selecting
                        && fixture.textarea.cursor() != cursor =>
                    {
                        ComposerClick
                    }
                    None if state.viewport.scroll_offset == 21 && layer == PlanApproval => {
                        PlanWheel
                    }
                    None if state.viewport.scroll_offset == 23 => TranscriptWheel,
                    None if state
                        .command_surface
                        .as_ref()
                        .is_some_and(|surface| surface.query == "?") =>
                    {
                        SurfaceQuestion
                    }
                    None if state
                        .command_surface
                        .as_ref()
                        .is_some_and(|surface| surface.query == "pasted") =>
                    {
                        SurfacePaste
                    }
                    None if format!("{:?}", state.user_input_dialog) != before_question => {
                        QuestionnaireEdit
                    }
                    None => {
                        assert_eq!(
                            textarea_text(&fixture.textarea),
                            text,
                            "{layer:?} column {column}"
                        );
                        assert_eq!(
                            fixture.textarea.cursor(),
                            cursor,
                            "{layer:?} column {column}"
                        );
                        assert_eq!(
                            state.viewport.scroll_offset, 20,
                            "{layer:?} column {column}"
                        );
                        Inert
                    }
                };
                if effects != expected {
                    mismatches.push(format!(
                        "{layer:?} column {column}: expected {expected:?}, got {effects:?}"
                    ));
                }
            }
        }
        assert!(mismatches.is_empty(), "{}", mismatches.join("\n"));
    }

    fn saved_sessions_fixture() -> Fixture {
        saved_sessions_fixture_with_age(chrono::TimeDelta::zero())
    }

    fn saved_sessions_fixture_with_age(age: chrono::TimeDelta) -> Fixture {
        let now = chrono::Utc::now() - age;
        let mut fixture = Fixture::new();
        fixture.state.workspace_path = "/work/demo-app".into();
        let sessions = [
            ("other", "Other thread", "/work/tools"),
            ("first", "Fix auth refresh", "/work/demo-app"),
            ("second", "Review the release checklist", "/work/demo-app"),
        ]
        .into_iter()
        .enumerate()
        .map(|(index, (id, title, cwd))| {
            serde_json::from_value(serde_json::json!({
                "session_id": id, "storage_identity": id, "title": title, "cwd": cwd,
                "provider": "deepseek", "model": "deepseek-flash", "created_at": now,
                "updated_at": now + chrono::TimeDelta::seconds(index as i64), "path": format!("{id}.jsonl"), "archived": false,
                "forked": false, "runtime_workspace_roots": [], "permission_rule_count": 0,
                "additional_working_directories": [], "network_domain_permissions": {},
            }))
            .unwrap()
        })
        .collect();
        crate::surfaces::sessions::show_session_page(
            &mut fixture.state,
            orca_runtime::history::SessionSummaryPage {
                sessions,
                next_offset: None,
                backfill_complete: true,
            },
        );
        fixture
    }

    #[test]
    fn resume_opens_the_sessions_surface_with_its_query() {
        let _home = crate::test_support::isolate_orca_home();
        let mut fixture = Fixture::new();
        submit_slash(&mut fixture, "/resume todo");
        let surface = fixture
            .state
            .command_surface
            .as_ref()
            .expect("sessions surface");
        assert_eq!(surface.kind, crate::command_surface::SurfaceKind::Sessions);
        assert_eq!(surface.query, "todo");
    }

    #[test]
    fn resume_paints_while_the_catalog_loads_and_updates_without_input() {
        let _home = crate::test_support::isolate_orca_home();
        let mut fixture = Fixture::new();
        let (events, results) = mpsc::unbounded();
        fixture.state.console_event_tx = Some(events);

        submit_slash(&mut fixture, "/resume");
        let loading = draw_surface_fixture(&mut fixture, 100, 30);
        assert!(loading.contains("Sessions · this project"), "{loading}");
        assert!(
            loading.contains("Loading saved conversations…"),
            "{loading}"
        );

        fixture
            .state
            .update(results.recv_timeout(Duration::from_secs(5)).unwrap());
        let loaded = draw_surface_fixture(&mut fixture, 100, 30);
        assert!(
            loaded.contains("No saved conversations in this project. Ctrl+A shows all projects."),
            "{loaded}"
        );
    }

    #[test]
    fn sessions_group_by_project_and_show_two_line_items() {
        let mut fixture = saved_sessions_fixture();
        surface_key(&mut fixture, KeyCode::Char('a'), KeyModifiers::CONTROL);
        let frame = draw_surface_fixture(&mut fixture, 120, 34);
        let project = frame.find("demo-app").unwrap();
        let title = frame.find("Fix auth refresh").unwrap();
        let metadata = frame[title..].find("just now · deepseek-flash").unwrap();
        assert!(project < title && title + metadata < frame.find("Other thread").unwrap());
    }

    #[test]
    fn sessions_show_readable_history_health_labels() {
        use orca_runtime::history::StoredSessionHealth;

        let mut fixture = Fixture::new();
        fixture.state.workspace_path = "/work/demo-app".into();
        for (health, label) in [
            (StoredSessionHealth::Healthy, "Healthy"),
            (StoredSessionHealth::RecoverableTail, "Recoverable tail"),
            (StoredSessionHealth::Quarantined, "Quarantined"),
            (StoredSessionHealth::InspectionLimited, "Inspection limited"),
            (StoredSessionHealth::NewerVersion, "Newer version"),
        ] {
            let mut page = paged_sessions(&[("saved", "/work/demo-app")], None, true);
            page.sessions[0].health = health;
            crate::surfaces::sessions::show_session_page(&mut fixture.state, page);

            let frame = draw_surface_fixture(&mut fixture, 160, 34);
            assert!(frame.contains(&format!("History {label}")), "{frame}");
            if health != StoredSessionHealth::Healthy {
                assert!(frame.contains(&format!("· {label}")), "{frame}");
            }
            let variant = format!("{health:?}");
            if variant != label {
                assert!(!frame.contains(&variant), "{frame}");
            }
        }
    }

    fn paged_sessions(
        ids: &[(&str, &str)],
        next_offset: Option<usize>,
        backfill_complete: bool,
    ) -> orca_runtime::history::SessionSummaryPage {
        orca_runtime::history::SessionSummaryPage {
            sessions: ids.iter().map(|(id, cwd)| serde_json::from_value(serde_json::json!({
                "session_id": id, "storage_identity": id, "title": id, "cwd": cwd,
                "provider": "deepseek", "created_at": chrono::Utc::now(),
                "updated_at": "2026-11-29T00:00:00Z", "path": format!("{id}.jsonl"), "archived": false,
                "forked": false, "runtime_workspace_roots": [], "permission_rule_count": 0,
                "additional_working_directories": [], "network_domain_permissions": {},
            })).unwrap()).collect(),
            next_offset,
            backfill_complete,
        }
    }

    fn selected_session_id(fixture: &Fixture) -> String {
        let surface = fixture.state.command_surface.as_ref().unwrap();
        crate::surfaces::view(&fixture.state, surface, 120).items[surface.selected]
            .id
            .clone()
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn sessions_show_both_spellings_of_a_symlinked_project_in_one_group() {
        let temp = tempfile::tempdir().unwrap();
        let project = temp.path().join("project");
        let alias = temp.path().join("alias");
        std::fs::create_dir(&project).unwrap();
        if symlink(&project, &alias).is_err() {
            return;
        }

        let project = project.to_str().unwrap();
        let alias = alias.to_str().unwrap();
        for (workspace, saved_cwd) in [(project, alias), (alias, project)] {
            let mut fixture = Fixture::new();
            fixture.state.workspace_path = workspace.into();
            crate::surfaces::sessions::show_session_page(
                &mut fixture.state,
                paged_sessions(&[("a-saved-via-alias", saved_cwd)], Some(1), true),
            );
            let mut next = paged_sessions(
                &[
                    ("b-saved-via-workspace", workspace),
                    ("other", "/elsewhere"),
                ],
                None,
                true,
            );
            next.sessions[1].updated_at = chrono::Utc::now();
            crate::surfaces::sessions::with_pages([(1, next)], || {
                let frame = draw_surface_fixture(&mut fixture, 120, 34);
                assert!(frame.contains("a-saved-via-alias"), "{frame}");
                surface_key(&mut fixture, KeyCode::Down, KeyModifiers::NONE);
                assert_eq!(selected_session_id(&fixture), "b-saved-via-workspace");
                surface_key(&mut fixture, KeyCode::Char('a'), KeyModifiers::CONTROL);
            });
            let surface = fixture.state.command_surface.as_ref().unwrap();
            let view = crate::surfaces::view(&fixture.state, surface, 120);
            let groups: Vec<_> = view
                .items
                .iter()
                .map(|item| item.group.as_deref())
                .collect();
            assert_eq!(
                groups,
                [Some(workspace), Some(workspace), Some("/elsewhere")]
            );
        }
    }

    #[test]
    fn sessions_group_missing_projects_by_the_saved_path() {
        let temp = tempfile::tempdir().unwrap();
        let missing = temp.path().join("removed-project");
        let missing = missing.to_str().unwrap();
        let other_spelling = format!("{missing}{}.", std::path::MAIN_SEPARATOR);
        let mut fixture = Fixture::new();
        fixture.state.workspace_path = missing.into();
        crate::surfaces::sessions::show_session_page(
            &mut fixture.state,
            paged_sessions(
                &[("a", missing), ("b", missing), ("c", &other_spelling)],
                None,
                true,
            ),
        );
        let surface = fixture.state.command_surface.as_ref().unwrap();
        let view = crate::surfaces::view(&fixture.state, surface, 120);
        let groups: Vec<_> = view
            .items
            .iter()
            .map(|item| item.group.as_deref())
            .collect();
        assert_eq!(groups, [Some(missing), Some(missing)]);
        surface_key(&mut fixture, KeyCode::Char('a'), KeyModifiers::CONTROL);
        let surface = fixture.state.command_surface.as_ref().unwrap();
        let view = crate::surfaces::view(&fixture.state, surface, 120);
        let groups: Vec<_> = view
            .items
            .iter()
            .map(|item| item.group.as_deref())
            .collect();
        assert_eq!(
            groups,
            [Some(missing), Some(missing), Some(other_spelling.as_str())]
        );
    }

    #[test]
    fn sessions_wheel_loads_row_21_and_deduplicates_repeated_records() {
        let mut fixture = Fixture::new();
        fixture.state.workspace_path = "/project".into();
        let ids: Vec<_> = (1..=20).map(|i| format!("{i:02}")).collect();
        let entries: Vec<_> = ids.iter().map(|id| (id.as_str(), "/project")).collect();
        crate::surfaces::sessions::show_session_page(
            &mut fixture.state,
            paged_sessions(&entries, Some(20), true),
        );
        fixture.state.command_surface.as_mut().unwrap().selected = 19;
        let mut next = paged_sessions(
            &[("20", "/project"), ("21", "/project"), ("22", "/project")],
            None,
            true,
        );
        next.sessions[2].archived = true;
        crate::surfaces::sessions::with_pages([(20, next)], || {
            crate::command_surface_actions::scroll_command_surface(&mut fixture.state, 1);
            assert_eq!(selected_session_id(&fixture), "21");
            let surface = fixture.state.command_surface.as_ref().unwrap();
            assert_eq!(
                crate::surfaces::view(&fixture.state, surface, 120)
                    .items
                    .len(),
                21
            );
        });
    }

    #[test]
    fn sessions_navigation_tracks_the_selected_id_when_a_page_regroups_projects() {
        let mut fixture = Fixture::new();
        fixture.state.workspace_path = "/project".into();
        crate::surfaces::sessions::show_session_page(
            &mut fixture.state,
            paged_sessions(&[("a", "/project"), ("b", "/elsewhere")], Some(2), true),
        );
        surface_key(&mut fixture, KeyCode::Char('a'), KeyModifiers::CONTROL);
        surface_key(&mut fixture, KeyCode::Down, KeyModifiers::NONE);
        assert_eq!(selected_session_id(&fixture), "b");
        crate::surfaces::sessions::with_pages(
            [(
                2,
                paged_sessions(&[("c", "/project"), ("d", "/elsewhere")], None, true),
            )],
            || {
                surface_key(&mut fixture, KeyCode::Down, KeyModifiers::NONE);
                assert_eq!(selected_session_id(&fixture), "d");
            },
        );
    }

    #[test]
    fn sessions_navigation_retries_backfill_after_a_non_advancing_offset() {
        let mut fixture = Fixture::new();
        fixture.state.workspace_path = "/project".into();
        crate::surfaces::sessions::show_session_page(
            &mut fixture.state,
            paged_sessions(&[("a", "/project")], Some(1), false),
        );
        crate::surfaces::sessions::with_pages(
            [
                (0, paged_sessions(&[("a", "/project")], Some(1), false)),
                (1, paged_sessions(&[], Some(1), false)),
                (
                    0,
                    paged_sessions(&[("a", "/project"), ("b", "/project")], None, true),
                ),
            ],
            || {
                surface_key(&mut fixture, KeyCode::Down, KeyModifiers::NONE);
                assert_eq!(selected_session_id(&fixture), "a");
                surface_key(&mut fixture, KeyCode::Down, KeyModifiers::NONE);
                assert_eq!(selected_session_id(&fixture), "b");
            },
        );
    }

    #[test]
    fn sessions_keep_selection_beyond_page_one_when_backfill_finishes() {
        let mut fixture = Fixture::new();
        fixture.state.workspace_path = "/project".into();
        crate::surfaces::sessions::show_session_page(
            &mut fixture.state,
            paged_sessions(&[("a", "/project"), ("b", "/project")], Some(2), false),
        );
        fixture.state.command_surface.as_mut().unwrap().selected = 1;
        crate::surfaces::sessions::with_pages(
            [
                (
                    0,
                    paged_sessions(&[("new", "/project"), ("a", "/project")], Some(2), true),
                ),
                (
                    2,
                    paged_sessions(&[("b", "/project"), ("c", "/project")], None, true),
                ),
            ],
            || {
                surface_key(&mut fixture, KeyCode::Down, KeyModifiers::NONE);
                assert_eq!(selected_session_id(&fixture), "c");
            },
        );
    }

    #[test]
    fn sessions_ask_before_archiving_the_selected_conversation() {
        let mut fixture = saved_sessions_fixture();
        surface_key(&mut fixture, KeyCode::Char('e'), KeyModifiers::CONTROL);
        assert!(fixture.action_rx.is_empty());
        assert!(
            draw_surface_fixture(&mut fixture, 120, 34).contains("Archive saved conversation?")
        );
        surface_key(&mut fixture, KeyCode::Esc, KeyModifiers::NONE);
        assert!(fixture.action_rx.is_empty());
        surface_key(&mut fixture, KeyCode::Char('e'), KeyModifiers::CONTROL);
        draw_surface_fixture(&mut fixture, 120, 34);
        surface_key(&mut fixture, KeyCode::Enter, KeyModifiers::NONE);
        assert!(
            matches!(fixture.action_rx.try_recv(), Ok(UserAction::ArchiveSavedSession { session_id }) if session_id == "second")
        );
    }

    #[test]
    fn sessions_toggle_to_archived_and_unarchive_without_confirmation() {
        for path in ["archived.jsonl", "archived.jsonl.zst"] {
            let mut fixture = saved_sessions_fixture();
            assert!(
                draw_surface_fixture(&mut fixture, 120, 34)
                    .contains("Ctrl+G to show archived conversations")
            );
            let mut page = paged_sessions(
                &[("stored", "/project"), ("archived", "/project")],
                None,
                true,
            );
            page.sessions[1].archived = true;
            page.sessions[1].path = path.into();
            fixture.state.workspace_path = "/project".into();
            crate::surfaces::sessions::with_pages([(0, page)], || {
                surface_key(&mut fixture, KeyCode::Char('g'), KeyModifiers::CONTROL);
            });
            assert_eq!(selected_session_id(&fixture), "archived");
            let frame = draw_surface_fixture(&mut fixture, 120, 34);
            assert!(frame.contains("Ctrl+E to unarchive"), "{frame}");
            surface_key(&mut fixture, KeyCode::Enter, KeyModifiers::NONE);
            assert_eq!(selected_session_id(&fixture), "archived");
            assert!(fixture.action_rx.is_empty());
            surface_key(&mut fixture, KeyCode::Char('e'), KeyModifiers::CONTROL);
            assert!(fixture.state.confirm.is_none());
            assert!(
                matches!(fixture.action_rx.try_recv(), Ok(UserAction::UnarchiveSavedSession { session_id }) if session_id == "archived")
            );
        }
    }

    #[test]
    fn ctrl_d_asks_before_deleting_a_session() {
        let mut fixture = saved_sessions_fixture();
        surface_key(&mut fixture, KeyCode::Char('d'), KeyModifiers::CONTROL);
        assert!(fixture.state.confirm.is_some());
        assert!(fixture.action_rx.is_empty());
        let frame = draw_surface_fixture(&mut fixture, 120, 34);
        assert!(frame.contains("Delete saved conversation?"));
        surface_key(&mut fixture, KeyCode::Enter, KeyModifiers::NONE);
        assert!(
            matches!(fixture.action_rx.try_recv(), Ok(UserAction::DeleteSavedSession { session_id }) if session_id == "second" || session_id == "first")
        );
    }

    #[test]
    fn a_surface_opened_while_running_refuses_idle_only_actions_with_a_notice() {
        let mut fixture = saved_sessions_fixture();
        fixture.state.enter_running();
        for (code, modifiers) in [
            (KeyCode::Enter, KeyModifiers::NONE),
            (KeyCode::Char('f'), KeyModifiers::CONTROL),
        ] {
            surface_key(&mut fixture, code, modifiers);
            let frame = draw_surface_fixture(&mut fixture, 80, 12);
            assert!(
                frame.contains("Finish or stop the current turn first."),
                "{frame}"
            );
            assert_eq!(fixture.state.status, AppStatus::Running);
            assert!(fixture.action_rx.is_empty());
        }
    }

    #[test]
    fn sessions_stay_open_and_resume_becomes_available_when_the_turn_ends() {
        let mut fixture = saved_sessions_fixture();
        fixture.state.enter_running();
        surface_key(&mut fixture, KeyCode::Enter, KeyModifiers::NONE);
        assert!(fixture.action_rx.is_empty());
        fixture.state.update(TuiEvent::SessionCompleted {
            status: "success".into(),
        });
        assert!(
            fixture.state.command_surface.is_some(),
            "ordinary completion should leave sessions open"
        );
        surface_key(&mut fixture, KeyCode::Enter, KeyModifiers::NONE);
        assert!(matches!(
            fixture.action_rx.try_recv(),
            Ok(UserAction::ResumeSavedSession { .. })
        ));
    }

    #[test]
    fn launch_time_picker_opens_the_sessions_surface_over_the_welcome_screen() {
        let mut fixture = saved_sessions_fixture();
        let frame = draw_surface_fixture(&mut fixture, 120, 34);
        assert!(
            frame.contains("Sessions")
                && frame.contains("/resume to continue a saved conversation"),
            "{frame}"
        );
        assert_eq!(fixture.state.status, AppStatus::Idle);
        assert!(fixture.state.viewport.transcript_area.is_some());
    }

    fn submit_slash(fixture: &mut Fixture, command: &str) {
        crate::slash_command_actions::handle_slash_command(
            command,
            &mut fixture.config,
            &fixture.shared_config,
            &mut fixture.state,
            &fixture.action_tx,
        );
    }

    fn assert_surface_goldens(fixture: &mut Fixture, name: &str) {
        for width in [80, 120, 160] {
            for height in [24, 34] {
                let frame = draw_surface_fixture(fixture, width, height);
                crate::test_support::assert_golden(
                    &format!("surface-{name}-{width}x{height}"),
                    &frame,
                );
            }
        }
    }

    fn schedule_fixture() -> Fixture {
        let mut fixture = Fixture::new();
        fixture.state = crate::test_support::golden_state();
        fixture.state.alarm_time_zone = Some(chrono::FixedOffset::east_opt(0).unwrap());
        let now = chrono::DateTime::parse_from_rfc3339("2026-12-01T14:22:00Z")
            .unwrap()
            .timestamp_millis();
        fixture.state.alarm_now_ms = Some(Box::new(move || Some(now)));
        fixture
            .state
            .update(TuiEvent::AlarmsUpdated(Some(orca_runtime::AlarmsView {
                alarms: [
                    ("a1", "Review the build", -3 * 60_000),
                    ("a2", "Check CI\nRead the full report", 10 * 60_000),
                    ("a3", "Review the release", 153_480_000),
                ]
                .map(|(id, note, delay)| orca_runtime::Alarm {
                    id: id.into(),
                    note: note.into(),
                    set_at_ms: now - 60 * 60_000,
                    due_at_ms: now + delay,
                })
                .into(),
                hold: Some(orca_runtime::AlarmHold::Limit),
                read_only: false,
            })));
        submit_slash(&mut fixture, "/schedule");
        fixture
    }

    #[test]
    fn golden_schedule_panel_and_console_page() {
        let mut fixture = schedule_fixture();
        let frame = draw_surface_fixture(&mut fixture, 160, 34);
        assert!(frame.contains("Held after 20 wakes without you"), "{frame}");
        assert!(frame.contains("Enter to continue"), "{frame}");
        assert!(
            frame.contains("a1 · 14:19 (3 min late) · Review the build"),
            "{frame}"
        );
        assert!(
            frame.contains("a2 · 14:32 (in 10 min) · Check CI"),
            "{frame}"
        );
        assert!(frame.contains("a3 · Dec 3 09:00"), "{frame}");
        assert_surface_goldens(&mut fixture, "schedule");

        surface_key(&mut fixture, KeyCode::Down, KeyModifiers::NONE);
        console_key(&mut fixture, 'o');
        let frame = draw_surface_fixture(&mut fixture, 160, 40);
        assert!(frame.contains("Read the full report"), "{frame}");
        assert!(!frame.contains("◷"), "{frame}");
        crate::test_support::assert_golden("console-page-schedule-160x40", &frame);

        let frame = draw_surface_fixture(&mut fixture, 139, 34);
        assert!(frame.contains("Space to preview"), "{frame}");
        surface_key(&mut fixture, KeyCode::Char(' '), KeyModifiers::NONE);
        let detail = draw_surface_fixture(&mut fixture, 139, 34);
        assert!(detail.contains("Read the full report"), "{detail}");
        surface_key(&mut fixture, KeyCode::Char(' '), KeyModifiers::NONE);
        route_surface_event(&mut fixture, Event::Paste("Check CI".into()));
        let frame = draw_surface_fixture(&mut fixture, 139, 34);
        assert!(frame.contains("Alt+Space to preview"), "{frame}");
        surface_key(&mut fixture, KeyCode::Char(' '), KeyModifiers::ALT);
        let detail = draw_surface_fixture(&mut fixture, 139, 34);
        assert!(detail.contains("Read the full report"), "{detail}");
    }

    #[test]
    fn schedule_uses_the_live_view_and_clamps_the_filtered_selection() {
        let mut fixture = schedule_fixture();
        draw_surface_fixture(&mut fixture, 120, 34);
        for key in ['R', 'e', 'v', 'i', 'e', 'w'] {
            surface_key(&mut fixture, KeyCode::Char(key), KeyModifiers::NONE);
        }
        surface_key(&mut fixture, KeyCode::Down, KeyModifiers::NONE);
        assert_eq!(fixture.state.command_surface.as_ref().unwrap().selected, 1);
        let mut view = fixture.state.alarms.clone().unwrap();
        view.alarms.pop();
        fixture
            .state
            .update(TuiEvent::AlarmsUpdated(Some(view.clone())));
        assert_eq!(fixture.state.command_surface.as_ref().unwrap().selected, 0);
        let frame = draw_surface_fixture(&mut fixture, 120, 34);
        assert!(
            frame.contains("a1 · 14:19") && !frame.contains("a3 ·"),
            "{frame}"
        );
        assert!(!frame.contains("a2 ·"), "{frame}");

        surface_key(&mut fixture, KeyCode::Char('u'), KeyModifiers::CONTROL);
        surface_key(&mut fixture, KeyCode::Char('2'), KeyModifiers::NONE);
        let frame = draw_surface_fixture(&mut fixture, 120, 34);
        assert!(
            frame.contains("a2 · 14:32") && !frame.contains("a1 ·"),
            "{frame}"
        );
        surface_key(&mut fixture, KeyCode::Esc, KeyModifiers::NONE);
        assert!(fixture.state.command_surface.is_none());
        submit_slash(&mut fixture, "/schedule");

        view.alarms.truncate(1);
        view.hold = None;
        fixture
            .state
            .update(TuiEvent::AlarmsUpdated(Some(view.clone())));
        let frame = draw_surface_fixture(&mut fixture, 120, 34);
        assert!(
            frame.contains("a1 · 14:19") && !frame.contains("a2 ·"),
            "{frame}"
        );

        view.read_only = true;
        fixture.state.update(TuiEvent::AlarmsUpdated(Some(view)));
        let frame = draw_surface_fixture(&mut fixture, 120, 34);
        assert!(
            frame.contains("This conversation's alarms were saved by a newer version of Orca."),
            "{frame}"
        );
        assert!(!frame.contains("Ctrl+D"), "{frame}");
        console_key(&mut fixture, 'd');
        assert!(fixture.state.confirm.is_none());

        fixture.state.update(TuiEvent::AlarmsUpdated(None));
        let frame = draw_surface_fixture(&mut fixture, 120, 34);
        assert!(
            frame
                .contains("Alarms are available only in the main conversation of the terminal UI."),
            "{frame}"
        );

        fixture
            .state
            .update(TuiEvent::AlarmsUpdated(Some(Default::default())));
        let frame = draw_surface_fixture(&mut fixture, 120, 34);
        assert!(frame.contains("Nothing is scheduled."), "{frame}");
    }

    fn assert_recurring_schedule_shortcut(key: char) {
        let store = orca_runtime::schedules::ScheduleStore::restore(None, None);
        store.set_clock(std::sync::Arc::new(|| 0));
        crate::surfaces::schedule::tests::create_task(&store, "Daily digest", 10);
        for console in [false, true] {
            let mut fixture = schedule_fixture();
            draw_surface_fixture(&mut fixture, 160, 40);
            if fixture.state.console.is_some() != console {
                fixture.state.toggle_console().unwrap();
            }
            assert_eq!(fixture.state.console.is_some(), console);
            fixture.state.alarms = None;
            fixture.state.schedules = Some(store.view());
            fixture.state.schedule_now_ms = Some(Box::new(|| Some(0)));
            draw_surface_fixture(&mut fixture, 160, 40);
            assert_eq!(
                fixture.state.console_layout() != crate::console::ConsoleLayout::Off,
                console
            );
            console_key(&mut fixture, key);
            let action = fixture.action_rx.try_recv().unwrap();
            match (key, action) {
                (
                    's',
                    UserAction::ScheduleCommand(crate::protocol::ScheduleCommand::Pause { id }),
                )
                | (
                    'r',
                    UserAction::ScheduleCommand(crate::protocol::ScheduleCommand::RunNow { id }),
                ) => assert_eq!(id, "s1"),
                (_, action) => panic!("unexpected action {action:?}"),
            }
        }
    }

    #[test]
    fn recurring_schedule_ctrl_s_reaches_both_layouts() {
        assert_recurring_schedule_shortcut('s');
    }

    #[test]
    fn recurring_schedule_ctrl_s_resumes_a_paused_task_in_both_layouts() {
        use orca_runtime::schedules::{PausedBy, ScheduleStore};

        let store = ScheduleStore::restore(None, None);
        store.set_clock(std::sync::Arc::new(|| 0));
        let task = crate::surfaces::schedule::tests::create_task(&store, "Daily digest", 10);
        store.pause(&task.id, PausedBy::Person).unwrap();
        for console in [false, true] {
            let mut fixture = schedule_fixture();
            draw_surface_fixture(&mut fixture, 160, 40);
            if fixture.state.console.is_some() != console {
                fixture.state.toggle_console().unwrap();
            }
            fixture.state.alarms = None;
            fixture.state.schedules = Some(store.view());
            fixture.state.schedule_now_ms = Some(Box::new(|| Some(0)));
            let frame = draw_surface_fixture(&mut fixture, 160, 40);
            assert!(frame.contains("Ctrl+S to resume"), "{frame}");
            console_key(&mut fixture, 's');
            assert!(matches!(
                fixture.action_rx.try_recv(),
                Ok(UserAction::ScheduleCommand(crate::protocol::ScheduleCommand::Resume { id })) if id == task.id
            ));
        }
    }

    #[test]
    fn recurring_schedule_ctrl_r_reaches_both_layouts() {
        assert_recurring_schedule_shortcut('r');
    }

    #[test]
    fn schedule_cancel_uses_the_highlighted_alarm_and_standard_confirmation() {
        let mut fixture = schedule_fixture();
        draw_surface_fixture(&mut fixture, 120, 34);
        surface_key(&mut fixture, KeyCode::Down, KeyModifiers::NONE);
        console_key(&mut fixture, 'd');
        let frame = draw_surface_fixture(&mut fixture, 120, 34);
        assert!(frame.contains("Cancel alarm a2?"), "{frame}");
        assert!(
            frame.contains("Check CI") && frame.contains("Read the full report"),
            "{frame}"
        );
        assert_eq!(
            fixture.state.confirm.as_ref().unwrap().confirm_label,
            "Cancel alarm"
        );
        surface_key(&mut fixture, KeyCode::Esc, KeyModifiers::NONE);
        assert!(fixture.state.confirm.is_none());
        assert!(fixture.action_rx.try_recv().is_err());

        console_key(&mut fixture, 'd');
        draw_surface_fixture(&mut fixture, 120, 34);
        surface_key(&mut fixture, KeyCode::Enter, KeyModifiers::NONE);
        assert!(matches!(fixture.action_rx.try_recv(),
            Ok(UserAction::AlarmControl(orca_runtime::runtime_host::AlarmControl::Cancel { id })) if id == "a2"
        ));
        assert!(fixture.state.command_surface.is_some());
        surface_key(&mut fixture, KeyCode::Char('d'), KeyModifiers::NONE);
        assert_eq!(fixture.state.command_surface.as_ref().unwrap().query, "d");
        assert!(fixture.action_rx.try_recv().is_err());
        assert!(fixture.state.confirm.is_none());
    }

    #[test]
    fn schedule_enter_continues_each_hold_even_with_no_matching_rows() {
        use orca_runtime::AlarmHold;
        use orca_runtime::runtime_host::AlarmControl;

        let mut fixture = schedule_fixture();
        draw_surface_fixture(&mut fixture, 120, 34);
        surface_key(&mut fixture, KeyCode::Char('q'), KeyModifiers::NONE);
        let mut view = fixture.state.alarms.clone().unwrap();
        for (hold, title) in [
            (Some(AlarmHold::Limit), "Held after 20 wakes without you"),
            (
                Some(AlarmHold::Interrupted),
                "Waiting for your next message",
            ),
            (None, "Nothing matches."),
        ] {
            view.hold = hold;
            fixture
                .state
                .update(TuiEvent::AlarmsUpdated(Some(view.clone())));
            let frame = draw_surface_fixture(&mut fixture, 120, 34);
            assert!(frame.contains(title), "{frame}");
            assert_eq!(
                frame.contains("Enter to continue"),
                hold.is_some(),
                "{frame}"
            );
            surface_key(&mut fixture, KeyCode::Enter, KeyModifiers::NONE);
            if hold.is_some() {
                assert!(matches!(
                    fixture.action_rx.try_recv(),
                    Ok(UserAction::AlarmControl(AlarmControl::Continue))
                ));
            } else {
                assert!(fixture.action_rx.try_recv().is_err());
            }
        }
    }

    #[test]
    fn schedule_opens_during_a_turn_and_shows_a_control_error_without_ending_it() {
        let mut fixture = schedule_fixture();
        fixture.state.clear_command_surface();
        fixture.state.enter_running();
        route_surface_event(&mut fixture, Event::Paste("/schedule".into()));
        surface_key(&mut fixture, KeyCode::Enter, KeyModifiers::NONE);
        let frame = draw_surface_fixture(&mut fixture, 160, 40);
        assert!(frame.contains("Search alarms and tasks"), "{frame}");
        assert!(fixture.action_rx.try_recv().is_err());

        console_key(&mut fixture, 'o');
        let expected = orca_runtime::AlarmError::UnknownId("a1".into()).to_string();
        fixture
            .state
            .update(TuiEvent::AlarmControlRejected(expected.clone()));
        assert_eq!(fixture.state.status, AppStatus::Running);
        let frame = draw_surface_fixture(&mut fixture, 160, 40);
        assert!(frame.contains(&expected), "{frame}");
    }

    #[test]
    fn expand_hint_preserves_sessions_content_on_short_frames() {
        let mut fixture = saved_sessions_fixture();
        console_key(&mut fixture, 'a');
        let frame = draw_surface_fixture(&mut fixture, 120, 24);
        assert!(frame.contains("Other thread"), "{frame}");
        assert!(frame.contains("History Healthy"), "{frame}");
    }

    #[test]
    fn golden_sessions_surface() {
        let mut fixture = saved_sessions_fixture_with_age(
            chrono::TimeDelta::days(2) + chrono::TimeDelta::minutes(1),
        );
        surface_key(&mut fixture, KeyCode::Char('a'), KeyModifiers::CONTROL);
        assert_surface_goldens(&mut fixture, "sessions");
    }

    fn empty_sessions_fixture() -> Fixture {
        let mut fixture = Fixture::new();
        crate::surfaces::sessions::show_session_page(
            &mut fixture.state,
            paged_sessions(&[], None, true),
        );
        fixture
    }

    fn show_empty_archive(fixture: &mut Fixture) {
        crate::surfaces::sessions::with_pages([(0, paged_sessions(&[], None, true))], || {
            surface_key(fixture, KeyCode::Char('g'), KeyModifiers::CONTROL);
        });
    }

    #[test]
    fn sessions_preview_stays_closed_after_visiting_an_empty_archive() {
        let mut fixture = saved_sessions_fixture();
        draw_surface_fixture(&mut fixture, 80, 24);
        surface_key(&mut fixture, KeyCode::Char(' '), KeyModifiers::NONE);
        let preview = draw_surface_fixture(&mut fixture, 80, 24);
        assert!(preview.contains("Session ID"), "{preview}");
        show_empty_archive(&mut fixture);
        let empty = draw_surface_fixture(&mut fixture, 80, 24);
        assert!(empty.contains("No archived conversations."), "{empty}");
        let active = paged_sessions(&[("saved", "/work/demo-app")], None, true);
        crate::surfaces::sessions::with_pages([(0, active)], || {
            surface_key(&mut fixture, KeyCode::Char('g'), KeyModifiers::CONTROL);
        });
        let list = draw_surface_fixture(&mut fixture, 80, 24);
        assert!(list.contains("Space to preview"), "{list}");
        assert!(!list.contains("Session ID"), "{list}");
    }

    #[test]
    fn sessions_preview_stays_closed_after_an_empty_refresh() {
        let mut fixture = saved_sessions_fixture();
        draw_surface_fixture(&mut fixture, 80, 24);
        surface_key(&mut fixture, KeyCode::Char(' '), KeyModifiers::NONE);
        let preview = draw_surface_fixture(&mut fixture, 80, 24);
        assert!(preview.contains("Session ID"), "{preview}");
        crate::surfaces::sessions::refresh(
            &mut fixture.state,
            Vec::new(),
            None,
            true,
            "Updated".into(),
        );
        let sessions = paged_sessions(&[("saved", "/work/demo-app")], None, true).sessions;
        crate::surfaces::sessions::refresh(
            &mut fixture.state,
            sessions,
            None,
            true,
            "Updated".into(),
        );
        let list = draw_surface_fixture(&mut fixture, 80, 24);
        assert!(list.contains("Space to preview"), "{list}");
        assert!(!list.contains("Session ID"), "{list}");
    }

    #[test]
    fn sessions_empty_project_offers_only_view_toggles() {
        let mut fixture = empty_sessions_fixture();
        let frame = draw_surface_fixture(&mut fixture, 120, 34);
        assert!(
            frame.contains("No saved conversations in this project. Ctrl+A shows all projects."),
            "{frame}"
        );
        assert!(frame.contains(
            "Ctrl+A to show all projects · Ctrl+T to show test sessions · Ctrl+G to show archived conversations · Esc to close"
        ), "{frame}");
        assert!(!frame.contains("Enter to resume"), "{frame}");
        assert!(!frame.contains("Ctrl+Y to copy"), "{frame}");

        surface_key(&mut fixture, KeyCode::Char('a'), KeyModifiers::CONTROL);
        let frame = draw_surface_fixture(&mut fixture, 120, 34);
        assert!(frame.contains("No saved conversations."), "{frame}");
    }

    #[test]
    fn sessions_empty_archive_offers_only_view_toggles() {
        let mut fixture = empty_sessions_fixture();
        show_empty_archive(&mut fixture);
        let frame = draw_surface_fixture(&mut fixture, 120, 34);
        assert!(frame.contains("No archived conversations."), "{frame}");
        assert!(frame.contains(
            "Ctrl+A to show all projects · Ctrl+T to show test sessions · Ctrl+G to show active conversations · Esc to close"
        ), "{frame}");
        assert!(!frame.contains("Ctrl+E to unarchive"), "{frame}");
        assert!(!frame.contains("Ctrl+Y to copy"), "{frame}");
    }

    #[test]
    fn sessions_empty_search_keeps_the_no_matches_message() {
        let mut fixture = saved_sessions_fixture();
        crate::surfaces::sessions::with_pages([(0, paged_sessions(&[], None, true))], || {
            route_surface_event(&mut fixture, Event::Paste("zzzz".into()));
        });
        let frame = draw_surface_fixture(&mut fixture, 120, 34);
        assert!(frame.contains("No saved conversations match."), "{frame}");
        assert!(!frame.contains("Enter to resume"), "{frame}");
    }

    #[test]
    fn golden_sessions_empty_views() {
        let mut fixture = empty_sessions_fixture();
        crate::test_support::assert_golden(
            "surface-sessions-empty-project-120x34",
            &draw_surface_fixture(&mut fixture, 120, 34),
        );
        show_empty_archive(&mut fixture);
        crate::test_support::assert_golden(
            "surface-sessions-empty-archived-120x34",
            &draw_surface_fixture(&mut fixture, 120, 34),
        );
    }

    #[test]
    fn form_only_surfaces_close_on_the_first_escape() {
        for command in ["/config", "/model", "/mode"] {
            let mut fixture = Fixture::new();
            submit_slash(&mut fixture, command);
            assert!(
                fixture
                    .state
                    .command_surface
                    .as_ref()
                    .is_some_and(|surface| surface.form.is_some())
            );
            surface_key(&mut fixture, KeyCode::Esc, KeyModifiers::NONE);
            assert!(fixture.state.command_surface.is_none(), "{command}");
        }
    }

    #[test]
    fn config_model_and_mode_open_the_same_surface() {
        for (command, focus) in [("/config", 0), ("/model", 0), ("/mode", 2)] {
            let mut fixture = Fixture::new();
            submit_slash(&mut fixture, command);
            let surface = fixture
                .state
                .command_surface
                .as_ref()
                .expect("model surface");
            assert_eq!(surface.kind, SurfaceKind::ModelMode);
            assert_eq!(surface.form.as_ref().unwrap().focus, focus);
        }
    }

    #[test]
    fn model_items_show_cache_hit_and_miss_prices() {
        let mut fixture = Fixture::new();
        submit_slash(&mut fixture, "/model");
        let frame = draw_surface_fixture(&mut fixture, 120, 34);
        assert!(
            frame.contains("$0.15/M in · $0.003/M cached · $0.6/M out"),
            "{frame}"
        );
    }

    #[test]
    fn peak_label_reflects_the_clock() {
        let mut fixture = Fixture::new();
        submit_slash(&mut fixture, "/model");
        set_model_surface_clock(&mut fixture, orca_runtime::pricing::rates::peak_instant());
        assert!(
            draw_surface_fixture(&mut fixture, 120, 34).contains("Peak · prices are doubled until")
        );
        set_model_surface_clock(
            &mut fixture,
            orca_runtime::pricing::rates::off_peak_instant(),
        );
        assert!(
            draw_surface_fixture(&mut fixture, 120, 34).contains("Off-peak · half price until")
        );
    }

    #[test]
    fn choosing_full_auto_still_asks_for_full_access() {
        let mut fixture = Fixture::new();
        fixture.state.approval_mode = ApprovalMode::AutoEdit;
        submit_slash(&mut fixture, "/mode");
        surface_key(&mut fixture, KeyCode::Right, KeyModifiers::NONE);
        surface_key(&mut fixture, KeyCode::Enter, KeyModifiers::NONE);
        assert!(fixture.state.full_access_confirmation.is_some());
        assert!(fixture.action_rx.is_empty());
    }

    #[test]
    fn choosing_pro_during_auto_edit_only_sends_the_model_and_waits_for_acknowledgement() {
        let mut fixture = Fixture::new();
        fixture.state.model_name = orca_core::model::FLASH_MODEL.into();
        fixture.state.approval_mode = ApprovalMode::AutoEdit;
        fixture.state.enter_running();
        submit_slash(&mut fixture, "/model");
        surface_key(&mut fixture, KeyCode::Down, KeyModifiers::NONE);
        surface_key(&mut fixture, KeyCode::Enter, KeyModifiers::NONE);
        let UserAction::SetModel(encoded) = fixture.action_rx.try_recv().unwrap() else {
            panic!("expected settings action");
        };
        let intent = crate::slash_command_actions::decode_settings_intent(&encoded).unwrap();
        assert_eq!(intent.model.as_deref(), Some(orca_core::model::PRO_MODEL));
        assert_eq!(intent.approval_mode, None);
        assert_eq!(intent.reasoning_effort, None);
        assert!(fixture.state.command_surface.is_some());
        assert!(fixture.state.transcript.messages.is_empty());
        fixture.state.update(TuiEvent::SettingsUpdated {
            model: orca_core::model::PRO_MODEL.into(),
            reasoning_effort: fixture.state.reasoning_effort,
            approval_mode: ApprovalMode::AutoEdit,
        });
        fixture.state.update(TuiEvent::SettingsReply {
            id: intent.reply_id.unwrap(),
            result: Ok(()),
        });
        assert!(fixture.state.command_surface.is_none());
        assert!(
            matches!(&fixture.state.transcript.messages[0], crate::transcript_state::ChatMessage::System { text, .. } if text.contains(orca_core::model::PRO_MODEL))
        );
    }

    #[test]
    fn submitting_a_mode_change_keeps_the_form_open_for_a_runtime_refusal() {
        let mut fixture = Fixture::new();
        fixture.state.approval_mode = ApprovalMode::AutoEdit;
        fixture.state.enter_running();
        submit_slash(&mut fixture, "/mode");
        surface_key(&mut fixture, KeyCode::Left, KeyModifiers::NONE);
        surface_key(&mut fixture, KeyCode::Enter, KeyModifiers::NONE);
        let UserAction::SetModel(encoded) = fixture.action_rx.try_recv().unwrap() else {
            panic!("expected settings action");
        };
        let intent = crate::slash_command_actions::decode_settings_intent(&encoded).unwrap();
        let message = "Finish the current turn before changing mode.";
        fixture.state.update(TuiEvent::SettingsReply {
            id: intent.reply_id.unwrap(),
            result: Err(message.into()),
        });
        assert!(fixture.state.command_surface.is_some());
        assert!(fixture.state.transcript.messages.is_empty());
        assert!(draw_surface_fixture(&mut fixture, 120, 34).contains(message));
    }

    #[test]
    fn model_with_an_argument_still_applies_directly() {
        let mut fixture = Fixture::new();
        submit_slash(&mut fixture, "/model deepseek-v4-flash");
        let Ok(UserAction::SetModel(encoded)) = fixture.action_rx.try_recv() else {
            panic!("expected model selection");
        };
        let intent = crate::slash_command_actions::decode_settings_intent(&encoded).unwrap();
        assert_eq!(intent.model.as_deref(), Some(orca_core::model::FLASH_MODEL));
        assert!(intent.reply_id.is_some());
        assert!(fixture.state.command_surface.is_none());
    }

    #[test]
    fn model_form_shows_inline_effort_and_mode_choices() {
        let mut fixture = Fixture::new();
        fixture.state.reasoning_effort = orca_core::config::ReasoningEffort::Max;
        fixture.state.approval_mode = ApprovalMode::FullAuto;
        submit_slash(&mut fixture, "/mode");
        let frame = draw_surface_fixture(&mut fixture, 120, 34);
        assert!(frame.contains("effort  ○ low  ○ high  ● max"), "{frame}");
        assert!(
            frame.contains("› mode  ○ suggest  ○ auto-edit  ● full-auto  ○ plan"),
            "{frame}"
        );
        surface_key(&mut fixture, KeyCode::Right, KeyModifiers::NONE);
        let frame = draw_surface_fixture(&mut fixture, 120, 34);
        assert!(
            frame.contains("› mode  ○ suggest  ○ auto-edit  ○ full-auto  ● plan"),
            "{frame}"
        );
    }

    #[test]
    fn model_pricing_label_includes_the_local_day_and_fractional_offset() {
        let mut fixture = Fixture::new();
        submit_slash(&mut fixture, "/model");
        set_model_surface_clock(&mut fixture, "2026-11-29T01:00:00Z".parse().unwrap());
        let frame = draw_surface_fixture(&mut fixture, 120, 34);
        assert!(
            frame.contains("Off-peak · half price until Mon 09:00"),
            "{frame}"
        );
    }

    #[test]
    fn sessions_hints_follow_the_project_filter_and_ctrl_n_moves_selection() {
        let mut fixture = saved_sessions_fixture();
        surface_key(&mut fixture, KeyCode::Char('a'), KeyModifiers::CONTROL);
        let frame = draw_surface_fixture(&mut fixture, 120, 34);
        assert!(
            frame.contains("Ctrl+A to show this project only"),
            "{frame}"
        );
        assert!(!frame.contains("to start a new session"), "{frame}");
        let before = selected_session_id(&fixture);
        surface_key(&mut fixture, KeyCode::Char('n'), KeyModifiers::CONTROL);
        assert!(fixture.action_rx.is_empty());
        assert_ne!(selected_session_id(&fixture), before);
    }

    #[test]
    fn golden_model_mode_surface() {
        let mut fixture = Fixture::new();
        fixture.state.model_name = orca_core::model::FLASH_MODEL.into();
        submit_slash(&mut fixture, "/model");
        set_model_surface_clock(
            &mut fixture,
            orca_runtime::pricing::rates::off_peak_instant(),
        );
        assert_surface_goldens(&mut fixture, "model");
    }

    fn set_model_surface_clock(fixture: &mut Fixture, now: chrono::DateTime<chrono::Utc>) {
        let surface = fixture.state.command_surface.as_mut().unwrap();
        let crate::command_surface::SurfaceData::ModelMode(data) = &mut surface.data else {
            panic!("model surface")
        };
        data.clock = Some(now);
    }

    #[test]
    fn mcp_add_never_shows_url_credentials_in_frames() {
        let dir = tempfile::tempdir().unwrap();
        let mut fixture = Fixture::new();
        open_mcp_in_test_dir(&mut fixture, dir.path());
        surface_key(&mut fixture, KeyCode::Enter, KeyModifiers::NONE);
        route_surface_event(&mut fixture, Event::Paste("notes".into()));
        surface_key(&mut fixture, KeyCode::Tab, KeyModifiers::NONE);
        surface_key(&mut fixture, KeyCode::Right, KeyModifiers::NONE);
        surface_key(&mut fixture, KeyCode::Tab, KeyModifiers::NONE);
        let user = "fixture-user";
        let password = ["fixture", "password"].join("-");
        let query = "fixture-query-value";
        route_surface_event(
            &mut fixture,
            Event::Paste(format!(
                "https://{user}:{password}@example.invalid/mcp?key={query}"
            )),
        );
        let before = draw_surface_fixture(&mut fixture, 120, 34);
        surface_key(&mut fixture, KeyCode::Enter, KeyModifiers::NONE);
        let after = draw_surface_fixture(&mut fixture, 120, 34);
        for frame in [&before, &after] {
            for value in [user, password.as_str(), query] {
                assert!(!frame.contains(value), "credential was rendered");
            }
        }
        assert!(after.contains("token from the environment"));
        assert!(
            orca_core::config::user_edit::list_user_mcp_servers_in(dir.path())
                .unwrap()
                .servers
                .is_empty()
        );
    }

    #[test]
    fn mcp_argument_values_are_masked_in_form_and_saved_detail() {
        let dir = tempfile::tempdir().unwrap();
        let mut fixture = Fixture::new();
        open_mcp_in_test_dir(&mut fixture, dir.path());
        surface_key(&mut fixture, KeyCode::Enter, KeyModifiers::NONE);
        route_surface_event(&mut fixture, Event::Paste("notes".into()));
        surface_key(&mut fixture, KeyCode::Tab, KeyModifiers::NONE);
        surface_key(&mut fixture, KeyCode::Tab, KeyModifiers::NONE);
        route_surface_event(&mut fixture, Event::Paste("notes-mcp".into()));
        surface_key(&mut fixture, KeyCode::Tab, KeyModifiers::NONE);
        let args = "--api-key fixture-one --token=fixture-two --password 'fixture three' --secret fixture-four --auth fixture-five -H 'Authorization: Bearer fixture-six' --header='authorization: Basic fixture-seven' sk-fixture-eight --label notes";
        route_surface_event(&mut fixture, Event::Paste(args.into()));
        let form = draw_surface_fixture(&mut fixture, 240, 34);
        surface_key(&mut fixture, KeyCode::Enter, KeyModifiers::NONE);
        let detail = draw_surface_fixture(&mut fixture, 240, 34);
        let stored = orca_core::config::user_edit::list_user_mcp_servers_in(dir.path()).unwrap();
        assert_eq!(stored.servers[0].args, shlex::split(args).unwrap());
        for frame in [form, detail] {
            assert!(
                frame.contains("--api-key") && frame.contains("<redacted>"),
                "{frame}"
            );
            for word in [
                "fixture-one",
                "fixture-two",
                "fixture three",
                "fixture-four",
                "fixture-five",
                "fixture-six",
                "fixture-seven",
                "fixture-eight",
            ] {
                assert!(!frame.contains(word), "credential was rendered");
            }
        }
    }

    #[test]
    fn mcp_add_shows_the_focused_name_and_error_at_80_by_12() {
        let mut fixture = Fixture::new();
        submit_slash(&mut fixture, "/mcp");
        surface_key(&mut fixture, KeyCode::Enter, KeyModifiers::NONE);
        surface_key(&mut fixture, KeyCode::Enter, KeyModifiers::NONE);
        let frame = draw_surface_fixture(&mut fixture, 80, 12);
        assert!(frame.contains("Name  server name"), "{frame}");
        assert!(frame.contains("invalid MCP server name"), "{frame}");
    }

    #[test]
    fn remote_mcp_surface_shows_only_remote_servers() {
        let dir = tempfile::tempdir().unwrap();
        let mut fixture = Fixture::new();
        fixture.state.attached_session = true;
        fixture
            .state
            .mcp_catalog
            .servers
            .push(crate::surface_projection::McpServerView {
                name: "remote-notes".into(),
                status: crate::surface_projection::McpServerStatusView::Connected,
                prompts_error: None,
            });
        orca_core::config::user_edit::add_user_mcp_server_in(
            dir.path(),
            &orca_core::mcp_types::McpServerConfig {
                name: "local-only".into(),
                command: Some("fixture".into()),
                ..Default::default()
            },
        )
        .unwrap();
        open_mcp_in_test_dir(&mut fixture, dir.path());
        let frame = draw_surface_fixture(&mut fixture, 120, 34);
        assert!(
            frame.contains("remote-notes") && !frame.contains("local-only"),
            "{frame}"
        );
        for text in ["Add a server", "to reconnect", "to remove", "to log in"] {
            assert!(!frame.contains(text), "{frame}");
        }
        surface_key(&mut fixture, KeyCode::Char('r'), KeyModifiers::CONTROL);
        assert!(fixture.action_rx.try_recv().is_err());
    }

    #[test]
    fn invalid_saved_mcp_entry_remains_visible_with_its_diagnostic() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("config.toml"),
            "[[mcp_servers]]\nname = 'bad-notes'\ncommand = 'fixture'\ntool_timeout_ms = 'soon'\n",
        )
        .unwrap();
        let mut fixture = Fixture::new();
        open_mcp_in_test_dir(&mut fixture, dir.path());
        let frame = draw_surface_fixture(&mut fixture, 120, 34);
        assert!(frame.lines().any(|line| line.contains("invalid MCP server entry") && line.contains("bad-notes")), "{frame}");
        assert!(
            frame
                .lines()
                .any(|line| line.trim_start().starts_with("›") && line.contains("bad-notes")),
            "{frame}"
        );
        assert!(
            frame.contains("tool_timeout_ms") && !frame.contains("soon"),
            "{frame}"
        );
    }

    #[test]
    fn mcp_rows_show_pending_saved_changes_and_only_available_actions() {
        let dir = tempfile::tempdir().unwrap();
        let mut fixture = Fixture::new();
        let mut config = orca_core::mcp_types::McpServerConfig {
            name: "docs".into(),
            command: Some("docs-mcp".into()),
            ..Default::default()
        };
        orca_core::config::user_edit::add_user_mcp_server_in(dir.path(), &config).unwrap();
        config.name = "saved-only".into();
        orca_core::config::user_edit::add_user_mcp_server_in(dir.path(), &config).unwrap();
        fixture
            .state
            .mcp_catalog
            .servers
            .push(crate::surface_projection::McpServerView {
                name: "docs".into(),
                status: crate::surface_projection::McpServerStatusView::Connected,
                prompts_error: None,
            });
        fixture.state.mcp_server_configs = vec![orca_core::mcp_types::McpServerConfig {
            name: "docs".into(),
            ..config
        }];
        open_mcp_in_test_dir(&mut fixture, dir.path());
        surface_key(&mut fixture, KeyCode::Char('e'), KeyModifiers::CONTROL);
        let frame = draw_surface_fixture(&mut fixture, 120, 34);
        assert!(frame.contains("connected · saved: disabled"), "{frame}");
        surface_key(&mut fixture, KeyCode::Char('g'), KeyModifiers::CONTROL);
        let saved = orca_core::config::user_edit::list_user_mcp_servers_in(dir.path())
            .unwrap()
            .servers;
        assert_eq!(
            saved[0].tool_loading,
            orca_core::mcp_types::McpToolLoading::OnDemand
        );
        let frame = draw_surface_fixture(&mut fixture, 120, 34);
        assert!(frame.contains("Takes effect in new sessions."), "{frame}");
        assert!(frame.contains("saved: disabled, on demand"), "{frame}");
        surface_key(&mut fixture, KeyCode::Down, KeyModifiers::NONE);
        let frame = draw_surface_fixture(&mut fixture, 120, 34);
        assert!(
            !frame.contains("to reconnect") && !frame.contains("to log"),
            "{frame}"
        );
    }

    #[test]
    fn mcp_opens_with_no_servers_and_offers_to_add_one() {
        let mut fixture = Fixture::new();
        submit_slash(&mut fixture, "/mcp");
        let frame = draw_surface_fixture(&mut fixture, 120, 34);
        assert!(
            frame.contains("+ Add a server") && !frame.contains("orca mcp add"),
            "{frame}"
        );
        assert!(fixture.state.transcript.messages.is_empty());
    }

    fn mcp_surface_fixture() -> Fixture {
        let mut fixture = Fixture::new();
        fixture.config.mcp_servers = vec![orca_core::mcp_types::McpServerConfig {
            name: "docs".into(),
            command: Some("docs-mcp".into()),
            ..Default::default()
        }];
        fixture.shared_config.lock().unwrap().mcp_servers = fixture.config.mcp_servers.clone();
        fixture.state.mcp_server_configs = fixture.config.mcp_servers.clone();
        fixture
            .state
            .mcp_catalog
            .prompts
            .push(crate::surface_projection::McpPromptView {
                server: "docs".into(),
                name: "summarize".into(),
                description: Some("Summarize a document".into()),
                arguments: vec![],
            });
        submit_slash(&mut fixture, "/mcp");
        fixture
    }

    #[test]
    fn adding_a_server_writes_the_user_config_and_says_new_sessions() {
        let dir = tempfile::tempdir().unwrap();
        let mut fixture = Fixture::new();
        open_mcp_in_test_dir(&mut fixture, dir.path());
        surface_key(&mut fixture, KeyCode::Enter, KeyModifiers::NONE);
        route_surface_event(&mut fixture, Event::Paste("notes".into()));
        surface_key(&mut fixture, KeyCode::Tab, KeyModifiers::NONE);
        surface_key(&mut fixture, KeyCode::Tab, KeyModifiers::NONE);
        route_surface_event(&mut fixture, Event::Paste("notes-mcp".into()));
        surface_key(&mut fixture, KeyCode::Tab, KeyModifiers::NONE);
        route_surface_event(&mut fixture, Event::Paste("--label 'my notes'".into()));
        surface_key(&mut fixture, KeyCode::Enter, KeyModifiers::NONE);
        let stored = orca_core::config::user_edit::list_user_mcp_servers_in(dir.path()).unwrap();
        assert_eq!(stored.servers.len(), 1);
        assert_eq!(stored.servers[0].name, "notes");
        assert_eq!(stored.servers[0].args, ["--label", "my notes"]);
        assert!(
            fixture.state.mcp_server_configs.is_empty(),
            "the active catalog is unchanged"
        );
        assert_eq!(
            fixture.shared_config.lock().unwrap().mcp_servers.len(),
            0,
            "saving does not edit the active attachment's configuration"
        );
        let frame = draw_surface_fixture(&mut fixture, 120, 34);
        assert!(frame.contains("Takes effect in new sessions."), "{frame}");
    }

    #[test]
    fn removing_a_server_asks_first() {
        let dir = tempfile::tempdir().unwrap();
        let mut fixture = mcp_surface_fixture();
        orca_core::config::user_edit::add_user_mcp_server_in(
            dir.path(),
            &fixture.config.mcp_servers[0],
        )
        .unwrap();
        open_mcp_in_test_dir(&mut fixture, dir.path());
        surface_key(&mut fixture, KeyCode::Char('d'), KeyModifiers::CONTROL);
        assert!(fixture.state.confirm.is_some());
        let read = || {
            orca_core::config::user_edit::list_user_mcp_servers_in(dir.path())
                .unwrap()
                .servers
        };
        assert_eq!(read().len(), 1);
        assert!(draw_surface_fixture(&mut fixture, 120, 34).contains("Remove MCP server?"));
        surface_key(&mut fixture, KeyCode::Enter, KeyModifiers::NONE);
        assert!(read().is_empty());
        assert!(
            fixture
                .state
                .command_surface
                .as_ref()
                .unwrap()
                .notice
                .as_deref()
                == Some("Takes effect in new sessions.")
        );
    }

    #[test]
    fn prompts_tab_prefills_the_prompt_command() {
        let mut fixture = mcp_surface_fixture();
        surface_key(&mut fixture, KeyCode::BackTab, KeyModifiers::SHIFT);
        surface_key(&mut fixture, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(textarea_text(&fixture.textarea), "/mcp__docs__summarize ");
        assert!(fixture.state.command_surface.is_none());
    }

    #[test]
    fn golden_mcp_surface() {
        let mut fixture = mcp_surface_fixture();
        assert_surface_goldens(&mut fixture, "mcp");
        surface_key(&mut fixture, KeyCode::End, KeyModifiers::NONE);
        surface_key(&mut fixture, KeyCode::Enter, KeyModifiers::NONE);
        let frame = draw_surface_fixture(&mut fixture, 120, 34);
        crate::test_support::assert_golden("surface-mcp-add-120x34", &frame);
    }

    fn open_mcp_in_test_dir(fixture: &mut Fixture, dir: &std::path::Path) {
        crate::surfaces::mcp::open(
            &mut fixture.state,
            Some(dir.to_path_buf()),
            fixture.config.mcp_servers.clone(),
        );
    }

    fn skills_fixture() -> (Fixture, crate::test_support::OrcaHomeGuard) {
        let home = crate::test_support::isolate_orca_home();
        for (name, description, body) in [
            (
                "fixture-review",
                "Review a change with evidence",
                "Check the diff before reviewing.",
            ),
            (
                "fixture-tests",
                "Run the smallest check first",
                "Run the focused test.",
            ),
        ] {
            let dir = home.path().join("skills").join(name);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(
                dir.join("SKILL.md"),
                format!("---\nname: {name}\ndescription: {description}\n---\n{body}\n"),
            )
            .unwrap();
        }
        let mut fixture = Fixture::new();
        submit_slash(&mut fixture, "/skills");
        for character in "fixture-".chars() {
            surface_key(&mut fixture, KeyCode::Char(character), KeyModifiers::NONE);
        }
        (fixture, home)
    }

    #[test]
    fn skills_surface_lists_each_skill_once_with_its_description() {
        let (mut fixture, _home) = skills_fixture();
        let frame = draw_surface_fixture(&mut fixture, 80, 34);
        assert_eq!(frame.matches("fixture-review").count(), 1, "{frame}");
        assert!(
            frame.contains("Review a change with evidence · user"),
            "{frame}"
        );
        assert!(
            frame.contains("Run the smallest check first · user"),
            "{frame}"
        );
    }

    #[test]
    fn skill_preview_only_shows_the_body() {
        let (mut fixture, _home) = skills_fixture();
        let frame = draw_surface_fixture(&mut fixture, 120, 34);
        assert!(
            frame.contains("Check the diff before reviewing."),
            "{frame}"
        );
        assert!(!frame.contains("name: fixture-review"), "{frame}");
    }

    #[cfg(unix)]
    #[test]
    fn project_skill_preview_refuses_a_file_linked_outside_the_project_after_opening() {
        let home = crate::test_support::isolate_orca_home();
        let project = tempfile::tempdir().unwrap();
        orca_core::config::folder_trust::set_trust_with_config_dir(
            project.path(),
            home.path(),
            orca_core::config::folder_trust::TrustLevel::Trusted,
        )
        .unwrap();
        let dir = project.path().join(".orca/skills/fixture-project-preview");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("SKILL.md");
        std::fs::write(&path, "---\nname: Preview\n---\nOriginal body\n").unwrap();
        let outside = home.path().join("outside.md");
        std::fs::write(&outside, "Outside preview fixture").unwrap();
        let mut fixture = Fixture::new();
        fixture.state.workspace_path = project.path().display().to_string();
        fixture.config.cwd = Some(project.path().to_path_buf());
        submit_slash(&mut fixture, "/skills");
        route_surface_event(&mut fixture, Event::Paste("fixture-project-preview".into()));
        assert!(draw_surface_fixture(&mut fixture, 120, 34).contains("Original body"));
        std::fs::remove_file(&path).unwrap();
        symlink(outside, path).unwrap();
        let frame = draw_surface_fixture(&mut fixture, 120, 34);
        assert!(!frame.contains("Outside preview fixture"), "{frame}");
        assert!(frame.contains("outside its allowed root"), "{frame}");
    }

    #[test]
    fn skills_panel_prefills_a_reference_that_backspace_removes_whole() {
        let (mut fixture, _home) = skills_fixture();
        surface_key(&mut fixture, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(textarea_text(&fixture.textarea), "$fixture-review ");
        assert!(fixture.state.command_surface.is_none());
        assert!(fixture.action_rx.is_empty());
        assert_eq!(fixture.state.atomic_skill_tokens.bindings().len(), 1);

        surface_key(&mut fixture, KeyCode::Backspace, KeyModifiers::NONE);
        assert_eq!(textarea_text(&fixture.textarea), "$fixture-review");
        surface_key(&mut fixture, KeyCode::Backspace, KeyModifiers::NONE);
        assert_eq!(textarea_text(&fixture.textarea), "");
        assert!(fixture.state.atomic_skill_tokens.is_empty());
    }

    #[test]
    fn switching_skills_resets_the_preview_scroll() {
        let (mut fixture, home) = skills_fixture();
        let skill = home.path().join("skills/fixture-review/SKILL.md");
        use std::io::Write as _;
        std::fs::OpenOptions::new()
            .append(true)
            .open(skill)
            .unwrap()
            .write_all("More detail\n".repeat(30).as_bytes())
            .unwrap();
        draw_surface_fixture(&mut fixture, 120, 24);
        surface_key(&mut fixture, KeyCode::PageDown, KeyModifiers::SHIFT);
        assert!(
            fixture
                .state
                .command_surface
                .as_ref()
                .unwrap()
                .detail_scroll
                > 0
        );
        surface_key(&mut fixture, KeyCode::Down, KeyModifiers::NONE);
        assert_eq!(
            fixture
                .state
                .command_surface
                .as_ref()
                .unwrap()
                .detail_scroll,
            0
        );
        assert!(draw_surface_fixture(&mut fixture, 120, 24).contains("Run the focused test."));
    }

    #[test]
    fn golden_skills_surface() {
        let (mut fixture, _home) = skills_fixture();
        assert_surface_goldens(&mut fixture, "skills");
    }

    #[test]
    fn skills_preview_closes_when_search_leaves_no_selection() {
        let (mut fixture, _home) = skills_fixture();
        surface_key(&mut fixture, KeyCode::Char('u'), KeyModifiers::CONTROL);
        let surface = fixture.state.command_surface.as_ref().unwrap();
        let selected = crate::surfaces::view(&fixture.state, surface, 80)
            .items
            .iter()
            .position(|item| item.id == "fixture-review")
            .unwrap();
        fixture.state.command_surface.as_mut().unwrap().selected = selected;
        draw_surface_fixture(&mut fixture, 80, 24);
        surface_key(&mut fixture, KeyCode::Char(' '), KeyModifiers::NONE);
        let preview = draw_surface_fixture(&mut fixture, 80, 24);
        assert!(
            preview.contains("Check the diff before reviewing."),
            "{preview}"
        );

        route_surface_event(&mut fixture, Event::Paste("zzzz".into()));
        let empty = draw_surface_fixture(&mut fixture, 80, 24);
        assert!(empty.contains("No skills match."), "{empty}");
        assert!(
            !empty.contains("Check the diff before reviewing."),
            "{empty}"
        );
        surface_key(&mut fixture, KeyCode::Esc, KeyModifiers::NONE);
        let list = draw_surface_fixture(&mut fixture, 80, 24);
        assert!(list.contains("Space to preview"), "{list}");
    }

    #[test]
    fn cost_and_status_open_tabs_of_one_surface() {
        let _home = crate::test_support::isolate_orca_home();
        let mut fixture = Fixture::new();
        for (command, tab) in [("/cost", 0), ("/status", 1)] {
            submit_slash(&mut fixture, command);
            let surface = fixture
                .state
                .command_surface
                .as_ref()
                .expect("usage and status surface");
            assert_eq!(surface.kind, SurfaceKind::UsageStatus);
            assert_eq!(surface.tab, tab);
        }
    }

    #[test]
    fn status_no_longer_writes_to_the_transcript() {
        let _home = crate::test_support::isolate_orca_home();
        let mut fixture = Fixture::new();
        fixture
            .state
            .push_message(crate::transcript_state::ChatMessage::User(
                "Previous message".into(),
            ));
        submit_slash(&mut fixture, "/status");
        assert_eq!(fixture.state.transcript.messages.len(), 1);
        assert!(draw_surface_fixture(&mut fixture, 120, 34).contains("Usage & status"));
    }

    fn usage_fixture() -> Fixture {
        let mut fixture = Fixture::new();
        fixture.state = crate::test_support::golden_state();
        fixture
            .state
            .update(TuiEvent::SurfaceProjectionSynced(Box::new(
                crate::surface_projection::SurfaceProjectionState {
                    cursor: crate::surface_projection::test_surface_cursor(1),
                    session_id: Some("session-1".into()),
                    title: "Release triage".into(),
                    usage_revision: 1,
                    usage: orca_core::cost_types::UsageTotals {
                        input_tokens: 100,
                        output_tokens: 50,
                        cache_tokens: 25,
                        estimated_cost_usd: 0.127475,
                        service: orca_core::cost_types::ServiceUsageTotals {
                            cost_usd: 0.002475,
                            deepseek_searches: 2,
                            deepseek_fetches: 1,
                            deepseek_ocr_pages: 1,
                        },
                    },
                    context_revision: 1,
                    context_used_tokens: 250,
                    context_limit_tokens: 1000,
                    workflow_tasks: vec![],
                    current_goal: None,
                    foreground_operation_id: None,
                    recoverable_operation_id: None,
                    goal_presentation: None,
                    session_presentation: None,
                    mcp_catalog: Default::default(),
                },
            )));
        fixture.state.cwd = "/work/demo-app".into();
        fixture.config.cwd = Some("/work/demo-app".into());
        fixture.config.execution_profile = orca_core::capability::ExecutionProfile::ReadOnly;
        fixture
    }

    #[test]
    fn top_bar_shows_the_pricing_window_cache_and_context() {
        use orca_runtime::pricing::rates;
        let mut fixture = usage_fixture();
        fixture.state.workspace_path = "/work/demo-app".into();
        fixture.state.workspace_git =
            Some(crate::workspace_status::GitIdentity::Branch("main".into()));
        fixture.state.status = AppStatus::Running;
        draw_surface_fixture(&mut fixture, 160, 40);
        console_key(&mut fixture, 't');
        for (now, pricing) in [
            (rates::off_peak_instant(), "Off-peak · half price"),
            (rates::peak_instant(), "Peak"),
        ] {
            fixture.state.console.as_mut().unwrap().clock = Some(now);
            let frame = draw_surface_fixture(&mut fixture, 160, 40);
            let line = frame.lines().next().unwrap();
            assert!(line.starts_with("demo-app · git:main"), "{line}");
            assert!(
                line.ends_with(&format!(
                    "Running · deepseek-flash · $0.13 · cache 25% · ctx 25% · {pricing}"
                )),
                "{line}"
            );
        }
    }

    #[test]
    fn top_bar_at_100_columns_keeps_status_and_pricing() {
        let mut fixture = usage_fixture();
        fixture.state.workspace_path = format!("/work/{}", "修复流程".repeat(12));
        fixture.state.workspace_git = Some(crate::workspace_status::GitIdentity::Detached(
            "a1b2c3d4".repeat(8),
        ));
        fixture.state.status = AppStatus::Running;
        draw_surface_fixture(&mut fixture, 160, 40);
        console_key(&mut fixture, 't');
        for (width, model, cache) in [(128, true, true), (117, true, false), (100, false, false)] {
            let frame = draw_surface_fixture(&mut fixture, width, 29);
            let line = frame.lines().next().unwrap();
            assert!(
                line.contains('…') && line.contains("git:@a1b2c3d4"),
                "{line}"
            );
            assert!(line.contains("Running") && line.contains("$0.13"), "{line}");
            assert!(line.ends_with("Off-peak · half price"), "{line}");
            assert!(!line.contains("ctx "), "{line}");
            assert_eq!(line.contains("deepseek-flash"), model, "{line}");
            assert_eq!(line.contains("cache 25%"), cache, "{line}");
        }
    }

    #[test]
    fn top_bar_omits_diff_stats_until_review_loads() {
        let mut fixture = Fixture::new();
        fixture.state.workspace_path = "/work/demo-app".into();
        fixture.state.workspace_git =
            Some(crate::workspace_status::GitIdentity::Branch("main".into()));
        draw_surface_fixture(&mut fixture, 160, 40);
        console_key(&mut fixture, 't');
        let frame = draw_surface_fixture(&mut fixture, 160, 40);
        let line = frame.lines().next().unwrap();
        assert_eq!(
            line.split("Idle").next().unwrap().trim_end(),
            "demo-app · git:main"
        );
    }

    #[test]
    fn usage_shows_cache_hit_rate_and_tool_fees() {
        let _home = crate::test_support::isolate_orca_home();
        let mut fixture = usage_fixture();
        submit_slash(&mut fixture, "/cost");
        let surface = fixture
            .state
            .command_surface
            .as_ref()
            .expect("usage surface");
        let view = crate::surfaces::view(&fixture.state, surface, 120);
        for (label, value) in [
            ("Cache hit rate", "25.0%"),
            ("Search", "2 searches · $0.0015"),
            ("Fetch", "1 fetch · $0.00075"),
            ("OCR", "1 page · $0.000225"),
        ] {
            assert_eq!(
                view.items
                    .iter()
                    .find(|item| item.title == label)
                    .unwrap()
                    .meta[0]
                    .text,
                value
            );
        }
    }

    #[test]
    fn usage_shows_token_spend_status_summary_and_the_filtered_ocr_fee() {
        let _home = crate::test_support::isolate_orca_home();
        let mut fixture = usage_fixture();
        submit_slash(&mut fixture, "/cost");
        let surface = fixture.state.command_surface.as_ref().unwrap();
        let view = crate::surfaces::view(&fixture.state, surface, 120);
        assert!(
            view.items
                .iter()
                .any(|item| item.title == "Token spend" && item.meta[0].text == "$0.13")
        );
        route_surface_event(&mut fixture, Event::Paste("OCR".into()));
        let frame = draw_surface_fixture(&mut fixture, 120, 34);
        assert!(frame.contains("OCR 1 page · $0.000225"), "{frame}");
        submit_slash(&mut fixture, "/status");
        let frame = draw_surface_fixture(&mut fixture, 120, 34);
        assert!(
            frame.contains("150 tokens · $0.13 cost · $0.002475 fees"),
            "{frame}"
        );
        let surface = fixture.state.command_surface.as_ref().unwrap();
        let view = crate::surfaces::view(&fixture.state, surface, 120);
        assert!(view.items.iter().any(
            |item| item.meta[0].text == "750 tokens left before compaction (compacts at 1,000)"
        ));
    }

    #[test]
    fn status_uses_the_singular_for_one_token() {
        let _home = crate::test_support::isolate_orca_home();
        let mut fixture = usage_fixture();
        fixture.state.update(TuiEvent::AcpMetricsUpdated(
            crate::protocol::AcpMetricsSnapshot {
                usage: orca_core::cost_types::UsageTotals {
                    input_tokens: 1,
                    ..Default::default()
                },
                context_used_tokens: 1,
                context_limit_tokens: 2,
            },
        ));
        submit_slash(&mut fixture, "/status");
        let frame = draw_surface_fixture(&mut fixture, 120, 34);
        assert!(frame.contains("1 token ·"), "{frame}");
        let surface = fixture.state.command_surface.as_ref().unwrap();
        let view = crate::surfaces::view(&fixture.state, surface, 120);
        assert!(
            view.items.iter().any(|item| {
                item.meta[0].text == "1 token left before compaction (compacts at 2)"
            })
        );
    }

    #[test]
    fn usage_hides_pricing_detail_when_search_has_no_matches() {
        let _home = crate::test_support::isolate_orca_home();
        for width in [120, 80] {
            let mut fixture = usage_fixture();
            submit_slash(&mut fixture, "/cost");
            draw_surface_fixture(&mut fixture, width, 34);
            if width == 80 {
                surface_key(&mut fixture, KeyCode::Char(' '), KeyModifiers::NONE);
            }
            let before = draw_surface_fixture(&mut fixture, width, 34);
            assert!(before.contains("DeepSeek pricing"), "{before}");

            for c in "zzzz".chars() {
                surface_key(&mut fixture, KeyCode::Char(c), KeyModifiers::NONE);
            }
            let empty = draw_surface_fixture(&mut fixture, width, 34);
            assert!(empty.contains("No values match."), "{empty}");
            assert!(!empty.contains("DeepSeek pricing"), "{empty}");
            assert!(
                !fixture
                    .state
                    .surface_geometry
                    .as_ref()
                    .unwrap()
                    .has_detail()
            );
        }
    }

    #[test]
    fn golden_usage_status_surface() {
        let _home = crate::test_support::isolate_orca_home();
        let mut fixture = usage_fixture();
        submit_slash(&mut fixture, "/cost");
        assert_surface_goldens(&mut fixture, "usage");
        route_surface_event(&mut fixture, Event::Paste("zzzz".into()));
        crate::test_support::assert_golden(
            "surface-usage-no-matches-120x34",
            &draw_surface_fixture(&mut fixture, 120, 34),
        );
        submit_slash(&mut fixture, "/status");
        let frame = draw_surface_fixture(&mut fixture, 120, 34);
        crate::test_support::assert_golden("surface-status-120x34", &frame);
    }

    #[test]
    fn golden_command_surface() {
        let mut fixture = surface_fixture(5);
        let mut state = crate::test_support::golden_state();
        state.command_surface = fixture.state.command_surface.take();
        state.push_message(crate::transcript_state::ChatMessage::User(
            "Find a saved session".into(),
        ));
        fixture.state = state;
        for width in [80, 120, 160] {
            for height in [24, 34] {
                let frame = draw_surface_fixture(&mut fixture, width, height);
                crate::test_support::assert_golden(
                    &format!("command-surface-{width}x{height}"),
                    &frame,
                );
            }
        }
    }

    #[test]
    fn running_slash_menu_owns_escape_after_a_console_column_click() {
        use crate::console::{ConsoleFocus, DetailsTab};

        for task_id in [None, Some("child".into())] {
            let mut fixture = Fixture::new();
            fixture.state.update(TuiEvent::ChildFocusChanged {
                task_id: task_id.clone(),
            });
            fixture.state.enter_running();
            draw_surface_fixture(&mut fixture, 160, 40);
            console_key(&mut fixture, 't');
            for ch in "/sta".chars() {
                surface_key(&mut fixture, KeyCode::Char(ch), KeyModifiers::NONE);
            }
            let frame = draw_surface_fixture(&mut fixture, 160, 40);
            assert!(frame.contains("Show session status"), "{frame}");
            let details = fixture
                .state
                .console
                .as_ref()
                .unwrap()
                .details_area
                .unwrap();
            route_surface_event(&mut fixture, mouse_down(details.x, details.y + 1));
            let console = fixture.state.console.as_ref().unwrap();
            assert_eq!(console.focus, ConsoleFocus::Details);
            assert_eq!(console.details_tab, DetailsTab::Review);
            assert!(fixture.state.slash_menu.is_some());

            surface_key(&mut fixture, KeyCode::Esc, KeyModifiers::NONE);

            assert!(fixture.state.slash_menu.is_none());
            let console = fixture.state.console.as_ref().unwrap();
            assert_eq!(console.focus, ConsoleFocus::Details);
            assert_eq!(console.details_tab, DetailsTab::Review);
            assert_eq!(
                crate::composer_textarea::textarea_text(&fixture.textarea),
                "/sta"
            );
            assert_eq!(
                fixture.state.conversation_target().task_id(),
                task_id.as_deref()
            );
            assert_eq!(fixture.state.status, AppStatus::Running);
            assert!(fixture.action_rx.is_empty());
        }
    }

    #[test]
    fn running_slash_commands_keep_their_routes_with_console_keys() {
        use crate::console::{ConsoleFocus, DetailsTab};

        for task_id in [None, Some("child".to_string())] {
            for highlighted in [true, false] {
                let mut fixture = Fixture::new();
                fixture.state.update(TuiEvent::ChildFocusChanged {
                    task_id: task_id.clone(),
                });
                fixture.state.enter_running();
                draw_surface_fixture(&mut fixture, 160, 40);

                let status = if highlighted { "/sta" } else { "/status " };
                for ch in status.chars() {
                    surface_key(&mut fixture, KeyCode::Char(ch), KeyModifiers::NONE);
                }
                for open in [true, false, true] {
                    console_key(&mut fixture, 't');
                    assert_eq!(fixture.state.console.is_some(), open);
                    assert_eq!(fixture.state.slash_menu.is_some(), highlighted);
                    assert_eq!(
                        crate::composer_textarea::textarea_text(&fixture.textarea),
                        status
                    );
                }
                console_key(&mut fixture, 'o');
                assert!(fixture.state.console.is_some());
                assert_eq!(fixture.state.slash_menu.is_some(), highlighted);
                assert_eq!(
                    crate::composer_textarea::textarea_text(&fixture.textarea),
                    status
                );
                surface_key(&mut fixture, KeyCode::Enter, KeyModifiers::NONE);

                for open in [false, true, false] {
                    console_key(&mut fixture, 'o');
                    assert_eq!(fixture.state.console.is_some(), open);
                    assert_eq!(
                        fixture.state.command_surface.as_ref().unwrap().kind,
                        SurfaceKind::UsageStatus
                    );
                    assert!(draw_surface_fixture(&mut fixture, 160, 40).contains("Usage & status"));
                }
                surface_key(&mut fixture, KeyCode::Esc, KeyModifiers::NONE);
                console_key(&mut fixture, 't');
                let cost = if highlighted { "/cos" } else { "/cost " };
                for ch in cost.chars() {
                    surface_key(&mut fixture, KeyCode::Char(ch), KeyModifiers::NONE);
                }
                assert_eq!(fixture.state.slash_menu.is_some(), highlighted);
                surface_key(&mut fixture, KeyCode::Enter, KeyModifiers::NONE);
                let console = fixture.state.console.as_ref().unwrap();
                assert_eq!(console.focus, ConsoleFocus::Details);
                assert_eq!(console.details_tab, DetailsTab::Usage);
                assert!(fixture.state.command_surface.is_none());
                assert_eq!(
                    fixture.state.conversation_target().task_id(),
                    task_id.as_deref()
                );
                assert_eq!(fixture.state.status, AppStatus::Running);
                assert!(fixture.action_rx.is_empty());
            }
        }
    }
}
