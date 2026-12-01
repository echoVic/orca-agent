use std::sync::{Arc, Mutex};

use crossbeam_channel::Sender;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use orca_core::config::RunConfig;
use ratatui::layout::Position;
use unicode_segmentation::UnicodeSegmentation;

use super::preview;
use super::threads::{ConsoleEntry, ThreadRow, thread_rows};
use super::{ConsoleFocus, ConsoleLayout, DetailsTab};
use crate::agent_workspace::AgentWorkspaceRow;
use crate::protocol::UserAction;
use crate::types::{AppState, AppStatus, PanelMode};

pub(crate) fn side_has_focus(state: &AppState) -> bool {
    state.console_layout() != ConsoleLayout::Off
        && state
            .console
            .as_ref()
            .is_some_and(|console| console.focus != ConsoleFocus::Center)
}

pub(crate) fn escape_column(state: &mut AppState) -> bool {
    if !side_has_focus(state) {
        return false;
    }
    let console = state.console.as_mut().unwrap();
    match console.focus {
        ConsoleFocus::Threads if !console.threads.query.is_empty() => {
            set_threads_query(state, String::new())
        }
        ConsoleFocus::Details if !console.details_search.is_empty() => {
            console.details_search.clear()
        }
        _ => console.focus = ConsoleFocus::Center,
    }
    preview::sync_preview(state);
    true
}

pub(crate) fn focus_usage(state: &mut AppState) {
    let console = state.console.as_mut().expect("console is open");
    console.focus = ConsoleFocus::Details;
    console.details_tab = DetailsTab::Usage;
    preview::sync_preview(state);
}

pub(crate) fn set_threads_query(state: &mut AppState, query: String) {
    let threads = &mut state.console.as_mut().unwrap().threads;
    threads.query_cursor = query.len();
    threads.query = query;
    threads.selected = 0;
    threads.scroll = 0;
    threads.load_catalog(&state.workspace_path);
    preview::sync_preview(state);
}

pub(crate) fn handle_console_key(
    state: &mut AppState,
    key: KeyEvent,
    config: &mut RunConfig,
    shared_config: &Arc<Mutex<RunConfig>>,
    action_tx: &Sender<UserAction>,
) -> bool {
    if state.console_layout() == ConsoleLayout::Off {
        return false;
    }
    if matches!(key.code, KeyCode::PageUp | KeyCode::PageDown)
        && key.modifiers.is_empty()
        && preview::scroll_page(state, key.code == KeyCode::PageUp)
    {
        return true;
    }
    let mut console = state.console.take().unwrap();
    if key.code == KeyCode::Tab && key.modifiers.is_empty() {
        if console.focus == ConsoleFocus::Center
            && (state.panel_mode == PanelMode::Agents
                || state.slash_menu.is_some()
                || state.mention.phase.is_some()
                || !state.mention.candidates.is_empty())
        {
            state.console = Some(console);
            return false;
        }
        console.focus = match console.focus {
            ConsoleFocus::Threads => ConsoleFocus::Center,
            ConsoleFocus::Center => ConsoleFocus::Details,
            ConsoleFocus::Details => ConsoleFocus::Threads,
        };
        state.console = Some(console);
        preview::sync_preview(state);
        return true;
    }
    if console.focus != ConsoleFocus::Threads {
        let consumed = console.focus == ConsoleFocus::Details;
        if consumed && key.modifiers.is_empty() {
            let index = console.details_tab as usize;
            console.details_tab = match key.code {
                KeyCode::Left => DetailsTab::ALL[index.saturating_sub(1)],
                KeyCode::Right => DetailsTab::ALL[(index + 1).min(DetailsTab::ALL.len() - 1)],
                _ => console.details_tab,
            };
        }
        state.console = Some(console);
        return consumed;
    }

    let threads = &mut console.threads;
    let rows = thread_rows(state, threads);
    let selected = threads.selected.min(rows.len() - 1);
    let page = threads.page_height as isize / 2;
    let plain = key.modifiers.is_empty();
    let ctrl = key.modifiers == KeyModifiers::CONTROL;
    let step = match key.code {
        KeyCode::Up if plain => Some(-1),
        KeyCode::Down if plain => Some(1),
        KeyCode::Char('p') if ctrl => Some(-1),
        KeyCode::Char('n') if ctrl => Some(1),
        KeyCode::PageUp if plain => Some(-page.max(1)),
        KeyCode::PageDown if plain => Some(page.max(1)),
        KeyCode::Home if plain => Some(isize::MIN),
        KeyCode::End if plain => Some(isize::MAX),
        _ => None,
    };
    let mut query = None;
    let mut entry = None;
    let mut agent = None;
    let mut new_thread = false;
    let mut resume = false;
    let mut fetch = false;
    if let Some(step) = step {
        let next = selected.saturating_add_signed(step).min(rows.len() - 1);
        let catalog_end = rows
            .iter()
            .rposition(|row| !matches!(row, ThreadRow::Entry(_)))
            .unwrap_or(0);
        fetch = step > 0 && next <= catalog_end && next.saturating_add(3) >= catalog_end;
        threads.selected = next;
        threads.reveal_selection = true;
    } else if let Some(row) = rows.get(selected) {
        match key.code {
            KeyCode::Enter | KeyCode::Left | KeyCode::Right if plain => match row {
                ThreadRow::Project {
                    key: project,
                    expanded,
                    current,
                    ..
                } if threads.query.is_empty() => {
                    let project = project.as_ref().clone();
                    let expand = match key.code {
                        KeyCode::Right => true,
                        KeyCode::Left => false,
                        _ => !expanded,
                    };
                    if *current {
                        if expand {
                            threads.collapsed.remove(&project);
                        } else {
                            threads.collapsed.insert(project);
                        }
                    } else if expand {
                        threads.expanded.insert(project);
                    } else {
                        threads.expanded.remove(&project);
                    }
                }
                ThreadRow::NewThread if key.code == KeyCode::Enter => new_thread = true,
                ThreadRow::Current | ThreadRow::Session { current: true, .. }
                    if key.code == KeyCode::Enter =>
                {
                    console.focus = ConsoleFocus::Center;
                }
                ThreadRow::Agent {
                    task: AgentWorkspaceRow::Subagent { task, .. },
                } if key.code == KeyCode::Enter => {
                    agent = Some(task.id.clone());
                    console.focus = ConsoleFocus::Center;
                }
                ThreadRow::Session { current: false, .. } | ThreadRow::SavedChild { .. }
                    if key.code == KeyCode::Enter =>
                {
                    resume = true
                }
                ThreadRow::Entry(next) if key.code == KeyCode::Enter => entry = Some(*next),
                _ if key.code == KeyCode::Left => {
                    threads.query_cursor = previous_boundary(&threads.query, threads.query_cursor);
                }
                _ if key.code == KeyCode::Right => {
                    threads.query_cursor += threads.query[threads.query_cursor..]
                        .graphemes(true)
                        .next()
                        .map_or(0, str::len);
                }
                _ => {}
            },
            KeyCode::Char('u') if ctrl => query = Some((String::new(), 0)),
            KeyCode::Backspace if plain => {
                let mut text = threads.query.clone();
                let cursor = previous_boundary(&text, threads.query_cursor);
                if cursor != threads.query_cursor {
                    text.drain(cursor..threads.query_cursor);
                    query = Some((text, cursor));
                }
            }
            KeyCode::Char(character)
                if !character.is_control()
                    && key.modifiers.difference(KeyModifiers::SHIFT).is_empty() =>
            {
                let mut text = threads.query.clone();
                text.insert(threads.query_cursor, character);
                query = Some((text, threads.query_cursor + character.len_utf8()));
            }
            _ => {}
        }
    }
    if fetch
        && let Some(catalog) = threads.catalog.as_mut()
        && let Err(error) = catalog.load_more()
    {
        threads.notice = Some(format!("Could not load more conversations: {error}"));
    }
    state.console = Some(console);
    if let Some((text, cursor)) = query {
        set_threads_query(state, text);
        state.console.as_mut().unwrap().threads.query_cursor = cursor;
    }
    preview::sync_preview(state);
    if resume {
        preview::resume_selected(state, action_tx);
    }
    if new_thread {
        if state.status == AppStatus::Idle {
            state.console.as_mut().unwrap().focus = ConsoleFocus::Center;
            state.enter_running();
            let _ = action_tx.send(UserAction::NewSession);
        } else {
            state.push_action_receipt("Finish or stop the current turn first.");
        }
    }
    if let Some(agent) = agent {
        crate::agent_workspace_actions::open_agent_task(state, action_tx, &agent);
    }
    if let Some(entry) = entry {
        let console = state.console.as_mut().unwrap();
        console.focus = ConsoleFocus::Center;
        let command = match entry {
            ConsoleEntry::GoalsWorkflows => "/goal",
            ConsoleEntry::Skills => "/skills",
            ConsoleEntry::Mcp => "/mcp",
            ConsoleEntry::Settings => "/model",
            ConsoleEntry::Usage => {
                focus_usage(state);
                return true;
            }
        };
        crate::slash_command_actions::handle_slash_command(
            command,
            config,
            shared_config,
            state,
            action_tx,
        );
    }
    true
}

fn previous_boundary(text: &str, cursor: usize) -> usize {
    text[..cursor]
        .grapheme_indices(true)
        .next_back()
        .map_or(0, |(index, _)| index)
}

pub(crate) fn handle_column_click(state: &mut AppState, mouse: MouseEvent) -> bool {
    if state.console_layout() == ConsoleLayout::Off
        || state.blocking_layer().is_some()
        || mouse.kind != MouseEventKind::Down(MouseButton::Left)
    {
        return false;
    }
    let position = Position::new(mouse.column, mouse.row);
    let console = state.console.as_mut().unwrap();
    if console
        .threads_area
        .is_some_and(|area| area.contains(position))
    {
        console.focus = ConsoleFocus::Threads;
        if let Some((_, index)) = console
            .threads
            .hits
            .iter()
            .find(|(area, _)| area.contains(position))
        {
            console.threads.selected = *index;
        }
        preview::sync_preview(state);
        return true;
    }
    if let Some(area) = console.details_area.filter(|area| area.contains(position)) {
        console.focus = ConsoleFocus::Details;
        if position.y == area.y {
            let mut start = area.x;
            for (tab, label) in DetailsTab::ALL.into_iter().zip(DetailsTab::LABELS) {
                let end = start + label.len() as u16;
                if (start..end).contains(&position.x) {
                    console.details_tab = tab;
                    break;
                }
                start = end + 2;
            }
        }
        preview::sync_preview(state);
        return true;
    }
    if state
        .viewport
        .stack_area
        .is_some_and(|area| area.contains(position))
    {
        console.focus = ConsoleFocus::Center;
        preview::sync_preview(state);
    }
    false
}

pub(crate) fn scroll_column(state: &mut AppState, position: Position, lines: i32) -> bool {
    if state.console_layout() == ConsoleLayout::Off || state.blocking_layer().is_some() {
        return false;
    }
    let console = state.console.as_ref().unwrap();
    if !console
        .threads_area
        .is_some_and(|area| area.contains(position))
    {
        return false;
    }
    let last = thread_rows(state, &console.threads).len().saturating_sub(1);
    let threads = &mut state.console.as_mut().unwrap().threads;
    threads.scroll = threads
        .scroll
        .max(1)
        .saturating_add_signed((lines / 3) as isize)
        .clamp(1, last.max(1));
    true
}
