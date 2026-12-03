use crossbeam_channel as mpsc;
use std::sync::{Arc, Mutex};

use crossterm::event::{Event, KeyCode, KeyEvent};
use ratatui_textarea::{Input, TextArea};

use orca_core::config::RunConfig;

use crate::commands;
use crate::composer_textarea::{
    composer_input, make_textarea, make_textarea_with_text, textarea_text,
};
use crate::protocol::UserAction;
use crate::slash_command_actions::{SlashOutcome, handle_conversation_stop, handle_slash_command};
use crate::theme::Theme;
use crate::types::{AppState, SlashMenu, SlashMenuItem};
use crate::vim::VimState;

pub(crate) fn update_slash_menu(textarea: &TextArea, state: &mut AppState, config: &RunConfig) {
    let text = textarea_text(textarea);
    if textarea.lines().len() == 1 && text.starts_with('/') {
        let filter = &text;
        let cwd = config
            .cwd
            .as_deref()
            .map(std::path::Path::to_path_buf)
            .unwrap_or_else(|| std::env::current_dir().unwrap_or_default());
        let stop = commands::stop_available(state).then_some(commands::STOP_COMMAND);
        let mut items: Vec<SlashMenuItem> =
            commands::available_commands(&cwd, &state.composer_mcp_catalog().prompts)
                .into_iter()
                .chain(stop.map(|(cmd, desc)| (cmd.to_owned(), desc.to_owned())))
                .filter(|(cmd, _)| cmd.starts_with(filter))
                .map(|(cmd, desc)| SlashMenuItem {
                    command: cmd,
                    description: desc,
                })
                .collect();
        if items.is_empty() {
            state.slash_menu = None;
        } else {
            const GROUPS: [&str; 5] = ["Session", "Model", "Tools", "Tasks", "Info"];
            let exact_group = items
                .iter()
                .find(|item| item.command == *filter)
                .map(|item| commands::command_group(&item.command));
            // A stable sort keeps the catalog order within each group.
            items.sort_by_key(|item| {
                let group = commands::command_group(&item.command);
                (
                    item.command != *filter,
                    Some(group) != exact_group,
                    GROUPS.iter().position(|name| *name == group),
                )
            });
            let selected = state
                .slash_menu
                .as_ref()
                .filter(|_| state.slash_menu_filter == *filter)
                .and_then(|menu| menu.items.get(menu.selected))
                .and_then(|previous| {
                    items
                        .iter()
                        .position(|item| item.command == previous.command)
                })
                .unwrap_or(0);
            state.slash_menu_filter = text;
            state.slash_menu = Some(SlashMenu { items, selected });
        }
    } else {
        state.slash_menu = None;
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn handle_slash_menu_key(
    ev: &Event,
    key: &KeyEvent,
    state: &mut AppState,
    config: &mut RunConfig,
    shared_config: &Arc<Mutex<RunConfig>>,
    action_tx: &mpsc::Sender<UserAction>,
    textarea: &mut TextArea,
    vim_state: &VimState,
    theme: &Theme,
) -> bool {
    match edit_slash_menu(ev, key, state, config, textarea, vim_state, theme) {
        SlashMenuKey::Unhandled => false,
        SlashMenuKey::Handled => true,
        SlashMenuKey::Submit(command) => {
            select_slash_menu_command(
                command,
                state,
                config,
                shared_config,
                action_tx,
                textarea,
                vim_state,
                theme,
            );
            true
        }
    }
}

pub(crate) enum SlashMenuKey {
    Unhandled,
    Handled,
    Submit(String),
}

pub(crate) fn edit_slash_menu(
    ev: &Event,
    key: &KeyEvent,
    state: &mut AppState,
    config: &RunConfig,
    textarea: &mut TextArea,
    vim_state: &VimState,
    theme: &Theme,
) -> SlashMenuKey {
    let menu = match &mut state.slash_menu {
        Some(m) => m,
        None => return SlashMenuKey::Unhandled,
    };

    match key.code {
        KeyCode::Up => {
            menu.selected = menu.selected.saturating_sub(1);
            SlashMenuKey::Handled
        }
        KeyCode::Down => {
            if menu.selected + 1 < menu.items.len() {
                menu.selected += 1;
            }
            SlashMenuKey::Handled
        }
        KeyCode::Tab | KeyCode::Enter => {
            let selected_cmd = menu.items[menu.selected].command.clone();
            let takes_arguments =
                command_takes_arguments(&selected_cmd, &state.composer_mcp_catalog().prompts);
            let completion = if selected_cmd == "/workflow:<name>" {
                Some("/workflow:".to_string())
            } else if takes_arguments || key.code == KeyCode::Tab {
                Some(format!("{selected_cmd} "))
            } else {
                None
            };
            if let Some(completion) = completion {
                *textarea = make_textarea_with_text(&completion, vim_state, theme);
                state.slash_menu = None;
                return SlashMenuKey::Handled;
            }
            SlashMenuKey::Submit(selected_cmd)
        }
        KeyCode::Esc => {
            state.slash_menu = None;
            SlashMenuKey::Handled
        }
        _ => {
            composer_input(textarea, Input::from(ev.clone()));
            update_slash_menu(textarea, state, config);
            SlashMenuKey::Handled
        }
    }
}

fn command_takes_arguments(
    command: &str,
    prompts: &[crate::surface_projection::McpPromptView],
) -> bool {
    matches!(command, "/remember" | "/rename")
        || command.starts_with("/workflow:")
        || command.strip_prefix('/').is_some_and(|word| {
            commands::find_mcp_prompt(prompts, word)
                .is_some_and(|prompt| !prompt.arguments.is_empty())
        })
}

#[allow(clippy::too_many_arguments)]
fn select_slash_menu_command(
    selected_cmd: String,
    state: &mut AppState,
    config: &mut RunConfig,
    shared_config: &Arc<Mutex<RunConfig>>,
    action_tx: &mpsc::Sender<UserAction>,
    textarea: &mut TextArea,
    vim_state: &VimState,
    theme: &Theme,
) {
    *textarea = make_textarea_with_text(&selected_cmd, vim_state, theme);
    state.slash_menu = None;
    let target = state.submission_target(false);
    match handle_conversation_stop(&selected_cmd, &target, state, action_tx)
        .or_else(|| handle_slash_command(&selected_cmd, config, shared_config, state, action_tx))
    {
        Some(SlashOutcome::Continue) => *textarea = make_textarea(vim_state, theme),
        Some(SlashOutcome::Prefill(value)) => {
            *textarea = make_textarea_with_text(&value, vim_state, theme)
        }
        None => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::{KeyEvent, KeyModifiers};
    use orca_core::config::ThemeName;

    use crate::surface_projection::{McpCatalogView, McpPromptView};

    fn prompt(name: &str, description: Option<&str>, arguments: &[(&str, bool)]) -> McpPromptView {
        McpPromptView {
            server: "github".to_string(),
            name: name.to_string(),
            description: description.map(str::to_string),
            arguments: arguments
                .iter()
                .map(|(name, required)| ((*name).to_string(), *required))
                .collect(),
        }
    }

    /// A conversation whose `github` MCP server offers `prompts`.
    fn menu_state(
        prompts: Vec<McpPromptView>,
    ) -> (AppState, RunConfig, mpsc::Receiver<UserAction>) {
        let (action_tx, action_rx) = mpsc::unbounded();
        let mut state = AppState::new(
            action_tx,
            "test".to_string(),
            "mock".to_string(),
            "/tmp".to_string(),
        );
        state.mcp_catalog = McpCatalogView {
            prompts,
            ..Default::default()
        };
        let mut config = crate::test_support::test_run_config();
        config.cwd = Some(std::env::temp_dir());
        (state, config, action_rx)
    }

    #[test]
    fn prompt_commands_appear_in_the_slash_menu() {
        let (mut state, config, _action_rx) = menu_state(vec![
            prompt(
                "review_pr",
                Some("Review a pull request"),
                &[("pr", true), ("branch", false)],
            ),
            prompt("summarize", Some("Summarize\n  the   repository "), &[]),
            prompt("triage", None, &[("issue", true)]),
            // It cannot be typed as one word, so it is not offered.
            prompt("two words", Some("Not offered"), &[]),
        ]);
        let theme = Theme::named(ThemeName::Dark);
        let vim = VimState::new(false);

        update_slash_menu(
            &make_textarea_with_text("/mcp", &vim, &theme),
            &mut state,
            &config,
        );

        let menu = state.slash_menu.as_ref().expect("slash menu");
        let items = menu
            .items
            .iter()
            .map(|item| (item.command.as_str(), item.description.as_str()))
            .filter(|(command, _)| *command == "/mcp" || command.starts_with("/mcp__"))
            .collect::<Vec<_>>();
        assert_eq!(
            items,
            [
                ("/mcp", "Manage MCP servers"),
                (
                    "/mcp__github__review_pr",
                    "Review a pull request <pr> [branch]"
                ),
                ("/mcp__github__summarize", "Summarize the repository"),
                ("/mcp__github__triage", "Run MCP prompt <issue>"),
            ]
        );
    }

    #[test]
    fn choosing_a_prompt_that_takes_arguments_leaves_room_for_them() {
        let (mut state, mut config, action_rx) = menu_state(vec![
            prompt("review_pr", None, &[("pr", true)]),
            prompt("status", None, &[]),
        ]);
        let shared = Arc::new(Mutex::new(config.clone()));
        let action_tx = state.event_tx.clone();
        let theme = Theme::named(ThemeName::Dark);
        let vim = VimState::new(false);

        for (typed, key, expected) in [
            (
                "/mcp__github__rev",
                KeyCode::Enter,
                "/mcp__github__review_pr ",
            ),
            (
                "/mcp__github__rev",
                KeyCode::Tab,
                "/mcp__github__review_pr ",
            ),
        ] {
            let mut textarea = make_textarea_with_text(typed, &vim, &theme);
            update_slash_menu(&textarea, &mut state, &config);
            let key = KeyEvent::new(key, KeyModifiers::NONE);

            assert!(handle_slash_menu_key(
                &Event::Key(key),
                &key,
                &mut state,
                &mut config,
                &shared,
                &action_tx,
                &mut textarea,
                &vim,
                &theme,
            ));

            assert_eq!(textarea_text(&textarea), expected);
            assert!(state.slash_menu.is_none());
            assert!(action_rx.try_recv().is_err());
        }

        // A prompt without arguments runs at once.
        let mut textarea = make_textarea_with_text("/mcp__github__sta", &vim, &theme);
        update_slash_menu(&textarea, &mut state, &config);
        let enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);
        handle_slash_menu_key(
            &Event::Key(enter),
            &enter,
            &mut state,
            &mut config,
            &shared,
            &action_tx,
            &mut textarea,
            &vim,
            &theme,
        );
        assert!(matches!(
            action_rx.try_recv(),
            Ok(UserAction::RunMcpPrompt { server, prompt, arguments, .. })
                if server == "github" && prompt == "status" && arguments.is_empty()
        ));
    }

    fn choose_slash_completion(
        typed: &str,
        key: KeyCode,
    ) -> (AppState, String, mpsc::Receiver<UserAction>) {
        let (mut state, mut config, actions) = menu_state(vec![]);
        let shared = Arc::new(Mutex::new(config.clone()));
        let action_tx = state.event_tx.clone();
        let theme = Theme::named(ThemeName::Dark);
        let vim = VimState::new(false);
        let mut textarea = make_textarea_with_text(typed, &vim, &theme);
        update_slash_menu(&textarea, &mut state, &config);
        let key = KeyEvent::new(key, KeyModifiers::NONE);
        assert!(handle_slash_menu_key(
            &Event::Key(key),
            &key,
            &mut state,
            &mut config,
            &shared,
            &action_tx,
            &mut textarea,
            &vim,
            &theme
        ));
        (state, textarea_text(&textarea), actions)
    }

    #[test]
    fn typing_an_exact_command_name_selects_it() {
        let (state, _, actions) = choose_slash_completion("/mode", KeyCode::Enter);
        assert_eq!(
            state.command_surface.as_ref().unwrap().kind,
            crate::command_surface::SurfaceKind::ModelMode
        );
        assert_eq!(state.command_surface.unwrap().form.unwrap().focus, 2);
        assert!(actions.try_recv().is_err());
    }

    #[test]
    fn a_placeholder_command_prefills_instead_of_running() {
        let (state, draft, actions) = choose_slash_completion("/workflow:<name>", KeyCode::Enter);
        assert_eq!(draft, "/workflow:");
        assert!(state.slash_menu.is_none());
        assert!(actions.try_recv().is_err());
    }

    #[test]
    fn goal_workflows_surface_opens_from_the_command_list() {
        let (state, _, actions) = choose_slash_completion("/goal", KeyCode::Enter);
        assert!(state.slash_menu.is_none());
        let surface = state
            .command_surface
            .as_ref()
            .expect("Goals & workflows surface");
        assert_eq!(
            surface.kind,
            crate::command_surface::SurfaceKind::GoalsWorkflows
        );
        assert_eq!(surface.tab, 0);
        assert!(actions.try_recv().is_err());
    }

    #[test]
    fn bare_side_runs_when_enter_is_pressed() {
        let (state, _, actions) = choose_slash_completion("/side", KeyCode::Enter);
        assert!(state.slash_menu.is_none());
        assert!(matches!(
            actions.try_recv(),
            Ok(UserAction::StartSideConversation { prompt: None })
        ));
    }

    #[test]
    fn remember_prefills_when_it_needs_an_argument() {
        let (state, draft, actions) = choose_slash_completion("/remember", KeyCode::Enter);
        assert!(state.slash_menu.is_none());
        assert_eq!(draft, "/remember ");
        assert!(actions.try_recv().is_err());
    }

    #[test]
    fn slash_tab_completes_a_command_without_running_it() {
        let (state, draft, actions) = choose_slash_completion("/ne", KeyCode::Tab);
        assert_eq!(draft, "/new ");
        assert_eq!(state.status, crate::types::AppStatus::Idle);
        assert!(actions.try_recv().is_err());
    }

    #[test]
    fn slash_selection_resets_when_the_filter_changes() {
        let (mut state, config, _) = menu_state(vec![]);
        let theme = Theme::named(ThemeName::Dark);
        let vim = VimState::new(false);
        let partial = make_textarea_with_text("/mo", &vim, &theme);
        update_slash_menu(&partial, &mut state, &config);
        state.slash_menu.as_mut().unwrap().selected = 1;
        update_slash_menu(&partial, &mut state, &config);
        assert_eq!(state.slash_menu.as_ref().unwrap().selected, 1);
        let narrower = make_textarea_with_text("/mod", &vim, &theme);
        update_slash_menu(&narrower, &mut state, &config);
        assert_eq!(state.slash_menu.as_ref().unwrap().selected, 0);
    }
}
