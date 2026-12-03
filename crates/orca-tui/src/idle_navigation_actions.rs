use crossbeam_channel as mpsc;

use crossterm::event::Event;
use ratatui_textarea::{Input, TextArea};

use crate::composer_textarea::{NOTHING_TO_BACKTRACK_HINT, composer_input};
use crate::protocol::UserAction;
use crate::shortcuts::IdleShortcut;
use crate::types::AppState;

pub(crate) fn handle_idle_navigation_shortcut(
    shortcut: IdleShortcut,
    ev: &Event,
    state: &mut AppState,
    textarea: &mut TextArea,
    action_tx: &mpsc::Sender<UserAction>,
) {
    match shortcut {
        IdleShortcut::ScrollUp => {
            if textarea.lines().len() > 1 {
                composer_input(textarea, Input::from(ev.clone()));
            } else {
                state.scroll_up(1);
            }
        }
        IdleShortcut::ScrollDown => {
            if textarea.lines().len() > 1 {
                composer_input(textarea, Input::from(ev.clone()));
            } else {
                state.scroll_down(1);
            }
        }
        IdleShortcut::PageUp => {
            let page = state.viewport.visible_height.saturating_sub(2);
            state.scroll_up(page);
        }
        IdleShortcut::PageDown => {
            let page = state.viewport.visible_height.saturating_sub(2);
            state.scroll_down(page);
        }
        IdleShortcut::HalfPageUp => {
            let page = state.viewport.visible_height / 2;
            state.scroll_up(page);
        }
        IdleShortcut::HalfPageDown => {
            let page = state.viewport.visible_height / 2;
            state.scroll_down(page);
        }
        IdleShortcut::Backtrack => {
            // A displayed prompt can still be ineligible, so the runtime can
            // also return an empty result.
            let has_prompt =
                state.transcript.messages.iter().any(|message| {
                    matches!(message, crate::transcript_state::ChatMessage::User(_))
                });
            if has_prompt {
                let _ = action_tx.send(UserAction::Backtrack);
            } else {
                textarea.set_placeholder_text(NOTHING_TO_BACKTRACK_HINT);
            }
        }
        IdleShortcut::ExpandToolOutput => {
            if state.toggle_latest_expandable() {
                state.scroll_to_bottom();
            }
        }
        IdleShortcut::ExpandAll => {
            if state.toggle_all_expandable() {
                state.scroll_to_bottom();
            }
        }
        IdleShortcut::Submit
        | IdleShortcut::Newline
        | IdleShortcut::EditLatestQueued
        | IdleShortcut::HistoryPrevious
        | IdleShortcut::HistoryNext => {}
    }
}
