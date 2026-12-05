use crossbeam_channel::Sender;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use unicode_segmentation::UnicodeSegmentation;

use crate::command_surface::{
    ChoiceLayout, CommandSurface, ConfirmAction, FormFieldKind, SurfaceForm, SurfaceOutcome,
    single_line,
};
use crate::protocol::UserAction;
use crate::surface_view::{can_open_narrow_detail, preview_replaces_list, surface_hit_index};
use crate::surfaces::{self, SurfaceCommand};
use crate::types::AppState;

pub(crate) fn handle_command_surface_key(
    state: &mut AppState,
    key: KeyEvent,
    action_tx: &Sender<UserAction>,
) -> Option<String> {
    let key = crate::composer_input_actions::normalize_windows_altgr_key(key);
    let mut surface = state.command_surface.take()?;
    if key.code == KeyCode::Char('t')
        && key.modifiers == KeyModifiers::CONTROL
        && state.console.is_some()
        && !surfaces::shortcuts(surface.kind)
            .iter()
            .any(|(key, _)| *key == 't')
    {
        state.command_surface = Some(surface);
        let _ = state.toggle_console();
        return None;
    }
    let width = surface.input_width(state);
    let previous_query = surface.query.clone();
    let previous_id = scrolled_item_id(state, &surface, width);
    let command = if key.code == KeyCode::Esc {
        if matches!(
            surface.kind,
            crate::command_surface::SurfaceKind::ModelMode
                | crate::command_surface::SurfaceKind::Schedule
        ) {
            state.surface_geometry = None;
            return None;
        } else if surface.form.take().is_some() {
            None
        } else if !surface.query.is_empty() {
            surface.clear_query();
            None
        } else if preview_replaces_list(
            width,
            state.external_surface_detail(),
            &surfaces::view(state, &surface, width),
            &surface,
        ) {
            surface.detail_open = false;
            None
        } else {
            state.surface_geometry = None;
            return None;
        }
    } else if key.modifiers.contains(KeyModifiers::SHIFT)
        && matches!(key.code, KeyCode::PageUp | KeyCode::PageDown)
        && let Some(geometry) = state.surface_geometry.as_ref()
        && geometry.has_detail()
    {
        let page = geometry.detail_page();
        let max = geometry.detail_max_scroll();
        surface.detail_scroll = match key.code {
            KeyCode::PageUp => surface.detail_scroll.saturating_sub(page),
            KeyCode::PageDown => surface.detail_scroll.saturating_add(page).min(max),
            _ => surface.detail_scroll,
        };
        None
    } else if key.code == KeyCode::Char('o') && key.modifiers == KeyModifiers::CONTROL {
        if state.available_console_layout() == crate::console::ConsoleLayout::Off {
            let size = crate::console::CONSOLE_TOO_SMALL;
            match surface.notice.as_mut() {
                Some(notice) if !notice.ends_with(size) => {
                    notice.push_str(crate::chrome::HINT_SEPARATOR);
                    notice.push_str(size);
                }
                None => surface.notice = Some(size.into()),
                Some(_) => {}
            }
        } else {
            let was_narrow = state.narrow_surface_detail(surface.kind);
            let _ = state.toggle_console();
            if !was_narrow && state.narrow_surface_detail(surface.kind) {
                surface.detail_open = false;
                surface.detail_scroll = 0;
            }
            surface.painted_width = 0;
        }
        state.command_surface = Some(surface);
        state.surface_geometry = None;
        return None;
    } else if surfaces::rewind::confirmation_pending(&surface) {
        None
    } else if let Some(form) = &mut surface.form {
        handle_form_key(form, key)
    } else {
        handle_list_key(state, &mut surface, key, width)
    };
    if previous_query != surface.query {
        surfaces::sessions::reload(&mut surface);
        let _ = navigate(state, &mut surface, width, 0);
    }
    if command.is_none() {
        surfaces::mcp::sync_add_form(&mut surface);
    }
    let outcome = command.map_or(SurfaceOutcome::Stay, |command| {
        surfaces::on_command(state, &mut surface, command)
    });
    match outcome {
        SurfaceOutcome::Stay => {}
        SurfaceOutcome::Close => {
            state.surface_geometry = None;
            return None;
        }
        SurfaceOutcome::CloseAndPrefill(text) => {
            state.surface_geometry = None;
            return Some(text);
        }
        SurfaceOutcome::Dispatch(action) => {
            dispatch_surface_action(action_tx, action);
        }
        SurfaceOutcome::CloseAndDispatch(action) => {
            state.surface_geometry = None;
            dispatch_surface_action(action_tx, action);
            return None;
        }
        SurfaceOutcome::Confirm(request) => {
            state.confirm = Some(request);
            state.confirm_visible = false;
            state.confirm_body_scroll = 0;
        }
        SurfaceOutcome::Notice(notice) => surface.notice = Some(notice),
    }
    reset_detail_if_selection_changed(state, &mut surface, width, previous_id);
    state.command_surface = Some(surface);
    surfaces::rewind::request_preview(state);
    state.surface_geometry = None;
    None
}

fn handle_list_key(
    state: &AppState,
    surface: &mut CommandSurface,
    key: KeyEvent,
    width: u16,
) -> Option<SurfaceCommand> {
    let ctrl = key.modifiers == KeyModifiers::CONTROL;
    let schedule_preview = surface.kind == crate::command_surface::SurfaceKind::Schedule
        && (surface.detail_open && printable(key) || key.modifiers == KeyModifiers::ALT);
    let page = state
        .surface_geometry
        .as_ref()
        .map_or(1, |geometry| geometry.visible_items().max(1)) as isize;
    let step = match (key.code, ctrl) {
        (KeyCode::Up, _) | (KeyCode::Char('p'), true) => Some(-1),
        (KeyCode::Down, _) | (KeyCode::Char('n'), true) => Some(1),
        (KeyCode::PageUp, _) => Some(-page),
        (KeyCode::PageDown, _) => Some(page),
        (KeyCode::Home, _) => Some(isize::MIN),
        (KeyCode::End, _) => Some(isize::MAX),
        _ => None,
    };
    if let Some(step) = step {
        let _ = navigate(state, surface, width, step);
        return None;
    }
    match (key.code, ctrl) {
        (KeyCode::Enter, false) => return Some(SurfaceCommand::Primary),
        (KeyCode::Char('u'), true) => surface.clear_query(),
        (KeyCode::Char(key), true) if key.is_ascii_alphabetic() => {
            return Some(SurfaceCommand::Shortcut(key.to_ascii_lowercase()));
        }
        (KeyCode::Tab | KeyCode::BackTab, false) => {
            let tabs = surfaces::view(state, surface, width).tabs.len();
            if tabs > 1 {
                surface.tab = adjacent(surface.tab, tabs, key);
                surface.reset_selection();
                surface.detail_open = false;
            }
        }
        (KeyCode::Char(' '), false)
            if (printable(key) && surface.query.is_empty() || schedule_preview)
                && can_open_narrow_detail(
                    width,
                    state.external_surface_detail(),
                    &surfaces::view(state, surface, width),
                    surface,
                ) =>
        {
            surface.detail_open = !surface.detail_open;
        }
        (KeyCode::Char(' '), false) if surface.query.is_empty() => {}
        (KeyCode::Backspace, false) => {
            let previous = previous_boundary(&surface.query, surface.query_cursor);
            if previous != surface.query_cursor {
                surface.query.drain(previous..surface.query_cursor);
                surface.query_cursor = previous;
                surface.reset_selection();
            }
        }
        (KeyCode::Left, false) => {
            surface.query_cursor = previous_boundary(&surface.query, surface.query_cursor)
        }
        (KeyCode::Right, false) => {
            surface.query_cursor += surface.query[surface.query_cursor..]
                .graphemes(true)
                .next()
                .map_or(0, str::len);
        }
        (KeyCode::Char(character), false) if printable(key) => {
            surface.insert_query(character.encode_utf8(&mut [0; 4]))
        }
        _ => {}
    }
    None
}

fn previous_boundary(text: &str, cursor: usize) -> usize {
    text[..cursor]
        .grapheme_indices(true)
        .next_back()
        .map_or(0, |(index, _)| index)
}

fn printable(key: KeyEvent) -> bool {
    matches!(key.code, KeyCode::Char(character) if !character.is_control())
        && key.modifiers.difference(KeyModifiers::SHIFT).is_empty()
}

fn adjacent(current: usize, len: usize, key: KeyEvent) -> usize {
    let current = current.min(len - 1);
    if matches!(key.code, KeyCode::BackTab | KeyCode::Left | KeyCode::Up)
        || key.modifiers.contains(KeyModifiers::SHIFT)
    {
        (current + len - 1) % len
    } else {
        (current + 1) % len
    }
}

pub(crate) fn handle_form_key(form: &mut SurfaceForm, key: KeyEvent) -> Option<SurfaceCommand> {
    match key.code {
        KeyCode::Enter => return Some(SurfaceCommand::SubmitForm),
        KeyCode::Tab | KeyCode::BackTab if !form.fields.is_empty() => {
            form.focus = adjacent(form.focus, form.fields.len(), key);
            return None;
        }
        _ => {}
    }
    let field = form.fields.get_mut(form.focus)?;
    match &mut field.kind {
        FormFieldKind::Text { value, .. } => match key.code {
            KeyCode::Backspace => value.truncate(previous_boundary(value, value.len())),
            KeyCode::Char('u') if key.modifiers == KeyModifiers::CONTROL => value.clear(),
            KeyCode::Char(character) if printable(key) => value.push(character),
            _ => {}
        },
        FormFieldKind::Choice {
            options,
            selected,
            layout,
        } if !options.is_empty()
            && (matches!(key.code, KeyCode::Left | KeyCode::Right)
                || (*layout != ChoiceLayout::Inline
                    && matches!(key.code, KeyCode::Up | KeyCode::Down))) =>
        {
            *selected = adjacent(*selected, options.len(), key);
        }
        FormFieldKind::Toggle { on }
            if matches!(key.code, KeyCode::Char(' ')) && printable(key) =>
        {
            *on = !*on
        }
        _ => {}
    }
    None
}

fn scrolled_item_id(state: &AppState, surface: &CommandSurface, width: u16) -> Option<String> {
    if surface.detail_scroll == 0 {
        return None;
    }
    surfaces::view(state, surface, width)
        .items
        .get(surface.selected)
        .map(|item| item.id.clone())
}

fn reset_detail_if_selection_changed(
    state: &AppState,
    surface: &mut CommandSurface,
    width: u16,
    previous_id: Option<String>,
) {
    if !surface.detail_open && previous_id.is_none() {
        return;
    }
    let view = surfaces::view(state, surface, width);
    let selected = view.items.get(surface.selected);
    if selected.is_none() {
        surface.detail_open = false;
    }
    if previous_id
        .as_deref()
        .is_some_and(|id| selected.is_none_or(|item| item.id != id))
    {
        surface.detail_scroll = 0;
    }
}

fn navigate(
    state: &AppState,
    surface: &mut CommandSurface,
    width: u16,
    step: isize,
) -> Option<String> {
    surfaces::sessions::ensure_matches(state, surface, step);
    let view = surfaces::view(state, surface, width);
    surface.selected = surface
        .selected
        .saturating_add_signed(step)
        .min(view.items.len().saturating_sub(1));
    if view.items.is_empty() {
        surface.detail_open = false;
    }
    view.items
        .into_iter()
        .nth(surface.selected)
        .map(|item| item.id)
}

pub(crate) fn paste_into_command_surface(state: &mut AppState, pasted: &str) {
    state.surface_geometry = None;
    if let Some(mut surface) = state.command_surface.take() {
        let pasted = single_line(pasted);
        if let Some(form) = &mut surface.form {
            if let Some(field) = form.fields.get_mut(form.focus)
                && let FormFieldKind::Text { value, .. } = &mut field.kind
            {
                value.push_str(&pasted);
            }
        } else {
            surface.insert_query(&pasted);
            surfaces::sessions::reload(&mut surface);
            let width = surface.input_width(state);
            let _ = navigate(state, &mut surface, width, 0);
        }
        state.command_surface = Some(surface);
        surfaces::rewind::request_preview(state);
    }
}

pub(crate) fn scroll_command_surface(state: &mut AppState, step: isize) {
    if let Some(mut surface) = state.command_surface.take() {
        let width = surface.input_width(state);
        let view = surfaces::view(state, &surface, width);
        if surface.form.is_none()
            && !preview_replaces_list(width, state.external_surface_detail(), &view, &surface)
        {
            let previous_id = view
                .items
                .get(surface.selected)
                .map(|item| item.id.as_str());
            let selected_id = navigate(state, &mut surface, width, step);
            if selected_id.as_deref() != previous_id {
                surface.detail_scroll = 0;
                state.surface_geometry = None;
            }
            surface.scroll = surface
                .scroll
                .saturating_add_signed(step)
                .min(surface.selected);
        }
        state.command_surface = Some(surface);
        surfaces::rewind::request_preview(state);
    }
}

pub(crate) fn scroll_external_detail(
    state: &mut AppState,
    position: ratatui::layout::Position,
    lines: i32,
) -> bool {
    let Some(geometry) = state
        .surface_geometry
        .as_ref()
        .filter(|geometry| geometry.external_detail_contains(position))
    else {
        return false;
    };
    if let Some(surface) = state.command_surface.as_mut() {
        surface.detail_scroll = surface
            .detail_scroll
            .saturating_add_signed(lines.clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16)
            .min(geometry.detail_max_scroll());
    }
    true
}

pub(crate) fn click_command_surface(state: &mut AppState, column: u16, row: u16) -> bool {
    if let Some(tab) = state
        .surface_geometry
        .as_ref()
        .and_then(|geometry| crate::surface_view::surface_tab_hit(geometry, column, row))
        && let Some(surface) = state.command_surface.as_mut()
    {
        surface.tab = tab;
        surface.reset_selection();
        surface.detail_open = false;
        state.surface_geometry = None;
        return false;
    }
    let geometry_id = state.surface_geometry.as_ref().and_then(|geometry| {
        surface_hit_index(geometry, column, row).map(|index| (geometry, index))
    });
    if let Some((geometry, index)) = geometry_id
        && let Some(surface) = state.command_surface.as_ref()
    {
        let view = surfaces::view(state, surface, surface.input_width(state));
        if crate::surface_view::surface_item_id(geometry, index)
            != view.items.get(index).map(|item| item.id.as_str())
        {
            state.surface_geometry = None;
            return false;
        }
    }
    if let Some((_, index)) = geometry_id
        && let Some(surface) = state.command_surface.as_mut()
    {
        let accept = index == surface.selected;
        if !accept {
            surface.detail_scroll = 0;
        }
        surface.selected = index;
        surfaces::rewind::request_preview(state);
        return accept;
    }
    false
}

pub(crate) fn handle_confirm_key(
    state: &mut AppState,
    key: KeyEvent,
    action_tx: &Sender<UserAction>,
) {
    if key.kind != crossterm::event::KeyEventKind::Press {
        return;
    }
    match key.code {
        KeyCode::Esc => {
            state.confirm = None;
            state.confirm_visible = false;
            state.confirm_body_scroll = 0;
        }
        KeyCode::PageUp => state.confirm_body_scroll = state.confirm_body_scroll.saturating_sub(1),
        KeyCode::PageDown => {
            state.confirm_body_scroll = state.confirm_body_scroll.saturating_add(1)
        }
        KeyCode::Enter if key.modifiers.is_empty() && state.confirm_visible => {
            if let Some(confirm) = state.confirm.take() {
                state.confirm_visible = false;
                state.confirm_body_scroll = 0;
                match confirm.action {
                    ConfirmAction::Dispatch(action) => dispatch_surface_action(action_tx, *action),
                    ConfirmAction::GitPush(target) => {
                        crate::console::review::push_confirmed(state, target)
                    }
                    ConfirmAction::RemoveMcp { dir, name } => {
                        surfaces::mcp::remove_confirmed(state, &dir, &name)
                    }
                }
            }
        }
        _ => {}
    }
}

fn dispatch_surface_action(action_tx: &Sender<UserAction>, action: UserAction) {
    let _ = action_tx.send(action);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::command_surface::SurfaceKind;
    use crate::console::ConsoleLayout;
    use crossterm::event::KeyEvent;
    use ratatui::layout::Rect;

    #[test]
    fn ctrl_t_closes_the_console_and_keeps_help_open() {
        let (tx, _) = crossbeam_channel::unbounded();
        let mut state = AppState::new(tx.clone(), "test".into(), "mock".into(), "/tmp".into());
        state.set_frame_area(Rect::new(0, 0, 160, 40));
        state.toggle_console().unwrap();
        crate::surfaces::help::open(&mut state);

        handle_command_surface_key(
            &mut state,
            KeyEvent::new(KeyCode::Char('t'), KeyModifiers::CONTROL),
            &tx,
        );

        assert_eq!(state.console_layout(), ConsoleLayout::Off);
        assert_eq!(state.command_surface.unwrap().kind, SurfaceKind::Help);
    }

    #[test]
    fn ctrl_t_keeps_the_show_test_sessions_shortcut() {
        let (tx, _) = crossbeam_channel::unbounded();
        let mut state = AppState::new(tx.clone(), "test".into(), "mock".into(), "/tmp".into());
        state.set_frame_area(Rect::new(0, 0, 160, 40));
        state.toggle_console().unwrap();
        crate::surfaces::sessions::show_session_page(
            &mut state,
            orca_runtime::history::SessionSummaryPage {
                sessions: Vec::new(),
                next_offset: None,
                backfill_complete: true,
            },
        );

        handle_command_surface_key(
            &mut state,
            KeyEvent::new(KeyCode::Char('t'), KeyModifiers::CONTROL),
            &tx,
        );

        assert!(state.console.is_some());
        let view = surfaces::view(&state, state.command_surface.as_ref().unwrap(), 80);
        assert!(
            view.hints
                .iter()
                .any(|hint| hint == "Ctrl+T to hide test sessions")
        );
    }
}
