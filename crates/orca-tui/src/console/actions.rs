use std::sync::{Arc, Mutex};

use crossbeam_channel::Sender;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use orca_core::config::RunConfig;
use ratatui::layout::Position;
use unicode_segmentation::UnicodeSegmentation;

use super::threads::{ConsoleEntry, OpenedResult, RowIdentity, ThreadRow, thread_rows};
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
        ConsoleFocus::Threads if console.threads.search.is_some() => leave_search_mode(state),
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
    focus_details(state, DetailsTab::Usage);
}

pub(crate) fn focus_tasks(state: &mut AppState) {
    focus_details(state, DetailsTab::Overview);
    overview::select_task_section(state);
}

fn focus_details(state: &mut AppState, tab: DetailsTab) {
    let console = state.console.as_mut().expect("console is open");
    console.focus = ConsoleFocus::Details;
    console.details_tab = tab;
    preview::sync_preview(state);
}

pub(crate) fn set_threads_query(state: &mut AppState, query: String) {
    let threads = &mut state.console.as_mut().unwrap().threads;
    threads.query_cursor = query.len();
    threads.query = query;
    if threads.search.is_none() {
        begin_threads_search(state);
    }
    let threads = &mut state.console.as_mut().unwrap().threads;
    threads.selected = 0;
    threads.selected_id = None;
    threads.scroll = 0;
    threads.search_collapsed.clear();
    threads.selection_moved = false;
    threads.resume_query = false;
    catalog_loading::request(state, false);
    preview::sync_preview(state);
}

pub(crate) fn start_resume_search(state: &mut AppState, query: String) {
    set_threads_query(state, query);
    state.console.as_mut().unwrap().focus = ConsoleFocus::Threads;
}

pub(crate) fn begin_threads_search(state: &mut AppState) {
    let console = state.console.as_mut().expect("console is open");
    console.focus = ConsoleFocus::Threads;
    let threads = &mut console.threads;
    if threads.search.is_none() {
        threads.search = Some(super::threads::ThreadSearch {
            return_selection: threads.selected_id.clone(),
            return_index: threads.selected,
            return_scroll: threads.scroll,
            catalog: None,
            loading: Default::default(),
            clicked: None,
            opening: None,
            preview_requested: false,
        });
    }
    threads.opened_result = None;
}

pub(crate) fn leave_search_mode(state: &mut AppState) {
    let console = state.console.as_mut().expect("console is open");
    let threads = &mut console.threads;
    let Some(search) = threads.search.take() else {
        return;
    };
    threads.query.truncate(0);
    threads.query_cursor = 0;
    threads.selected_id = search.return_selection;
    threads.selected = search.return_index;
    threads.scroll = search.return_scroll;
    threads.selection_moved = false;
    threads.resume_query = false;
    threads.opened_result = None;
    threads.notice = None;
    catalog_loading::request(state, false);
    preview::sync_preview(state);
}

fn open_threads_result(state: &mut AppState, action_tx: &Sender<UserAction>) -> bool {
    let Some(console) = state.console.as_ref() else {
        return false;
    };
    let threads = &console.threads;
    if catalog_loading::search_pending(state, threads) {
        return false;
    }
    let Some(index) = threads.selected_index(&thread_rows(state, threads)) else {
        return false;
    };
    let rows = thread_rows(state, threads);
    let Some(row) = rows.get(index) else {
        return false;
    };
    let summary = match row {
        ThreadRow::Current { .. } | ThreadRow::Session { current: true, .. } => {
            let id = row.identity();
            if state.conversation_target().task_id().is_some() {
                if !state.main_can_take_action() {
                    state.console.as_mut().unwrap().threads.notice =
                        Some(preview::MAIN_BUSY_NOTICE.into());
                    return false;
                }
                crate::agent_workspace_actions::return_to_main(state, action_tx);
            }
            let console = state.console.as_mut().unwrap();
            console.focus = ConsoleFocus::Center;
            console.overview.shell_output = None;
            console.threads.search = None;
            console.threads.query.clear();
            console.threads.query_cursor = 0;
            console.threads.notice = None;
            console.threads.selected_id = Some(id);
            preview::sync_preview(state);
            return true;
        }
        ThreadRow::Session {
            summary,
            current: false,
        } => summary.clone(),
        _ => return false,
    };
    state
        .console
        .as_mut()
        .unwrap()
        .threads
        .search
        .as_mut()
        .unwrap()
        .opening = Some(summary);
    if open_search_switch(state, action_tx) {
        let console = state.console.as_mut().unwrap();
        let search = console.threads.search.take();
        console.threads.query.truncate(0);
        console.threads.query_cursor = 0;
        if let Some(search) = search
            && let Some(summary) = search.opening
        {
            let row = if summary.is_child_thread() {
                let parent_id = summary.parent_id.as_deref().unwrap_or(&summary.session_id);
                search
                    .catalog
                    .iter()
                    .chain(console.threads.catalog.iter())
                    .find_map(|catalog| {
                        catalog
                            .sessions()
                            .iter()
                            .find(|candidate| candidate.session_id == parent_id)
                    })
                    .cloned()
                    .map(Arc::new)
            } else {
                Some(summary.clone())
            };
            let selected_id = row.as_deref().map_or_else(
                || summary.parent_id.as_deref().unwrap_or(&summary.session_id),
                crate::session_picker_actions::session_catalog_identity,
            );
            console.threads.selected_id = Some(RowIdentity::Saved(selected_id.to_owned()));
            let opened = OpenedResult { summary, row };
            let catalog = console.threads.catalog.get_or_insert_with(|| {
                crate::session_catalog::SessionCatalog::empty(&state.workspace_path, false)
            });
            catalog.insert_threads_summary(&opened.summary);
            if opened.summary.is_child_thread()
                && let Some(row) = &opened.row
            {
                catalog.insert_threads_summary(row);
            }
            if let Some(row) = &opened.row {
                if catalog.is_project(row, &state.workspace_path) {
                    console.threads.current_project_collapsed = false;
                } else {
                    console
                        .threads
                        .expanded
                        .insert(catalog.key(&row.cwd).into_owned());
                }
            }
            console.threads.reveal_selection = true;
            console.threads.opened_result = Some(opened);
        }
    }
    true
}

fn open_search_switch(state: &mut AppState, action_tx: &Sender<UserAction>) -> bool {
    let Some(summary) = state
        .console
        .as_ref()
        .and_then(|console| console.threads.search.as_ref())
        .and_then(|search| search.opening.as_ref())
        .cloned()
    else {
        return false;
    };
    let current_project = state
        .console
        .as_ref()
        .and_then(|console| console.threads.visible_catalog())
        .is_some_and(|catalog| catalog.is_project(&summary, &state.workspace_path));
    if summary.is_child_thread() {
        preview::open_search_preview(state, &summary, true);
        state.console.as_mut().unwrap().focus = ConsoleFocus::Center;
    } else if !current_project {
        preview::open_search_preview(state, &summary, false);
        state.console.as_mut().unwrap().focus = ConsoleFocus::Center;
    } else {
        if let Some(search) = state.console.as_mut().unwrap().threads.search.as_mut() {
            search.preview_requested = true;
        }
        preview::sync_preview(state);
        preview::resume_selected(state, action_tx);
        return state
            .console
            .as_ref()
            .is_some_and(|console| console.focus == ConsoleFocus::Center);
    }
    true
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
        && state
            .console
            .as_ref()
            .is_none_or(|console| console.threads.search.is_none())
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
    if console.focus == ConsoleFocus::Threads
        && console.threads.search.is_some()
        && key.modifiers == KeyModifiers::CONTROL
        && key.code == KeyCode::Char('s')
    {
        state.console = Some(console);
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
    if console.threads.search.is_none()
        && key.modifiers.difference(KeyModifiers::SHIFT).is_empty()
        && matches!(key.code, KeyCode::Char(character) if !character.is_control())
    {
        let character = match key.code {
            KeyCode::Char(character) => character,
            _ => unreachable!(),
        };
        state.console = Some(console);
        begin_threads_search(state);
        if character != '/' {
            let mut query = String::new();
            query.push(character);
            set_threads_query(state, query);
        }
        return true;
    }
    let threads = &mut console.threads;
    let rows = thread_rows(state, threads);
    let selected = threads.selected_index(&rows);
    let page = threads.page_height as isize / 2;
    let plain = key.modifiers.is_empty();
    let ctrl = key.modifiers == KeyModifiers::CONTROL;
    let searching = threads.search.is_some();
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
    if searching
        && plain
        && (key.code == KeyCode::Esc || key.code == KeyCode::Backspace && threads.query.is_empty())
    {
        state.console = Some(console);
        leave_search_mode(state);
        return true;
    } else if searching && key.code == KeyCode::Enter && plain {
        state.console = Some(console);
        open_threads_result(state, action_tx);
        preview::sync_preview(state);
        return true;
    } else if let Some(step) = step {
        if rows.is_empty() {
            state.console = Some(console);
            return true;
        }
        let next = selected.map_or(0, |index| {
            index.saturating_add_signed(step).min(rows.len() - 1)
        });
        fetch = near_catalog_end(&rows, selected.unwrap_or(next), next);
        let id = rows[next].identity();
        if let Some(search) = &mut threads.search {
            search.clicked = None;
            search.preview_requested = true;
        }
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
        if hit.is_none()
            && threads
                .search_area
                .is_some_and(|area| area.contains(position))
        {
            begin_threads_search(state);
            state.console.as_mut().unwrap().overview.shell_output = None;
            preview::sync_preview(state);
            return true;
        }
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
            if let Some(search) = &mut threads.search {
                search.preview_requested = true;
                search.clicked = Some(id.clone());
            }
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
