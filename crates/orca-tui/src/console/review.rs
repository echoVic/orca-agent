mod git;

use std::path::Path;
use std::sync::Arc;

use crossterm::event::{KeyCode, KeyEvent};
use ratatui::{Frame, layout::Rect, text::Line, widgets::Paragraph};

use super::{ConsoleFocus, ConsoleLayout, DetailsTab};
use crate::chrome;
use crate::protocol::TuiEvent;
use crate::theme::Theme;
use crate::types::AppState;
use crate::workspace_status::GitIdentity;
use git::{git, read_diff, read_snapshot};

#[derive(Clone, Debug)]
pub struct ReviewSnapshot {
    pub(crate) branch: Option<GitIdentity>,
    pub(crate) files: Vec<ReviewFile>,
    pub(crate) more_files: usize,
    pub(crate) partial_status: bool,
    pub(crate) partial_stats: bool,
    pub(crate) insertions: usize,
    pub(crate) deletions: usize,
}

#[derive(Clone, Debug)]
pub(crate) struct ReviewFile {
    pub path: String,
    pub status: ReviewStatus,
    pub insertions: usize,
    pub deletions: usize,
    pub binary: bool,
    unreadable: bool,
    valid_path: bool,
    workspace_root: Option<Arc<git::WorkspaceRoot>>,
    previous_path: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ReviewStatus {
    Modified,
    Added,
    Deleted,
    Renamed,
    Untracked,
}

impl ReviewStatus {
    fn from_status(code: &[u8]) -> Self {
        if code == b"??" {
            Self::Untracked
        } else if code.contains(&b'R') || code.contains(&b'C') {
            Self::Renamed
        } else if code.contains(&b'A') {
            Self::Added
        } else if code.contains(&b'D') {
            Self::Deleted
        } else {
            Self::Modified
        }
    }

    fn letter(self) -> char {
        match self {
            Self::Modified => 'M',
            Self::Added => 'A',
            Self::Deleted => 'D',
            Self::Renamed => 'R',
            Self::Untracked => '?',
        }
    }
}

#[derive(Default)]
pub(crate) enum ReviewState {
    #[default]
    NotLoaded,
    Loading,
    NotARepository,
    Ready(ReviewSnapshot),
    Failed(String),
}

#[derive(Default)]
pub(crate) struct Review {
    pub state: ReviewState,
    pub last_stats: Option<(usize, usize, bool)>,
    selected: usize,
    list_scroll: usize,
    diff: Option<DiffView>,
    snapshot_requested: bool,
    pending: Option<u64>,
    page_height: usize,
    #[cfg(test)]
    fixture_diff: Option<String>,
}

struct DiffView {
    file: ReviewFile,
    result: Option<Result<String, String>>,
    lines: Option<Vec<Line<'static>>>,
    width: u16,
    scroll: usize,
    requested: bool,
    refreshing: bool,
}

impl DiffView {
    fn pending(file: ReviewFile) -> Self {
        Self {
            file,
            result: None,
            lines: None,
            width: 0,
            scroll: 0,
            requested: true,
            refreshing: false,
        }
    }
}

static NEXT_REVIEW_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

pub(crate) fn refresh(state: &mut AppState) {
    if let Some(console) = state.console.as_mut() {
        console.review.snapshot_requested = true;
        start_work(state);
    }
}

fn start_work(state: &mut AppState) {
    #[cfg(test)]
    if !TEST_WORKER.get() {
        return;
    }
    if state.review_work.is_some() {
        return;
    }
    let Some(review) = state.console.as_mut().map(|console| &mut console.review) else {
        return;
    };
    let Some(events) = state.console_event_tx.clone() else {
        return;
    };
    let file = review
        .diff
        .as_mut()
        .filter(|diff| diff.requested)
        .map(|diff| {
            diff.requested = false;
            diff.file.clone()
        });
    if file.is_none() {
        if !std::mem::take(&mut review.snapshot_requested) {
            return;
        }
        if !matches!(review.state, ReviewState::Ready(_)) {
            review.state = ReviewState::Loading;
        }
    }
    let token = NEXT_REVIEW_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let workspace = state.workspace_path.clone();
    let diff_request = file.is_some();
    match std::thread::Builder::new()
        .name("orca-tui-review".into())
        .spawn(move || {
            let workspace = Path::new(&workspace);
            let event = match file {
                Some(file) => TuiEvent::ReviewDiffLoaded {
                    token,
                    result: read_diff(workspace, &file, git),
                    path: file.path,
                },
                None => TuiEvent::ReviewLoaded {
                    token,
                    result: read_snapshot(workspace, git).map(|snapshot| snapshot.map(Box::new)),
                },
            };
            let _ = events.send(event);
        }) {
        Ok(_) => {
            state.review_work = Some(token);
            review.pending = Some(token);
        }
        Err(error) => {
            let error = format!("Could not start working-tree review: {error}");
            if diff_request {
                if let Some(diff) = review.diff.as_mut() {
                    diff.result = Some(Err(error));
                }
            } else {
                review.state = ReviewState::Failed(error);
            }
        }
    }
}

pub(crate) fn apply_snapshot(
    state: &mut AppState,
    token: u64,
    result: Result<Option<Box<ReviewSnapshot>>, String>,
) {
    if state.review_work != Some(token) {
        return;
    }
    state.review_work = None;
    if let Some(review) = state.console.as_mut().map(|console| &mut console.review)
        && review.pending.take() == Some(token)
    {
        let refreshing_diff = review
            .diff
            .take_if(|diff| diff.refreshing && !review.snapshot_requested);
        match result {
            Ok(Some(snapshot)) => {
                let selected_file = match &review.state {
                    ReviewState::Ready(previous) => previous.files.get(review.selected),
                    _ => None,
                };
                review.selected = selected_file
                    .and_then(|selected| matching_file(&snapshot.files, selected))
                    .unwrap_or_else(|| review.selected.min(snapshot.files.len().saturating_sub(1)));
                if let Some(diff) = refreshing_diff
                    && let Some(index) = matching_file(&snapshot.files, &diff.file)
                {
                    review.selected = index;
                    review.diff = Some(DiffView::pending(snapshot.files[index].clone()));
                }
                state.workspace_git.clone_from(&snapshot.branch);
                review.last_stats = Some((
                    snapshot.insertions,
                    snapshot.deletions,
                    snapshot.partial_stats,
                ));
                review.state = ReviewState::Ready(*snapshot);
            }
            Ok(None) => {
                state.workspace_git = None;
                review.last_stats = None;
                review.state = ReviewState::NotARepository;
            }
            Err(error) => review.state = ReviewState::Failed(error),
        }
    }
    start_work(state);
}

fn matching_file(files: &[ReviewFile], previous: &ReviewFile) -> Option<usize> {
    let mut same_path = files
        .iter()
        .enumerate()
        .filter(|(_, file)| file.path == previous.path);
    let (first, file) = same_path.next()?;
    if file.status == previous.status {
        return Some(first);
    }
    let Some(second) = same_path.next() else {
        return Some(first);
    };
    std::iter::once(second)
        .chain(same_path)
        .find_map(|(index, file)| (file.status == previous.status).then_some(index))
}

pub(crate) fn apply_diff(
    state: &mut AppState,
    token: u64,
    path: &str,
    result: Result<String, String>,
) {
    if state.review_work != Some(token) {
        return;
    }
    state.review_work = None;
    if let Some(review) = state.console.as_mut().map(|console| &mut console.review)
        && review.pending.take() == Some(token)
        && let Some(diff) = review
            .diff
            .as_mut()
            .filter(|diff| diff.file.path == path && !diff.requested && !diff.refreshing)
    {
        diff.result = Some(result);
    }
    start_work(state);
}

pub(crate) fn escape(state: &mut AppState) -> bool {
    let Some(console) = state.console.as_mut() else {
        return false;
    };
    console.focus == ConsoleFocus::Details
        && console.details_tab == DetailsTab::Review
        && console.review.diff.take().is_some()
}

pub(crate) fn handle_key(state: &mut AppState, key: KeyEvent) {
    if !key.modifiers.is_empty() {
        return;
    }
    if key.code == KeyCode::Char('r') {
        if let Some(diff) = state
            .console
            .as_mut()
            .and_then(|console| console.review.diff.as_mut())
        {
            diff.result = None;
            diff.lines = None;
            diff.requested = false;
            diff.refreshing = true;
        }
        refresh(state);
        return;
    }
    let review = &mut state.console.as_mut().unwrap().review;
    let page = review.page_height.max(1);
    if let Some(diff) = review.diff.as_mut() {
        let limit = diff
            .lines
            .as_ref()
            .map_or(0, |lines| lines.len().saturating_sub(page));
        diff.scroll = move_index(diff.scroll, key.code, page, limit);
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
            let diff = match &review.fixture_diff {
                Some(text) => DiffView {
                    result: Some(Ok(text.clone())),
                    requested: false,
                    ..diff
                },
                None => diff,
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

pub(crate) fn render_review(frame: &mut Frame, area: Rect, review: &mut Review, theme: &Theme) {
    if area.is_empty() || matches!(review.state, ReviewState::NotLoaded) {
        return;
    }
    let hint_row = area.bottom() - 1;
    let mut body = Rect {
        height: area.height.saturating_sub(1),
        ..area
    };
    let mut hints = vec!["R to refresh"];
    if let Some(diff) = &mut review.diff {
        frame.render_widget(
            Line::styled(
                chrome::truncate_renderer_width(
                    &crate::command_surface::single_line(&diff.file.path),
                    usize::from(body.width),
                ),
                theme.accent_style(),
            ),
            Rect {
                height: body.height.min(1),
                ..body
            },
        );
        body.y += 1;
        body.height = body.height.saturating_sub(1);
        review.page_height = usize::from(body.height);
        if diff.width != body.width {
            diff.width = body.width;
            diff.lines = None;
        }
        let lines = diff.lines.get_or_insert_with(|| {
            let lines = match &diff.result {
                Some(Ok(text)) if text.is_empty() => vec![Line::styled(
                    "No line changes for this file.",
                    theme.muted_style(),
                )],
                Some(Ok(text)) => crate::diff_highlight::render_review_diff(text, theme),
                Some(Err(error)) => vec![Line::styled(error.clone(), theme.muted_style())],
                None => Vec::new(),
            };
            lines
                .into_iter()
                .flat_map(|line| crate::transcript_view::wrap_styled_line(line, body.width))
                .collect()
        });
        if diff.result.is_none() {
            diff.lines = None;
            frame.render_widget(Line::styled("Loading diff…", theme.muted_style()), body);
        } else {
            let first = diff
                .scroll
                .min(lines.len().saturating_sub(review.page_height));
            diff.scroll = first;
            let visible = lines
                .iter()
                .skip(first)
                .take(review.page_height)
                .cloned()
                .collect::<Vec<_>>();
            frame.render_widget(Paragraph::new(visible), body);
        }
        hints = vec!["PgUp/PgDn to scroll", "Esc to return"];
    } else if let ReviewState::Ready(snapshot) = &review.state
        && !snapshot.files.is_empty()
    {
        let more = (snapshot.more_files > 0 || snapshot.partial_status) && body.height > 1;
        let page = usize::from(body.height.saturating_sub(u16::from(more)));
        review.page_height = page;
        review.list_scroll = review
            .list_scroll
            .min(review.selected)
            .max(review.selected.saturating_add(1).saturating_sub(page));
        let lines = snapshot
            .files
            .iter()
            .enumerate()
            .skip(review.list_scroll)
            .take(page)
            .map(|(index, file)| {
                let suffix = if file.unreadable {
                    "unreadable".into()
                } else if file.binary {
                    "binary".into()
                } else {
                    format!("+{} −{}", file.insertions, file.deletions)
                };
                let title = format!(
                    "{} {}",
                    file.status.letter(),
                    crate::command_surface::single_line(&file.path)
                );
                let budget = usize::from(body.width).saturating_sub(suffix.chars().count() + 5);
                let title = format!(
                    "{} · {suffix}",
                    chrome::truncate_renderer_width(&title, budget)
                );
                chrome::item_lines(
                    theme,
                    index == review.selected,
                    None,
                    &title,
                    &[],
                    body.width,
                )[0]
                .clone()
            })
            .collect::<Vec<_>>();
        frame.render_widget(Paragraph::new(lines), body);
        if more {
            frame.render_widget(
                Line::styled(
                    if snapshot.partial_status {
                        let count =
                            crate::surfaces::usage_status::count(snapshot.more_files as u64);
                        if snapshot.more_files == 0 {
                            "… more files".into()
                        } else {
                            format!("… at least {count} more files")
                        }
                    } else {
                        format!(
                            "… {} more files",
                            crate::surfaces::usage_status::count(snapshot.more_files as u64)
                        )
                    },
                    theme.muted_style(),
                ),
                Rect::new(body.x, body.bottom() - 1, body.width, 1),
            );
        }
        hints.insert(0, "Enter to view diff");
    } else {
        let message = match &review.state {
            ReviewState::NotLoaded | ReviewState::Loading => "Loading working-tree changes…",
            ReviewState::NotARepository => "This folder is not a git repository.",
            ReviewState::Ready(_) => "No changes in the working tree.",
            ReviewState::Failed(error) => error,
        };
        frame.render_widget(
            Paragraph::new(message)
                .style(theme.muted_style())
                .wrap(ratatui::widgets::Wrap { trim: true }),
            body,
        );
    }
    let lines = chrome::hint_sentences(theme, area.width, &hints);
    frame.render_widget(
        Paragraph::new(lines),
        Rect::new(area.x, hint_row, area.width, 1),
    );
}

#[cfg(test)]
thread_local! {
    static TEST_WORKER: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

#[cfg(test)]
pub(crate) fn with_worker(run: impl FnOnce()) {
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            TEST_WORKER.set(false);
        }
    }
    TEST_WORKER.set(true);
    let _reset = Reset;
    run();
}

#[cfg(test)]
pub(crate) fn init_test_repository(workspace: &Path) -> bool {
    if !git(workspace, &["--version"]).is_ok_and(|output| output.success) {
        return false;
    }
    assert!(git(workspace, &["init", "-q"]).unwrap().success);
    true
}

#[cfg(test)]
pub(crate) fn fixture_snapshot(state: &mut AppState) {
    let hunk = "-old parser\n+new parser\n";
    let insertions = hunk.lines().filter(|line| line.starts_with('+')).count();
    let deletions = hunk.lines().filter(|line| line.starts_with('-')).count();
    let token = 1;
    state.review_work = Some(token);
    state.console.as_mut().unwrap().review.pending = Some(token);
    state.update(TuiEvent::ReviewLoaded {
        token,
        result: Ok(Some(Box::new(ReviewSnapshot {
            branch: Some(GitIdentity::Branch("review-demo".into())),
            files: vec![ReviewFile {
                path: "src/parser.rs".into(),
                status: ReviewStatus::Modified,
                insertions,
                deletions,
                binary: false,
                unreadable: false,
                valid_path: true,
                workspace_root: None,
                previous_path: None,
            }],
            more_files: 0,
            partial_status: false,
            partial_stats: false,
            insertions,
            deletions,
        }))),
    });
    state.console.as_mut().unwrap().review.fixture_diff = Some(format!(
        "diff --git a/src/parser.rs b/src/parser.rs\n--- a/src/parser.rs\n+++ b/src/parser.rs\n@@ -1 +1 @@\n{hunk}"
    ));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn review_refresh_keeps_the_selected_untracked_replacement() {
        use crossterm::event::KeyModifiers;
        use std::time::Duration;

        let directory = tempfile::tempdir().unwrap();
        let workspace = directory.path().canonicalize().unwrap();
        if !init_test_repository(&workspace) {
            return;
        }
        std::fs::write(workspace.join("notes.txt"), "original notes\n").unwrap();
        assert!(git(&workspace, &["add", "notes.txt"]).unwrap().success);
        assert!(
            git(
                &workspace,
                &[
                    "-c",
                    "user.name=Orca Test",
                    "-c",
                    "user.email=orca@example.invalid",
                    "-c",
                    "commit.gpgsign=false",
                    "commit",
                    "-qm",
                    "fixture",
                ],
            )
            .unwrap()
            .success
        );
        assert!(
            git(&workspace, &["rm", "--cached", "notes.txt"])
                .unwrap()
                .success
        );
        std::fs::write(workspace.join("notes.txt"), "replacement notes\n").unwrap();

        let mut state = AppState::new(
            crossbeam_channel::unbounded().0,
            "test".into(),
            "mock".into(),
            workspace.display().to_string(),
        );
        state.console = Some(Default::default());
        let (events, results) = crossbeam_channel::unbounded();
        state.console_event_tx = Some(events);
        let timeout = Duration::from_secs(4);
        with_worker(|| {
            refresh(&mut state);
            state.update(results.recv_timeout(timeout).unwrap());
            let ReviewState::Ready(snapshot) = &state.console.as_ref().unwrap().review.state else {
                panic!("expected the Review rows to be loaded");
            };
            let rows: Vec<_> = snapshot
                .files
                .iter()
                .map(|file| (file.path.as_str(), file.status))
                .collect();
            assert_eq!(
                rows,
                [
                    ("notes.txt", ReviewStatus::Deleted),
                    ("notes.txt", ReviewStatus::Untracked)
                ]
            );
            handle_key(&mut state, KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
            handle_key(
                &mut state,
                KeyEvent::new(KeyCode::Char('r'), KeyModifiers::NONE),
            );
            state.update(results.recv_timeout(timeout).unwrap());
            handle_key(
                &mut state,
                KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            );
            let TuiEvent::ReviewDiffLoaded { result, .. } = results.recv_timeout(timeout).unwrap()
            else {
                panic!("expected the selected diff");
            };
            let diff = result.unwrap();
            assert!(diff.contains("+replacement notes"), "{diff}");
        });
    }

    #[test]
    fn review_labels_a_file_that_disappears_after_listing_unreadable() {
        let directory = tempfile::tempdir().unwrap();
        let workspace = directory.path().canonicalize().unwrap();
        if !init_test_repository(&workspace) {
            return;
        }
        let file = workspace.join("todo.md");
        std::fs::write(&file, "Write the review\n").unwrap();
        let snapshot = read_snapshot(&workspace, |path, args| {
            let output = git(path, args)?;
            if args.first() == Some(&"status") {
                std::fs::remove_file(&file)?;
            }
            Ok(output)
        })
        .unwrap()
        .unwrap();
        assert!(snapshot.partial_stats);
        let mut review = Review {
            state: ReviewState::Ready(snapshot),
            ..Review::default()
        };
        let theme = Theme::named(orca_core::config::ThemeName::Dark);
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(60, 10)).unwrap();
        terminal
            .draw(|frame| render_review(frame, frame.area(), &mut review, &theme))
            .unwrap();
        let screen = terminal.backend().to_string();
        assert!(screen.contains("? todo.md · unreadable"), "{screen}");
    }

    #[test]
    fn review_renders_all_retained_lines_and_the_byte_limit_notice() {
        let theme = Theme::named(orca_core::config::ThemeName::Dark);
        let mut body = "--- a/file\n+++ b/file\n@@ -0,0 +1,151 @@\n".to_owned();
        body.extend((1..=150).map(|index| format!("+line {index}\n")));
        body.push_str(&format!(
            "+{} wrapping tail\n… diff truncated",
            "long ".repeat(20)
        ));
        let mut state = AppState::new(
            crossbeam_channel::unbounded().0,
            "test".into(),
            "mock".into(),
            "/tmp".into(),
        );
        state.console = Some(Default::default());
        fixture_snapshot(&mut state);
        let review = &mut state.console.as_mut().unwrap().review;
        review.fixture_diff = Some(body);
        handle_key(
            &mut state,
            KeyEvent::new(KeyCode::Enter, crossterm::event::KeyModifiers::NONE),
        );
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(40, 30)).unwrap();
        let mut draw = |state: &mut AppState| {
            terminal
                .draw(|frame| {
                    render_review(
                        frame,
                        frame.area(),
                        &mut state.console.as_mut().unwrap().review,
                        &theme,
                    )
                })
                .unwrap();
            terminal
                .backend()
                .buffer()
                .content()
                .chunks(40)
                .map(|row| row.iter().map(|cell| cell.symbol()).collect::<String>())
                .collect::<Vec<_>>()
                .join("\n")
        };
        assert!(!draw(&mut state).contains("line 150"));
        for _ in 0..7 {
            handle_key(
                &mut state,
                KeyEvent::new(KeyCode::PageDown, crossterm::event::KeyModifiers::NONE),
            );
        }
        let frame = draw(&mut state);
        assert!(
            frame.contains("line 150")
                && frame.contains("wrapping")
                && frame.lines().any(|line| line.trim() == "tail")
                && frame.contains("… diff truncated"),
            "{frame}"
        );
    }
}
