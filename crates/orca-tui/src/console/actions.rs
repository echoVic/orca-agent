use std::sync::{Arc, Mutex};

use crossbeam_channel::Sender;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use orca_core::config::RunConfig;
use ratatui::layout::Position;
use unicode_segmentation::UnicodeSegmentation;

use super::threads::{ConsoleEntry, ThreadRow, thread_rows};
use super::{ConsoleFocus, ConsoleLayout, DetailsTab};
use super::{catalog_loading, preview, review};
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
    if review::escape(state) {
        return true;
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
    threads.selection_moved = false;
    threads.selected_id = None;
    threads.scroll = 0;
    catalog_loading::request(state, false);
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
        let previous = console.details_tab;
        if consumed && key.modifiers.is_empty() {
            let index = console.details_tab as usize;
            console.details_tab = match key.code {
                KeyCode::Left => DetailsTab::ALL[index.saturating_sub(1)],
                KeyCode::Right => DetailsTab::ALL[(index + 1).min(DetailsTab::ALL.len() - 1)],
                _ => console.details_tab,
            };
        }
        let review = consumed && console.details_tab == DetailsTab::Review;
        let changed = console.details_tab != previous;
        state.console = Some(console);
        if review && changed {
            review::refresh(state);
        } else if review {
            review::handle_key(state, key);
        } else if consumed && key.modifiers.is_empty() {
            let console = state.console.as_mut().unwrap();
            let scroll = if console.details_tab == DetailsTab::Plan {
                &mut console.plan_scroll
            } else {
                &mut console.usage_scroll
            };
            match key.code {
                KeyCode::Up => scroll.scroll(-1),
                KeyCode::Down => scroll.scroll(1),
                KeyCode::PageUp => scroll.page(true),
                KeyCode::PageDown => scroll.page(false),
                _ => {}
            }
        }
        return consumed;
    }

    let key = crate::composer_input_actions::normalize_windows_altgr_key(key);
    let threads = &mut console.threads;
    if key.code == KeyCode::Enter && catalog_loading::search_pending(threads) {
        state.console = Some(console);
        return true;
    }
    let rows = thread_rows(state, threads);
    let selected = threads.selected_index(&rows);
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
    if ctrl && key.code == KeyCode::Char(super::threads::SHORTCUTS[0].0) {
        state.console = Some(console);
        catalog_loading::refresh(state);
        return true;
    }
    let mut query = None;
    let mut entry = None;
    let mut agent = None;
    let mut new_thread = false;
    let mut resume = false;
    let mut fetch = false;
    if let Some(step) = step {
        let next = selected.map_or(0, |index| {
            index.saturating_add_signed(step).min(rows.len() - 1)
        });
        fetch = near_catalog_end(&rows, selected.unwrap_or(next), next);
        let id = rows[next].identity();
        threads.selection_moved = true;
        threads.selected = next;
        threads.selected_id = Some(id);
        threads.reveal_selection = true;
    } else {
        let row = selected.and_then(|index| rows.get(index));
        match key.code {
            KeyCode::Enter | KeyCode::Left | KeyCode::Right if plain => match row {
                Some(ThreadRow::Project {
                    key: project,
                    expanded,
                    current,
                    ..
                }) if threads.query.is_empty() => {
                    let project = project.as_ref().clone();
                    let expand = match key.code {
                        KeyCode::Right => true,
                        KeyCode::Left => false,
                        _ => !expanded,
                    };
                    if *current {
                        threads.current_project_collapsed = !expand;
                    } else if expand {
                        threads.expanded.insert(project);
                    } else {
                        threads.expanded.remove(&project);
                    }
                }
                Some(ThreadRow::NewThread)
                    if key.code == KeyCode::Enter && threads.selection_moved =>
                {
                    new_thread = true;
                }
                Some(ThreadRow::Current { .. } | ThreadRow::Session { current: true, .. })
                    if key.code == KeyCode::Enter =>
                {
                    console.focus = ConsoleFocus::Center;
                }
                Some(ThreadRow::Agent {
                    task: AgentWorkspaceRow::Subagent { task, .. },
                }) if key.code == KeyCode::Enter => {
                    agent = Some(task.id.clone());
                    console.focus = ConsoleFocus::Center;
                }
                Some(ThreadRow::Session { current: false, .. } | ThreadRow::SavedChild { .. })
                    if key.code == KeyCode::Enter =>
                {
                    resume = true
                }
                Some(ThreadRow::Entry(next)) if key.code == KeyCode::Enter => entry = Some(*next),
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
    state.console = Some(console);
    if fetch {
        catalog_loading::request(state, true);
    }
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

fn near_catalog_end(rows: &[ThreadRow<'_>], from: usize, to: usize) -> bool {
    let low = from.min(to);
    let high = from.max(to);
    rows.iter()
        .enumerate()
        .rev()
        .filter(|(_, row)| !matches!(row, ThreadRow::Entry(_) | ThreadRow::NewThread))
        .take(3)
        .any(|(index, _)| (low..=high).contains(&index))
}

fn previous_boundary(text: &str, cursor: usize) -> usize {
    text[..cursor]
        .grapheme_indices(true)
        .next_back()
        .map_or(0, |(index, _)| index)
}

pub(crate) fn paste_into_column(state: &mut AppState, pasted: &str) -> bool {
    if state.blocking_layer().is_some() || !side_has_focus(state) {
        return false;
    }
    let console = state.console.as_ref().unwrap();
    if console.focus == ConsoleFocus::Threads {
        let mut query = console.threads.query.clone();
        let text = crate::command_surface::single_line(pasted);
        let cursor = console.threads.query_cursor;
        query.insert_str(cursor, &text);
        set_threads_query(state, query);
        state.console.as_mut().unwrap().threads.query_cursor = cursor + text.len();
    }
    true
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
        let id = console
            .threads
            .hits
            .iter()
            .find(|(area, _)| area.contains(position))
            .map(|(_, id)| id.clone());
        if let Some(id) = id {
            console.threads.selection_moved = true;
            console.threads.selected_id = Some(id);
            let threads = &state.console.as_ref().unwrap().threads;
            let rows = thread_rows(state, threads);
            if let Some(selected) = threads.selected_index(&rows)
                && near_catalog_end(&rows, selected, selected)
            {
                catalog_loading::request(state, true);
            }
        }
        preview::sync_preview(state);
        return true;
    }
    if let Some(area) = console.details_area.filter(|area| area.contains(position)) {
        console.focus = ConsoleFocus::Details;
        let previous = console.details_tab;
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
        if previous != console.details_tab && console.details_tab == DetailsTab::Review {
            review::refresh(state);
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
    if review::scroll(state, position, lines) {
        return true;
    }
    let console = state.console.as_mut().unwrap();
    if console
        .details_area
        .is_some_and(|area| area.contains(position))
    {
        let scroll = match console.details_tab {
            DetailsTab::Review => return false,
            DetailsTab::Plan => &mut console.plan_scroll,
            DetailsTab::Usage => &mut console.usage_scroll,
        };
        scroll.scroll(lines as isize);
        return true;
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
