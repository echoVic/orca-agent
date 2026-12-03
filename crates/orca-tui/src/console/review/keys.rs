use std::path::Path;

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};

use super::super::{ConsoleFocus, ConsoleLayout, DetailsTab};
#[cfg(test)]
use super::ReviewDiff;
use super::{
    CommitForm, DiffView, PendingComment, PrepareAction, ReviewState, WAIT_NOTICE, WriteReadiness,
    refresh_diff, request_push, start_preparation, start_work, start_write,
};
use crate::surfaces::SurfaceCommand;
use crate::types::AppState;

impl CommitForm {
    fn key(&mut self, key: KeyEvent, readiness: WriteReadiness) -> Option<String> {
        if let Some(notice) = readiness.notice() {
            if key.code == KeyCode::Enter && key.modifiers.is_empty() {
                self.set_error(notice.into());
                return None;
            }
            if readiness == WriteReadiness::Working {
                return None;
            }
        }
        if self.error.is_some() && key.modifiers.is_empty() {
            match key.code {
                KeyCode::PageUp => self.error_scroll = self.error_scroll.saturating_add(3),
                KeyCode::PageDown => self.error_scroll = self.error_scroll.saturating_sub(3),
                _ => {}
            }
        }
        if self.error.is_none() && key.modifiers.is_empty() {
            match key.code {
                KeyCode::PageUp => self.scope_scroll = self.scope_scroll.saturating_sub(3),
                KeyCode::PageDown => self.scope_scroll = self.scope_scroll.saturating_add(3),
                _ => {}
            }
        }
        if key.code == KeyCode::Char('j') && key.modifiers == KeyModifiers::CONTROL {
            self.message_mut().push('\n');
        } else if matches!(
            crate::command_surface_actions::handle_form_key(&mut self.form, key),
            Some(SurfaceCommand::SubmitForm)
        ) && key.kind == KeyEventKind::Press
            && key.modifiers.is_empty()
        {
            let message = self.message();
            if message
                .lines()
                .next()
                .is_none_or(|summary| summary.trim().is_empty())
            {
                self.set_error("Enter a commit summary.".into());
                return None;
            }
            let message = match message.split_once('\n') {
                Some((summary, body)) if !body.is_empty() && !body.starts_with('\n') => {
                    format!("{summary}\n\n{body}")
                }
                _ => message.clone(),
            };
            self.error = None;
            return Some(message);
        }
        None
    }
}

pub(crate) fn escape(state: &mut AppState) -> bool {
    let Some(console) = state.console.as_mut() else {
        return false;
    };
    if console.focus != ConsoleFocus::Details || console.details_tab != DetailsTab::Review {
        return false;
    }
    if let Some((cancelled, _)) = state
        .review_write
        .as_ref()
        .and_then(|write| write.cancel.as_ref())
    {
        cancelled.store(true, std::sync::atomic::Ordering::Relaxed);
        return true;
    }
    let review = &mut console.review;
    review.clear_notice();
    if review.preparation.take().is_some() {
        return true;
    }
    if let Some(form) = &mut review.commit {
        if state.review_write.is_some() {
            form.set_error(WAIT_NOTICE.into());
        } else {
            review.commit = None;
        }
        return true;
    }
    review.diff.take().is_some()
}

pub(in crate::console) fn comment_key(
    state: &mut AppState,
    key: KeyEvent,
    action_tx: &crossbeam_channel::Sender<crate::protocol::UserAction>,
) -> Option<String> {
    if key.code != KeyCode::Enter || !key.modifiers.is_empty() || key.kind != KeyEventKind::Press {
        return None;
    }
    let review = &mut state.console.as_mut()?.review;
    if review.commit.is_some() || review.pending_comment.is_some() {
        return None;
    }
    let diff = review.diff.as_ref()?;
    let hunk = diff.selected_hunk(review.page_height)?;
    let text = diff.result.as_ref()?.as_ref().ok()?;
    let raw = hunk.text(text);
    let [_, (first, count)] = crate::diff_highlight::hunk_ranges(raw.split_once('\n')?.0)?;
    let first = first.max(1);
    let last = first + count.saturating_sub(1);
    let path = crate::command_surface::single_line(&diff.file.path);
    let comment = format!(
        "In `{path}` lines {first}–{last}:\n\n```diff\n{}\n```\n\n",
        raw.trim_end_matches('\n')
    );
    state.review_comment_waits_for_enter = true;
    let origin_task = state.conversation_target().task_id().map(str::to_owned);
    let side_active = state.side_conversation_active();
    let pending = (origin_task.is_some() || side_active).then(|| PendingComment {
        text: comment.clone(),
        origin_thread: state.surface_session.thread_id(),
        origin_task,
        main_thread: if side_active {
            state
                .side_conversation
                .as_ref()
                .map(|side| side.parent_thread_id.clone())
        } else {
            state.main_session_behind_child.thread_id()
        },
    });
    crate::agent_workspace_actions::return_to_main(state, action_tx);
    if side_active && state.conversation_target().task_id().is_none() {
        let _ = action_tx.send(crate::protocol::UserAction::ToggleSideConversation);
    }
    let console = state.console.as_mut()?;
    console.preview.clear();
    if let Some(pending) = pending {
        console.review.pending_comment = Some(pending);
        return None;
    }
    console.focus = ConsoleFocus::Center;
    Some(comment)
}

pub(crate) fn drop_pending_comment(state: &mut AppState) {
    if let Some(console) = &mut state.console {
        console.review.pending_comment = None;
    }
}

pub(crate) fn reject_side_comment(state: &mut AppState, message: &str) {
    if state.side_conversation_active()
        && let Some(console) = &mut state.console
        && console
            .review
            .pending_comment
            .as_ref()
            .is_some_and(|pending| {
                pending.origin_task.is_none()
                    && pending.origin_thread == state.surface_session.thread_id()
            })
    {
        console.review.pending_comment = None;
        console.review.notice = Some(Ok(message.to_owned()));
    }
}

pub(crate) fn take_returned_comment(state: &mut AppState) -> Option<String> {
    let current_thread = state.surface_session.thread_id();
    let current_task = state.conversation_target.task_id();
    let in_main = state.tracks_main_turn_usage();
    let console = state.console.as_mut()?;
    let pending = console.review.pending_comment.as_ref()?;
    if current_task.is_some_and(|task| pending.origin_task.as_deref() != Some(task))
        || current_thread.is_some()
            && current_thread != pending.origin_thread
            && current_thread != pending.main_thread
    {
        console.review.pending_comment = None;
        return None;
    }
    if !in_main || current_thread != pending.main_thread {
        return None;
    }
    let comment = console.review.pending_comment.take()?;
    console.focus = ConsoleFocus::Center;
    Some(comment.text)
}

pub(crate) fn editor_finished(state: &mut AppState, result: Result<(), String>) {
    refresh_diff(state);
    if let Err(error) = result
        && let Some(console) = &mut state.console
    {
        console.review.notice = Some(Err(error));
    }
}

pub(crate) fn handle_key(state: &mut AppState, key: KeyEvent) {
    let working = state.review_write.is_some();
    let review = &mut state.console.as_mut().unwrap().review;
    if review.commit.is_none()
        && key.kind != KeyEventKind::Press
        && matches!(key.code, KeyCode::Char('s' | 'c' | 'p'))
    {
        return;
    }
    review.clear_notice();
    let readiness = review.write_readiness(working);
    if let Some(form) = &mut review.commit {
        if let Some(message) = form.key(
            crate::composer_input_actions::normalize_windows_altgr_key(key),
            readiness,
        ) {
            let root = form.root.clone();
            let displayed = form.scope.target.clone();
            start_preparation(state, root, PrepareAction::Commit { displayed, message });
        }
        return;
    }
    if !key.modifiers.is_empty() {
        return;
    }
    match key.code {
        KeyCode::Char('r') => return refresh_diff(state),
        KeyCode::Char('s' | 'c' | 'p') if let Some(notice) = readiness.notice() => {
            review.notice = Some(Err(notice.into()));
            return;
        }
        KeyCode::Char('c') => return review.open_commit(),
        KeyCode::Char('p') => return request_push(state),
        KeyCode::Char('o') if key.kind == KeyEventKind::Press => {
            match review.editor_action(Path::new(&state.workspace_path)) {
                Ok(command) => state.review_editor = command,
                Err(error) => review.notice = Some(Err(error)),
            }
            return;
        }
        KeyCode::Char('s') => {
            if let Some(action) = review.stage_action() {
                start_write(state, action);
            }
            return;
        }
        _ => {}
    }
    let page = review.page_height.max(1);
    if let Some(diff) = review.diff.as_mut() {
        let limit = diff
            .lines
            .as_ref()
            .map_or(0, |lines| lines.len().saturating_sub(page));
        if matches!(key.code, KeyCode::Up | KeyCode::Down) && !diff.hunks.is_empty() {
            diff.selected_hunk = move_index(diff.selected_hunk, key.code, 1, diff.hunks.len() - 1);
            diff.jump_to_hunk = true;
        } else {
            diff.scroll = move_index(diff.scroll, key.code, page, limit);
            diff.jump_to_hunk = false;
        }
    } else if let ReviewState::Ready(snapshot) = &review.state {
        review.selected = move_index(
            review.selected,
            key.code,
            page,
            snapshot.files.len().saturating_sub(1),
        );
        if key.code == KeyCode::Enter
            && let Some(file) = snapshot.files.get(review.selected)
        {
            let diff = DiffView::pending(file.clone());
            #[cfg(test)]
            let diff = {
                let mut diff = diff;
                if let Some(text) = &review.fixture_diff {
                    diff.show_diff_result(Ok(ReviewDiff::fixture(text.clone())));
                    diff.requested = false;
                }
                diff
            };
            review.diff = Some(diff);
            start_work(state);
        }
    }
}

fn move_index(index: usize, key: KeyCode, page: usize, max: usize) -> usize {
    match key {
        KeyCode::Up => index.saturating_sub(1),
        KeyCode::Down => index.saturating_add(1).min(max),
        KeyCode::PageUp => index.saturating_sub(page),
        KeyCode::PageDown => index.saturating_add(page).min(max),
        KeyCode::Home => 0,
        KeyCode::End => max,
        _ => index,
    }
}

pub(crate) fn scroll(
    state: &mut AppState,
    position: ratatui::layout::Position,
    lines: i32,
) -> bool {
    let layout = state.console_layout();
    let Some(console) = state.console.as_mut() else {
        return false;
    };
    if layout == ConsoleLayout::Off
        || console.details_tab != DetailsTab::Review
        || !console
            .details_area
            .is_some_and(|area| area.contains(position))
    {
        return false;
    }
    let review = &mut console.review;
    if let Some(diff) = &mut review.diff {
        let max = diff
            .lines
            .as_ref()
            .map_or(0, |lines| lines.len().saturating_sub(review.page_height));
        diff.scroll = diff.scroll.saturating_add_signed(lines as isize).min(max);
    } else if let ReviewState::Ready(snapshot) = &review.state {
        review.selected = review
            .selected
            .saturating_add_signed((lines / 3) as isize)
            .min(snapshot.files.len().saturating_sub(1));
    }
    true
}
