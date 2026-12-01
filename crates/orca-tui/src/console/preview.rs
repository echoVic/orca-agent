use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};

use crossbeam_channel::Sender;
use orca_runtime::history::SessionSummary;
use ratatui::{Frame, layout::Rect, text::Line};

use super::actions::side_has_focus;
use super::threads::{ThreadRow, thread_rows};
use super::{ConsoleFocus, ConsoleLayout};
use crate::protocol::{TuiEvent, UserAction};
use crate::session_picker_actions::{
    SessionPickerAction, available_session_actions_with_health, blocked_storage_message,
    recoverable_storage_message, session_selector,
};
use crate::theme::Theme;
use crate::transcript_state::ChatMessage;
use crate::transcript_view::{TranscriptRenderCache, TranscriptRenderContext, viewport_paragraph};
use crate::types::{AppState, AppStatus};

const CACHE_CAPACITY: usize = 8;
static NEXT_PREVIEW_ID: AtomicU64 = AtomicU64::new(1);

#[derive(Eq, PartialEq)]
struct PreviewKey {
    session_id: String,
    updated_at: chrono::DateTime<chrono::Utc>,
}

pub(crate) struct ConversationPreview {
    key: PreviewKey,
    other_project: Option<String>,
    token: u64,
    body: PreviewBody,
    notice: Option<String>,
}

#[derive(Default)]
pub(crate) struct PreviewState {
    pub active: Option<ConversationPreview>,
    pub area: Option<Rect>,
    finished: VecDeque<(PreviewKey, PreviewBody)>,
}

impl PreviewState {
    fn clear(&mut self) {
        if let Some(preview) = self.active.take()
            && !matches!(preview.body, PreviewBody::Loading)
        {
            self.finished.push_front((preview.key, preview.body));
            self.finished.truncate(CACHE_CAPACITY);
        }
        self.area = None;
    }

    fn take_finished(&mut self, key: &PreviewKey) -> Option<PreviewBody> {
        let index = self.finished.iter().position(|(cached, _)| cached == key)?;
        self.finished.remove(index).map(|(_, body)| body)
    }
}

enum PreviewBody {
    Loading,
    Ready(Box<ReadyPreview>),
    Failed(String),
}

struct ReadyPreview {
    messages: Vec<ChatMessage>,
    revisions: Vec<u64>,
    cache: TranscriptRenderCache,
    scroll: usize,
}

fn selected_summary(state: &AppState) -> Option<(&SessionSummary, bool)> {
    let console = state.console.as_ref()?;
    if console.focus != ConsoleFocus::Threads
        || !side_has_focus(state)
        || state.blocking_layer().is_some()
    {
        return None;
    }
    let rows = thread_rows(state, &console.threads);
    let summary = match rows.get(console.threads.selected_index(&rows)?)? {
        ThreadRow::Session {
            summary,
            current: false,
        }
        | ThreadRow::SavedChild { summary } => *summary,
        _ => return None,
    };
    let current_project = console
        .threads
        .catalog
        .as_ref()?
        .is_project(summary, &state.workspace_path);
    Some((summary, current_project))
}

pub(crate) fn sync_preview(state: &mut AppState) {
    let selected = selected_summary(state).map(|(summary, current)| {
        (
            PreviewKey {
                session_id: session_selector(summary),
                updated_at: summary.updated_at,
            },
            (!current).then(|| summary.cwd.clone()),
        )
    });
    let Some(console) = state.console.as_mut() else {
        return;
    };
    let previews = &mut console.preview;
    let Some((key, other_project)) = selected else {
        previews.clear();
        return;
    };
    if previews
        .active
        .as_ref()
        .is_some_and(|preview| preview.key == key)
    {
        return;
    }
    // Taking a cached entry first leaves room to retain the preview being closed.
    let cached = previews.take_finished(&key);
    previews.clear();
    let token = NEXT_PREVIEW_ID.fetch_add(1, Ordering::Relaxed);
    let body = cached.unwrap_or_else(|| {
        if let Some(event_tx) = state.console_event_tx.clone()
            && let Err(error) = spawn_preview_load(key.session_id.clone(), token, event_tx)
        {
            return PreviewBody::Failed(format!(
                "Could not start the conversation preview: {error}"
            ));
        }
        PreviewBody::Loading
    });
    previews.active = Some(ConversationPreview {
        key,
        other_project,
        token,
        body,
        notice: None,
    });
}

fn spawn_preview_load(
    session_id: String,
    token: u64,
    event_tx: Sender<TuiEvent>,
) -> std::io::Result<()> {
    #[cfg(test)]
    let Some(loader) = TEST_LOADER.with_borrow(Clone::clone) else {
        return Ok(());
    };
    #[cfg(not(test))]
    let loader = |selector: &str| {
        let saved = crate::hosted_session::load_saved_history_fallback(selector)?;
        let mut replay = crate::hosted_session::HistoryReplay::default();
        Ok(saved
            .messages
            .into_iter()
            .flat_map(|message| replay.convert(message))
            .collect())
    };
    std::thread::Builder::new()
        .name("orca-tui-conversation-preview".into())
        .spawn(move || {
            let result = loader(&session_id);
            let _ = event_tx.send(TuiEvent::ConversationPreviewLoaded {
                session_id,
                token,
                result,
            });
        })?;
    Ok(())
}

pub(crate) fn apply_loaded(
    state: &mut AppState,
    session_id: &str,
    token: u64,
    result: Result<Vec<ChatMessage>, String>,
) {
    if let Some(previews) = state.console.as_mut().map(|console| &mut console.preview)
        && let Some(preview) = previews.active.as_mut()
        && preview.token == token
        && preview.key.session_id == session_id
        && matches!(preview.body, PreviewBody::Loading)
    {
        previews.finished.truncate(CACHE_CAPACITY - 1);
        preview.body = match result {
            Ok(messages) => PreviewBody::Ready(Box::new(ReadyPreview {
                revisions: vec![0; messages.len()],
                messages,
                cache: TranscriptRenderCache::default(),
                scroll: 0,
            })),
            Err(error) => PreviewBody::Failed(error),
        };
    }
}

fn preview_banner(other_project: Option<&str>) -> String {
    other_project.map_or_else(
        || "Preview · Enter to switch".into(),
        |path| format!("Preview · Open Orca in {path} to work there"),
    )
}

pub(crate) fn resume_selected(state: &mut AppState, action_tx: &Sender<UserAction>) {
    let Some((summary, current_project)) = selected_summary(state) else {
        return;
    };
    let notice = if !current_project {
        Some(preview_banner(Some(&summary.cwd)))
    } else if state.status != AppStatus::Idle {
        Some("Finish or stop the current turn first.".to_owned())
    } else if !available_session_actions_with_health(
        state.current_session_id(),
        &summary.session_id,
        summary.health,
    )
    .contains(&SessionPickerAction::Resume)
    {
        Some(blocked_storage_message(summary))
    } else {
        let session_id = session_selector(summary);
        if summary.health == orca_runtime::history::StoredSessionHealth::RecoverableTail {
            state.push_action_receipt(&recoverable_storage_message(summary, "Resume"));
        }
        state.console.as_mut().unwrap().focus = ConsoleFocus::Center;
        sync_preview(state);
        state.enter_running();
        let _ = action_tx.send(UserAction::ResumeSavedSession { session_id });
        None
    };
    if let Some(notice) = notice
        && let Some(preview) = state
            .console
            .as_mut()
            .and_then(|console| console.preview.active.as_mut())
    {
        preview.notice = Some(notice);
    }
}

pub(crate) fn scroll(state: &mut AppState, lines: isize) -> bool {
    if state.console_layout() == ConsoleLayout::Off || state.blocking_layer().is_some() {
        return false;
    }
    let Some(preview) = state
        .console
        .as_mut()
        .and_then(|console| console.preview.active.as_mut())
    else {
        return false;
    };
    if let PreviewBody::Ready(ready) = &mut preview.body {
        ready.scroll = ready.scroll.saturating_add_signed(lines);
    }
    true
}

pub(crate) fn scroll_page(state: &mut AppState, upward: bool) -> bool {
    let height = state
        .console
        .as_ref()
        .and_then(|console| console.preview.area)
        .map(|area| area.height.saturating_sub(1).max(1));
    let Some(height) = height else {
        return false;
    };
    scroll(
        state,
        if upward {
            -(height as isize)
        } else {
            height as isize
        },
    )
}

pub(crate) fn render(frame: &mut Frame, area: Rect, state: &mut AppState, theme: &Theme) {
    let Some(previews) = state.console.as_mut().map(|console| &mut console.preview) else {
        return;
    };
    let Some(preview) = previews.active.as_mut() else {
        return;
    };
    if area.is_empty() {
        return;
    }
    previews.area = Some(area);
    let banner = preview_banner(preview.other_project.as_deref());
    let notice = preview.notice.as_deref().filter(|text| *text != banner);
    frame.render_widget(
        crate::chrome::preview_banner(theme, &banner, area.width),
        Rect { height: 1, ..area },
    );
    let mut body = Rect::new(area.x, area.y + 1, area.width, area.height - 1);
    if let Some(notice) = notice {
        draw_line(frame, body, theme, notice);
        body.y += 1;
        body.height = body.height.saturating_sub(1);
    }
    match &mut preview.body {
        PreviewBody::Loading => draw_line(frame, body, theme, "Loading conversation…"),
        PreviewBody::Failed(error) => draw_line(frame, body, theme, error),
        PreviewBody::Ready(ready) => {
            let width = usize::from(body.width);
            let height = usize::from(body.height);
            let messages = &ready.messages;
            let outcome =
                ready.cache.prepare(
                    messages,
                    &ready.revisions,
                    TranscriptRenderContext::new(theme, width, state.tick, false)
                        .with_reflow_window(0, ready.scroll, height),
                    |index, message, theme, width, tick, force_expand| {
                        let previous = index.checked_sub(1).and_then(|index| messages.get(index));
                        crate::ui::build_lines_for_message_after(
                            previous,
                            message,
                            theme,
                            width,
                            tick,
                            force_expand,
                            None,
                        )
                    },
                );
            let pending = outcome.adjusted_scroll.unwrap_or(ready.scroll);
            let viewport = ready.cache.viewport(0, pending, height);
            ready.scroll = viewport.scroll_offset;
            frame.render_widget(viewport_paragraph(viewport.lines), body);
        }
    }
}

fn draw_line(frame: &mut Frame, area: Rect, theme: &Theme, text: &str) {
    if area.is_empty() {
        return;
    }
    let text = crate::command_surface::single_line(text);
    frame.render_widget(
        Line::styled(
            crate::chrome::truncate_renderer_width(&text, usize::from(area.width)),
            theme.muted_style(),
        ),
        Rect { height: 1, ..area },
    );
}

#[cfg(test)]
type TestLoader = std::sync::Arc<dyn Fn(&str) -> Result<Vec<ChatMessage>, String> + Send + Sync>;

#[cfg(test)]
thread_local! {
    static TEST_LOADER: std::cell::RefCell<Option<TestLoader>> = const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
pub(crate) fn with_loader(
    loader: impl Fn(&str) -> Result<Vec<ChatMessage>, String> + Send + Sync + 'static,
    run: impl FnOnce(),
) {
    struct ClearLoader;
    impl Drop for ClearLoader {
        fn drop(&mut self) {
            TEST_LOADER.with_borrow_mut(|loader| *loader = None);
        }
    }
    TEST_LOADER.with_borrow_mut(|current| *current = Some(std::sync::Arc::new(loader)));
    let _clear = ClearLoader;
    run();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preview_cache_evicts_the_least_recently_used_finished_entry() {
        let mut previews = PreviewState::default();
        let key_for = |index: usize| PreviewKey {
            session_id: index.to_string(),
            updated_at: chrono::DateTime::UNIX_EPOCH,
        };
        let open = |previews: &mut PreviewState, index: usize| {
            let key = key_for(index);
            let body = previews.take_finished(&key);
            let was_cached = body.is_some();
            previews.clear();
            previews.finished.truncate(CACHE_CAPACITY - 1);
            previews.active = Some(ConversationPreview {
                key,
                other_project: None,
                token: 0,
                body: body.unwrap_or_else(|| PreviewBody::Failed(String::new())),
                notice: None,
            });
            was_cached
        };
        for index in 0..8 {
            assert!(!open(&mut previews, index));
        }
        assert!(open(&mut previews, 0));
        assert!(!open(&mut previews, 8));
        assert!(open(&mut previews, 0));
        assert!(previews.take_finished(&key_for(1)).is_none());
    }
}
