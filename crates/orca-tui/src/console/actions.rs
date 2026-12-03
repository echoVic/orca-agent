use std::sync::{Arc, Mutex};

use crossbeam_channel::Sender;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use orca_core::config::RunConfig;
use ratatui::layout::Position;
use unicode_segmentation::UnicodeSegmentation;

use super::threads::{ConsoleEntry, ThreadRow, thread_rows};
use super::{ConsoleFocus, ConsoleLayout, DetailsTab};
use super::{catalog_loading, overview, preview, review};
use crate::protocol::UserAction;
use crate::types::{AppState, PanelMode};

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
    if back_to_overview(state) {
        return true;
    }
    let console = state.console.as_mut().unwrap();
    match console.focus {
        ConsoleFocus::Threads if !console.threads.query.is_empty() => {
            set_threads_query(state, String::new())
        }
        _ => console.focus = ConsoleFocus::Center,
    }
    preview::sync_preview(state);
    true
}

fn back_to_overview(state: &mut AppState) -> bool {
    if review::escape(state) {
        return true;
    }
    let console = state.console.as_mut().unwrap();
    if console.focus == ConsoleFocus::Details && console.details_tab != DetailsTab::Overview {
        console.details_tab = DetailsTab::Overview;
        return true;
    }
    false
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
    threads.resume_query = false;
    threads.search_collapsed.clear();
    threads.selected_id = None;
    threads.scroll = 0;
    catalog_loading::request(state, false);
    preview::sync_preview(state);
}

pub(crate) fn start_resume_search(state: &mut AppState, query: String) {
    set_threads_query(state, query);
    state.console.as_mut().unwrap().threads.resume_query = true;
}

pub(crate) fn handle_console_key(
    state: &mut AppState,
    key: KeyEvent,
    config: &mut RunConfig,
    shared_config: &Arc<Mutex<RunConfig>>,
    action_tx: &Sender<UserAction>,
    append_comment: impl FnOnce(&mut AppState, String),
) -> bool {
    if state.console_layout() == ConsoleLayout::Off {
        return false;
    }
    if state.console.as_ref().is_some_and(|console| {
        console.focus == ConsoleFocus::Details
            && console.details_tab == DetailsTab::Review
            && console.review.has_commit_form()
    }) {
        review::handle_key(state, key);
        return true;
    }
    if matches!(key.code, KeyCode::PageUp | KeyCode::PageDown)
        && key.modifiers.is_empty()
        && state.console.as_ref().unwrap().focus != ConsoleFocus::Details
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
        let focused = console.focus == ConsoleFocus::Details;
        let tab = console.details_tab;
        state.console = Some(console);
        if !focused {
            if let Some(output) = &mut state.console.as_mut().unwrap().overview.shell_output {
                if key.modifiers.is_empty() {
                    match key.code {
                        KeyCode::Up => output.scroll.scroll(-1),
                        KeyCode::Down => output.scroll.scroll(1),
                        KeyCode::PageUp => output.scroll.page(true),
                        KeyCode::PageDown => output.scroll.page(false),
                        _ => {}
                    }
                }
                return true;
            }
            return preview::saved_agent_open(state);
        }
        if !key.modifiers.is_empty() {
            return true;
        }
        if key.code == KeyCode::Left {
            if !back_to_overview(state) {
                escape_column(state);
            }
        } else {
            match tab {
                DetailsTab::Overview => match key.code {
                    KeyCode::Up => overview::move_selection(state, -1),
                    KeyCode::Down => overview::move_selection(state, 1),
                    KeyCode::Enter => overview::open_selected(state, action_tx),
                    _ => {}
                },
                DetailsTab::Review => {
                    if let Some(comment) = review::comment_key(state, key, action_tx) {
                        append_comment(state, comment);
                    } else {
                        review::handle_key(state, key);
                    }
                }
                DetailsTab::Plan | DetailsTab::Usage => {
                    let console = state.console.as_mut().unwrap();
                    let scroll = if tab == DetailsTab::Plan {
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
            }
        }
        return true;
    }

    let key = crate::composer_input_actions::normalize_windows_altgr_key(key);
    let threads = &mut console.threads;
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
    let mut new_thread = false;
    let mut return_to_main = false;
    let mut resume = false;
    let mut fetch = false;
    if let Some(step) = step {
        let next = selected.map_or(0, |index| {
            index.saturating_add_signed(step).min(rows.len() - 1)
        });
        fetch = near_catalog_end(&rows, selected.unwrap_or(next), next);
        let id = rows[next].identity();
        threads.selection_moved = true;
        if selected != Some(next) {
            threads.new_thread_notice = false;
        }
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
                }) if threads.query.is_empty() || key.code == KeyCode::Enter => {
                    let project = project.clone();
                    let expand = match key.code {
                        KeyCode::Right => true,
                        KeyCode::Left => false,
                        _ => !expanded,
                    };
                    if !threads.query.is_empty() {
                        if expand {
                            threads.search_collapsed.remove(&project);
                        } else {
                            threads.search_collapsed.insert(project);
                        }
                    } else if *current {
                        threads.current_project_collapsed = !expand;
                    } else if expand {
                        threads.expanded.insert(project);
                    } else {
                        threads.expanded.remove(&project);
                    }
                }
                Some(ThreadRow::NewThread)
                    if key.code == KeyCode::Enter
                        && !(threads.resume_query
                            && catalog_loading::search_pending(state, threads)) =>
                {
                    new_thread = true;
                }
                Some(ThreadRow::Current { .. } | ThreadRow::Session { current: true, .. })
                    if key.code == KeyCode::Enter =>
                {
                    console.focus = ConsoleFocus::Center;
                    console.overview.shell_output = None;
                    return_to_main = state.conversation_target().task_id().is_some();
                }
                Some(ThreadRow::Session { current: false, .. })
                    if key.code == KeyCode::Enter
                        && !catalog_loading::search_pending(state, threads) =>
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
    if return_to_main {
        crate::agent_workspace_actions::return_to_main(state, action_tx);
    }
    if resume {
        preview::resume_selected(state, action_tx);
    }
    if new_thread {
        if state.main_can_take_action() {
            overview::close_shell_output(state);
            state.console.as_mut().unwrap().focus = ConsoleFocus::Center;
            state.enter_running_for_command(&UserAction::NewSession);
            if state.conversation_target().task_id().is_some() {
                let _ = action_tx.send(UserAction::ReturnToParentThread);
            } else if state.side_conversation_visible {
                let _ = action_tx.send(UserAction::CloseSideConversation);
            }
            let _ = action_tx.send(UserAction::NewSession);
        } else {
            state.console.as_mut().unwrap().threads.new_thread_notice = true;
        }
    }
    if let Some(entry) = entry {
        overview::close_shell_output(state);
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

fn near_catalog_end(rows: &[ThreadRow], from: usize, to: usize) -> bool {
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
    if state.blocking_layer().is_some() {
        return false;
    }
    if !side_has_focus(state) {
        return preview::saved_agent_open(state) || overview::shell_output_open(state);
    }
    let console = state.console.as_ref().unwrap();
    if console.focus == ConsoleFocus::Threads {
        let mut query = console.threads.query.clone();
        let text = crate::command_surface::single_line(pasted);
        let cursor = console.threads.query_cursor;
        query.insert_str(cursor, &text);
        set_threads_query(state, query);
        state.console.as_mut().unwrap().threads.query_cursor = cursor + text.len();
    } else if console.details_tab == DetailsTab::Review && state.review_write.is_none() {
        state
            .console
            .as_mut()
            .unwrap()
            .review
            .paste_commit_message(pasted);
    }
    true
}

pub(crate) fn handle_column_click(
    state: &mut AppState,
    mouse: MouseEvent,
    config: &mut RunConfig,
    shared_config: &Arc<Mutex<RunConfig>>,
    action_tx: &Sender<UserAction>,
) -> bool {
    if state.console_layout() == ConsoleLayout::Off
        || state.blocking_layer().is_some()
        || mouse.kind != MouseEventKind::Down(MouseButton::Left)
    {
        return false;
    }
    let position = Position::new(mouse.column, mouse.row);
    if overview::child_header_hit(state, position) {
        crate::agent_workspace_actions::return_to_main(state, action_tx);
        return true;
    }
    let console = state.console.as_ref().unwrap();
    if console
        .threads_area
        .is_some_and(|area| area.contains(position))
    {
        let threads = &console.threads;
        let rows = thread_rows(state, threads);
        let selected = threads.selected_index(&rows);
        let hit = threads
            .hits
            .iter()
            .find(|(area, _)| area.contains(position))
            .and_then(|(_, id)| rows.position(id).map(|index| (id.clone(), index)));
        let activate = hit.as_ref().is_some_and(|(_, index)| match &rows[*index] {
            ThreadRow::Session {
                summary,
                current: false,
            } => selected == Some(*index) && preview::is_previewing(state, summary),
            ThreadRow::Current { .. } | ThreadRow::Session { current: true, .. } => {
                console.focus == ConsoleFocus::Threads && selected == Some(*index)
            }
            _ => true,
        });
        let console = state.console.as_mut().unwrap();
        console.focus = ConsoleFocus::Threads;
        if let Some((id, index)) = hit {
            console.overview.shell_output = None;
            let threads = &mut console.threads;
            threads.selection_moved = true;
            threads.selected_id = Some(id);
            if selected != Some(index) {
                threads.new_thread_notice = false;
            }
            if !activate && near_catalog_end(&rows, index, index) {
                catalog_loading::request(state, true);
            }
        }
        if activate {
            handle_console_key(
                state,
                KeyEvent::from(KeyCode::Enter),
                config,
                shared_config,
                action_tx,
                |_, _| {},
            );
        } else {
            preview::sync_preview(state);
        }
        return true;
    }
    let console = state.console.as_mut().unwrap();
    if let Some(area) = console.details_area.filter(|area| area.contains(position)) {
        console.focus = ConsoleFocus::Details;
        if console.details_tab == DetailsTab::Overview {
            overview::click(state, position, action_tx);
        } else if position.y == area.y {
            back_to_overview(state);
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
    if state
        .viewport
        .stack_area
        .is_some_and(|area| area.contains(position))
        && let Some(output) = &mut console.overview.shell_output
    {
        output.scroll.scroll(lines as isize);
        return true;
    }
    if console
        .details_area
        .is_some_and(|area| area.contains(position))
    {
        let scroll = match console.details_tab {
            DetailsTab::Overview => {
                overview::move_selection(state, (lines / 3) as isize);
                return true;
            }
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
