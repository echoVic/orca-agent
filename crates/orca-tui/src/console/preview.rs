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
    recoverable_storage_message, session_catalog_identity,
};
use crate::theme::Theme;
use crate::transcript_state::ChatMessage;
use crate::transcript_view::{TranscriptRenderCache, TranscriptRenderContext, viewport_paragraph};
use crate::types::AppState;

const CACHE_CAPACITY: usize = 8;
const MAX_MESSAGES: usize = 200;
const MAX_TEXT_BYTES: usize = 16 * 1024 * 1024;
const MAX_MESSAGE_BYTES: usize = 64 * 1024;
const LAYOUT_BYTES_PER_FRAME: usize = 128 * 1024;
const LAYOUT_MESSAGES_PER_FRAME: usize = 16;

#[doc(hidden)]
#[derive(Debug, Clone, Default)]
pub struct PreviewHistory {
    messages: VecDeque<ChatMessage>,
    text_bytes: usize,
    omitted: bool,
}

impl FromIterator<ChatMessage> for PreviewHistory {
    fn from_iter<T: IntoIterator<Item = ChatMessage>>(iter: T) -> Self {
        let mut history = Self::default();
        for message in iter {
            let mut message = match message {
                ChatMessage::Image(image) => ChatMessage::System {
                    text: image.label,
                    expanded: false,
                },
                message => message,
            };
            let size = message_text_bytes(&message);
            let text = match &message {
                ChatMessage::Assistant(text)
                | ChatMessage::AssistantChunk { text, .. }
                | ChatMessage::ProposedPlan(text) => Some(text),
                _ => None,
            };
            if size > MAX_MESSAGE_BYTES || text.is_some_and(|text| text.lines().nth(512).is_some())
            {
                message = ChatMessage::System {
                    text: "This message is too large to show in the preview.".into(),
                    expanded: false,
                };
            }
            history.text_bytes += message_text_bytes(&message);
            history.messages.push_back(message);
            while history.messages.len() > MAX_MESSAGES || history.text_bytes > MAX_TEXT_BYTES {
                let removed = history.messages.pop_front().expect("over budget");
                history.text_bytes -= message_text_bytes(&removed);
                history.omitted = true;
            }
        }
        history
    }
}

fn message_text_bytes(message: &ChatMessage) -> usize {
    let optional = |text: &Option<String>| text.as_ref().map_or(0, String::len);
    match message {
        ChatMessage::User(text)
        | ChatMessage::Assistant(text)
        | ChatMessage::Error(text)
        | ChatMessage::ProposedPlan(text)
        | ChatMessage::Reasoning { text, .. }
        | ChatMessage::AssistantChunk { text, .. }
        | ChatMessage::System { text, .. } => text.len(),
        ChatMessage::Delivery(delivery) => delivery.label.len() + optional(&delivery.body),
        ChatMessage::ToolCall {
            id,
            name,
            status,
            target,
            output,
            diff,
            kind,
            ..
        } => {
            id.len()
                + name.len()
                + status.len()
                + optional(target)
                + optional(output)
                + optional(diff)
                + optional(kind)
        }
        ChatMessage::PlanUpdate { explanation, plan } => {
            optional(explanation) + plan.iter().map(|item| item.step.len()).sum::<usize>()
        }
        ChatMessage::Image(image) => {
            image.label.len()
                + image.media_type.len()
                + optional(&image.source_name)
                + image.encoded.as_ref().map_or(0, |bytes| bytes.len())
        }
        ChatMessage::Diagnostic(diagnostic) => diagnostic.detail().len(),
        ChatMessage::AssistantCutShort(_) => 0,
    }
}
static NEXT_PREVIEW_ID: AtomicU64 = AtomicU64::new(1);

#[derive(Eq, PartialEq)]
struct PreviewKey {
    session_id: String,
    updated_at: chrono::DateTime<chrono::Utc>,
}

pub(crate) struct ConversationPreview {
    key: PreviewKey,
    other_project: Option<String>,
    overview_session_id: String,
    pub(crate) saved_agent: bool,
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
    pub(crate) fn identity(&self) -> Option<u64> {
        self.active.as_ref().map(|preview| preview.token)
    }

    #[cfg(test)]
    pub(crate) fn laid_out_messages(&self) -> usize {
        match self.active.as_ref().map(|preview| &preview.body) {
            Some(PreviewBody::Ready(ready)) => ready.cache.populated_len(),
            _ => 0,
        }
    }

    pub(crate) fn needs_layout(&self) -> bool {
        self.area.is_some() && self.active.as_ref().is_some_and(|preview| {
            matches!(&preview.body, PreviewBody::Ready(ready) if ready.prepared_messages < ready.messages.len())
        })
    }

    pub(super) fn clear(&mut self) {
        if let Some(mut preview) = self.active.take()
            && let PreviewBody::Ready(ready) = &mut preview.body
        {
            ready.cache = TranscriptRenderCache::default();
            ready.prepared_messages = 0;
            self.finished.push_front((preview.key, preview.body));
            self.trim_cache(0, CACHE_CAPACITY);
        }
        self.area = None;
    }

    fn trim_cache(&mut self, active_bytes: usize, max_entries: usize) {
        self.finished.truncate(max_entries);
        let mut bytes = active_bytes
            + self
                .finished
                .iter()
                .map(|(_, body)| body.text_bytes())
                .sum::<usize>();
        while bytes > MAX_TEXT_BYTES {
            let (_, evicted) = self.finished.pop_back().expect("over budget");
            bytes -= evicted.text_bytes();
        }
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

impl PreviewBody {
    fn text_bytes(&self) -> usize {
        match self {
            Self::Ready(ready) => ready.text_bytes,
            Self::Failed(_) | Self::Loading => 0,
        }
    }
}

struct ReadyPreview {
    messages: Vec<ChatMessage>,
    text_bytes: usize,
    omitted: bool,
    revisions: Vec<u64>,
    cache: TranscriptRenderCache,
    prepared_messages: usize,
    scroll: usize,
}

fn selected_summary(state: &AppState) -> Option<(std::sync::Arc<SessionSummary>, bool)> {
    let console = state.console.as_ref()?;
    if console
        .threads
        .search
        .as_ref()
        .is_some_and(|search| !search.preview_requested)
    {
        return None;
    }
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
            ..
        } => summary.clone(),
        _ => return None,
    };
    let current_project = console
        .threads
        .visible_catalog()?
        .is_project(&summary, &state.workspace_path);
    Some((summary, current_project))
}

pub(crate) fn is_previewing(state: &AppState, summary: &SessionSummary) -> bool {
    state
        .console
        .as_ref()
        .and_then(|console| console.preview.active.as_ref())
        .is_some_and(|preview| {
            preview.key.session_id == session_catalog_identity(summary)
                && preview.key.updated_at == summary.updated_at
        })
}

pub(crate) fn overview_session_id(state: &AppState) -> Option<&str> {
    let active = state.console.as_ref()?.preview.active.as_ref()?;
    Some(&active.overview_session_id)
}

pub(crate) fn saved_agent_open(state: &AppState) -> bool {
    state.console_layout() != ConsoleLayout::Off
        && state
            .console
            .as_ref()
            .and_then(|console| console.preview.active.as_ref())
            .is_some_and(|preview| preview.saved_agent)
}

pub(crate) fn close_saved_agent(state: &mut AppState) -> bool {
    if !saved_agent_open(state) {
        return false;
    }
    let console = state.console.as_mut().unwrap();
    console.preview.clear();
    true
}

pub(crate) fn sync_preview(state: &mut AppState) {
    let Some(console) = state.console.as_ref() else {
        return;
    };
    if state.blocking_layer().is_none()
        && (console.focus == ConsoleFocus::Details
            || (console.focus == ConsoleFocus::Center
                && (saved_agent_open(state)
                    || console
                        .threads
                        .opened_result
                        .as_ref()
                        .is_some_and(|opened| is_previewing(state, &opened.summary)))))
        && console.preview.active.is_some()
    {
        start_pending(state);
        return;
    }
    if let Some((summary, current)) = selected_summary(state) {
        let saved_agent = summary.is_child_thread();
        open_preview(
            state,
            &summary,
            (!current).then(|| summary.cwd.clone()),
            saved_agent,
        );
    } else {
        state.console.as_mut().unwrap().preview.clear();
    }
}

pub(crate) fn open_saved_agent(state: &mut AppState, summary: &SessionSummary) {
    open_preview(state, summary, None, true);
}

pub(crate) fn open_search_preview(
    state: &mut AppState,
    summary: &SessionSummary,
    saved_agent: bool,
) {
    let other_project = state
        .console
        .as_ref()
        .and_then(|console| console.threads.visible_catalog())
        .filter(|catalog| !catalog.is_project(summary, &state.workspace_path))
        .map(|_| summary.cwd.clone());
    open_preview(state, summary, other_project, saved_agent);
}

fn open_preview(
    state: &mut AppState,
    summary: &SessionSummary,
    other_project: Option<String>,
    saved_agent: bool,
) {
    super::overview::close_shell_output(state);
    let key = PreviewKey {
        session_id: session_catalog_identity(summary).to_owned(),
        updated_at: summary.updated_at,
    };
    let previews = &mut state.console.as_mut().unwrap().preview;
    if previews
        .active
        .as_ref()
        .is_some_and(|preview| preview.key == key)
    {
        start_pending(state);
        return;
    }
    // Taking a cached entry first leaves room to retain the preview being closed.
    let cached = previews.take_finished(&key);
    previews.clear();
    let body = cached.unwrap_or(PreviewBody::Loading);
    if matches!(body, PreviewBody::Ready(_)) {
        previews.trim_cache(body.text_bytes(), CACHE_CAPACITY - 1);
    }
    previews.active = Some(ConversationPreview {
        key,
        overview_session_id: if saved_agent {
            summary.parent_id.as_ref().unwrap_or(&summary.session_id)
        } else {
            &summary.session_id
        }
        .clone(),
        other_project,
        saved_agent,
        token: NEXT_PREVIEW_ID.fetch_add(1, Ordering::Relaxed),
        body,
        notice: None,
    });
    start_pending(state);
}

fn start_pending(state: &mut AppState) {
    if state.preview_load.is_some() {
        return;
    }
    if let Some(preview) = state
        .console
        .as_mut()
        .and_then(|console| console.preview.active.as_mut())
        && matches!(preview.body, PreviewBody::Loading)
        && let Some(event_tx) = state.console_event_tx.clone()
    {
        match spawn_preview_load(preview.key.session_id.clone(), preview.token, event_tx) {
            Ok(true) => state.preview_load = Some(preview.token),
            Ok(false) => {}
            Err(error) => {
                preview.body = PreviewBody::Failed(format!(
                    "Could not start the conversation preview: {error}"
                ))
            }
        }
    }
}

fn spawn_preview_load(
    session_id: String,
    token: u64,
    event_tx: Sender<TuiEvent>,
) -> std::io::Result<bool> {
    #[cfg(test)]
    let Some(loader) = TEST_LOADER.with_borrow(Clone::clone) else {
        return Ok(false);
    };
    #[cfg(not(test))]
    let loader = load_preview_rows;
    std::thread::Builder::new()
        .name("orca-tui-conversation-preview".into())
        .spawn(move || {
            let result = loader(&session_id);
            #[cfg(test)]
            let result = result.map(|messages| messages.into_iter().collect());
            let _ = event_tx.send(TuiEvent::ConversationPreviewLoaded {
                session_id,
                token,
                result,
            });
        })?;
    Ok(true)
}

fn load_preview_rows(selector: &str) -> Result<PreviewHistory, String> {
    const MAX_DECODED_BYTES: u64 = 64 * 1024 * 1024;
    let saved = orca_runtime::surface::RuntimeSurfaceHostHandle::load_saved_session_preview(
        selector,
        MAX_DECODED_BYTES,
    )
    .map_err(|error| format!("Could not load saved conversation {selector}: {error}"))?
    .ok_or("This conversation is too large to preview.")?;
    Ok(crate::hosted_session::HistoryReplay::default()
        .convert_transcript(
            saved.messages,
            saved
                .deliveries
                .into_iter()
                .map(|entry| (entry.message, entry.delivery)),
        )
        .into_iter()
        .collect())
}

pub(crate) fn apply_loaded(
    state: &mut AppState,
    session_id: &str,
    token: u64,
    result: Result<PreviewHistory, String>,
) {
    if state.preview_load != Some(token) {
        return;
    }
    state.preview_load = None;
    if let Some(previews) = state.console.as_mut().map(|console| &mut console.preview)
        && let Some(preview) = previews.active.as_mut()
        && preview.token == token
        && preview.key.session_id == session_id
        && matches!(preview.body, PreviewBody::Loading)
    {
        preview.body = match result {
            Ok(history) => PreviewBody::Ready(Box::new(ReadyPreview {
                revisions: vec![0; history.messages.len()],
                messages: history.messages.into(),
                text_bytes: history.text_bytes,
                omitted: history.omitted,
                cache: TranscriptRenderCache::default(),
                prepared_messages: 0,
                scroll: 0,
            })),
            Err(error) => PreviewBody::Failed(error),
        };
        let bytes = preview.body.text_bytes();
        previews.trim_cache(bytes, CACHE_CAPACITY - 1);
    }
    start_pending(state);
}

pub(crate) fn preview_banner(other_project: Option<&str>) -> String {
    other_project.map_or_else(
        || "Preview · Enter to switch".into(),
        |path| {
            let display = crate::display_text::path_for_display(std::path::Path::new(path));
            format!("Preview · Open Orca in {display} to work there")
        },
    )
}

pub(super) const MAIN_BUSY_NOTICE: &str = "Finish or stop the current turn first.";

pub(crate) fn resume_selected(state: &mut AppState, action_tx: &Sender<UserAction>) {
    let Some((summary, current_project)) = selected_summary(state) else {
        return;
    };
    if summary.is_child_thread() {
        return;
    }
    let notice = if !current_project {
        Some(preview_banner(Some(&summary.cwd)))
    } else if !state.main_can_take_action() {
        Some(MAIN_BUSY_NOTICE.to_owned())
    } else if !available_session_actions_with_health(
        state.current_session_id(),
        &summary.session_id,
        summary.health,
    )
    .contains(&SessionPickerAction::Resume)
    {
        Some(blocked_storage_message(&summary))
    } else {
        let session_id = session_catalog_identity(&summary).to_owned();
        if summary.health == orca_runtime::history::StoredSessionHealth::RecoverableTail {
            state.push_action_receipt(&recoverable_storage_message(&summary, "Resume"));
        }
        state.console.as_mut().unwrap().focus = ConsoleFocus::Center;
        sync_preview(state);
        let action = UserAction::ResumeSavedSession { session_id };
        state.enter_running_for_command(&action);
        if state.conversation_target().task_id().is_some() {
            let _ = action_tx.send(UserAction::ReturnToParentThread);
        } else if state.side_conversation_visible {
            let _ = action_tx.send(UserAction::CloseSideConversation);
        }
        let _ = action_tx.send(action);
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
    let banner = if preview.saved_agent {
        "Preview · Agent conversation, read only".into()
    } else {
        preview_banner(preview.other_project.as_deref())
    };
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
            if ready.omitted {
                draw_line(
                    frame,
                    body,
                    theme,
                    "Earlier messages are not shown in the preview.",
                );
                body.y += 1;
                body.height = body.height.saturating_sub(1);
            }
            let width = usize::from(body.width);
            let height = usize::from(body.height);
            let mut budget = LAYOUT_BYTES_PER_FRAME;
            for message in ready
                .messages
                .iter()
                .skip(ready.prepared_messages)
                .take(LAYOUT_MESSAGES_PER_FRAME)
            {
                let Some(remaining) = budget.checked_sub(message_text_bytes(message)) else {
                    break;
                };
                budget = remaining;
                ready.prepared_messages += 1;
            }
            let messages = &ready.messages[..ready.prepared_messages];
            let outcome =
                ready.cache.prepare(
                    messages,
                    &ready.revisions[..ready.prepared_messages],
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
    fn preview_keeps_only_the_placeholder_for_an_inline_image() {
        let history: PreviewHistory = [ChatMessage::Image(crate::composer_images::TuiImage {
            label: "[Image #1]".into(),
            media_type: "image/png".into(),
            encoded: Some(vec![1, 2, 3].into()),
            width: 1,
            height: 1,
            source_name: None,
        })]
        .into_iter()
        .collect();
        assert!(matches!(
            history.messages.front(),
            Some(ChatMessage::System { text, .. }) if text == "[Image #1]"
        ));
    }

    #[test]
    fn preview_cache_evicts_through_apply_loaded_by_recency_and_text_bytes() {
        let mut state = AppState::new(
            crossbeam_channel::unbounded().0,
            "test".into(),
            "mock".into(),
            "/tmp".into(),
        );
        state.console = Some(Default::default());
        let open =
            |state: &mut AppState, index: usize, bytes: usize| {
                let session_id = index.to_string();
                let key = PreviewKey {
                    session_id: session_id.clone(),
                    updated_at: chrono::DateTime::UNIX_EPOCH,
                };
                let previews = &mut state.console.as_mut().unwrap().preview;
                let cached = previews.take_finished(&key);
                let was_cached = cached.is_some();
                previews.clear();
                previews.active = Some(ConversationPreview {
                    key,
                    overview_session_id: session_id.clone(),
                    other_project: None,
                    saved_agent: false,
                    token: 1,
                    body: cached.unwrap_or(PreviewBody::Loading),
                    notice: None,
                });
                if !was_cached {
                    state.preview_load = Some(1);
                    apply_loaded(
                        state,
                        &session_id,
                        1,
                        Ok((0..bytes.div_ceil(MAX_MESSAGE_BYTES))
                            .map(|index| {
                                ChatMessage::Assistant("x".repeat(
                                    (bytes - index * MAX_MESSAGE_BYTES).min(MAX_MESSAGE_BYTES),
                                ))
                            })
                            .collect()),
                    );
                }
                was_cached
            };
        for index in 0..8 {
            assert!(!open(&mut state, index, 1));
        }
        assert!(open(&mut state, 0, 1));
        assert!(!open(&mut state, 8, 1));
        assert!(open(&mut state, 0, 1));
        assert!(!open(&mut state, 1, 1));
        assert!(!open(&mut state, 9, 190 * MAX_MESSAGE_BYTES));
        assert!(!open(&mut state, 10, 190 * MAX_MESSAGE_BYTES));
        assert!(!open(&mut state, 9, 1));
    }

    #[test]
    fn preview_bounds_a_single_oversized_markdown_message_before_rendering() {
        let history: PreviewHistory = [ChatMessage::Assistant("# Section\n".repeat(200_000))]
            .into_iter()
            .collect();
        let message = history.messages.front().unwrap();
        assert!(message_text_bytes(message) <= 64 * 1024);
        assert!(matches!(message, ChatMessage::System { text, .. } if text.contains("too large")));
    }

    #[test]
    fn preview_first_paint_cache_cannot_lay_out_more_than_two_hundred_messages() {
        let history: PreviewHistory = (0..201)
            .map(|index| ChatMessage::User(index.to_string()))
            .collect();
        assert!(history.omitted);
        assert_eq!(history.messages.len(), MAX_MESSAGES);
        assert!(matches!(history.messages.front(), Some(ChatMessage::User(text)) if text == "1"));
    }
}

#[cfg(test)]
#[test]
fn saved_threads_preview_projects_delivery_rows_by_message_index() {
    use crate::test_support::{
        DELIVERY_REPORT_NOTICE, append_saved_delivery, delivery, isolate_orca_home,
    };
    use orca_core::conversation::Message;
    use orca_runtime::{
        history, runtime_host::ALARM_WAKE_PROMPT, schedules::delivery::DeliveryKind,
    };
    let home = isolate_orca_home();
    let mut writer =
        history::SessionWriter::start(home.path(), "mock", None, "Threads preview").unwrap();
    writer.enter_turn(orca_core::thread_identity::TurnId::new());
    let saved = history::list_sessions(1).unwrap().remove(0);
    let mut report = delivery("r1", "Report one", None);
    report.surface_seq = Some(100);
    append_saved_delivery(&saved.path, &report, DELIVERY_REPORT_NOTICE);
    writer
        .append_message(&Message::user("between".into()))
        .unwrap();
    let mut alarm = delivery("a1", "Alarm due: check CI", None);
    alarm.kind = DeliveryKind::Alarm;
    append_saved_delivery(&saved.path, &alarm, "<alarm>check CI</alarm>");
    writer
        .append_message(&Message::user(ALARM_WAKE_PROMPT.into()))
        .unwrap();
    append_saved_delivery(
        &saved.path,
        &delivery("r2", "Report two", None),
        DELIVERY_REPORT_NOTICE,
    );
    let rows = load_preview_rows(&saved.session_id).unwrap();
    assert!(
        matches!(rows.messages.iter().collect::<Vec<_>>().as_slice(), [ChatMessage::Delivery(one), ChatMessage::User(text), ChatMessage::Delivery(alarm), ChatMessage::Delivery(two)] if one.label == "Report one" && one.body.as_deref() == Some("Findings") && text == "between" && alarm.label == "Alarm due: check CI" && two.label == "Report two"),
        "{rows:?}"
    );
}
