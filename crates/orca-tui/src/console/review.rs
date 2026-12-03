mod editor;
mod git;
mod hunks;

#[cfg(test)]
mod actions_tests;
#[cfg(test)]
mod push_tests;

use std::path::{Component, Path};
use std::sync::Arc;

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::{
    Frame,
    layout::Rect,
    text::{Line, Span},
    widgets::Paragraph,
};

use super::{ConsoleFocus, ConsoleLayout, DetailsTab};
use crate::chrome;
use crate::command_surface::{
    ConfirmAction, ConfirmRequest, FormField, FormFieldKind, SurfaceForm,
};
use crate::protocol::TuiEvent;
use crate::surfaces::SurfaceCommand;
use crate::theme::Theme;
use crate::types::AppState;
use crate::workspace_status::GitIdentity;
pub(crate) use editor::EditorCommand;
pub use git::ReviewDiff;
use git::{git, read_diff, read_snapshot};

#[derive(Clone, Debug)]
pub struct ReviewSnapshot {
    pub(crate) branch: Option<GitIdentity>,
    pub(crate) files: Vec<ReviewFile>,
    has_staged: bool,
    push: Result<PushTarget, String>,
    workspace_root: Option<Arc<git::WorkspaceRoot>>,
    pub(crate) more_files: usize,
    pub(crate) partial_status: bool,
    pub(crate) partial_stats: bool,
    pub(crate) insertions: usize,
    pub(crate) deletions: usize,
}

#[derive(Clone, Debug)]
struct PushTarget {
    tip: String,
    remote: String,
    branch: String,
    destination: String,
    ahead: Option<usize>,
    upstream: String,
    urls: Vec<String>,
}

pub(crate) struct PushConfirmation {
    target: PushTarget,
    root: Option<Arc<git::WorkspaceRoot>>,
    instance: u64,
    conversation: u64,
    workspace: String,
}

#[derive(Clone, Debug)]
pub(crate) struct ReviewFile {
    pub path: String,
    pub status: ReviewStatus,
    pub staged: bool,
    pub insertions: usize,
    pub deletions: usize,
    pub binary: bool,
    unreadable: bool,
    valid_path: bool,
    workspace_root: Option<Arc<git::WorkspaceRoot>>,
    previous_path: Option<String>,
}

impl ReviewFile {
    fn can_write(&self) -> bool {
        fn relative(path: &str) -> bool {
            !path.is_empty()
                && Path::new(path)
                    .components()
                    .all(|part| matches!(part, Component::Normal(_)))
        }
        self.valid_path
            && relative(&self.path)
            && (self.status != ReviewStatus::Renamed
                || self.previous_path.as_deref().is_some_and(relative))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ReviewStatus {
    Modified,
    Added,
    Deleted,
    Renamed,
    Copied,
    Unmerged,
    Untracked,
}

impl ReviewStatus {
    fn from_status(code: u8) -> Self {
        match code {
            b'R' => Self::Renamed,
            b'C' => Self::Copied,
            b'A' => Self::Added,
            b'D' => Self::Deleted,
            _ => Self::Modified,
        }
    }

    fn letter(self) -> char {
        match self {
            Self::Modified => 'M',
            Self::Added => 'A',
            Self::Deleted => 'D',
            Self::Renamed => 'R',
            Self::Copied => 'C',
            Self::Unmerged => 'U',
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
    instance: ReviewInstance,
    conversation: u64,
    pub last_stats: Option<(usize, usize, bool)>,
    selected: usize,
    list_scroll: usize,
    diff: Option<DiffView>,
    snapshot_requested: bool,
    refreshing_after_write: bool,
    pending: Option<u64>,
    page_height: usize,
    notice: Option<Result<String, String>>,
    commit: Option<CommitForm>,
    pending_comment: Option<PendingComment>,
    deadlines: git::Deadlines,
    #[cfg(test)]
    fixture_diff: Option<String>,
}

const REFRESH_NOTICE: &str = "Refreshing Review…";

const WAIT_NOTICE: &str = "Wait for the current git command to finish.";

#[derive(Clone, Copy, PartialEq, Eq)]
enum WriteReadiness {
    Ready,
    Working,
    Refreshing,
}

impl WriteReadiness {
    fn notice(self) -> Option<&'static str> {
        match self {
            Self::Ready => None,
            Self::Working => Some(WAIT_NOTICE),
            Self::Refreshing => Some(REFRESH_NOTICE),
        }
    }
}

struct CommitForm {
    form: SurfaceForm,
    branch: Option<GitIdentity>,
    root: Option<Arc<git::WorkspaceRoot>>,
    error: Option<String>,
    error_scroll: usize,
}

impl CommitForm {
    fn new(root: Option<Arc<git::WorkspaceRoot>>, branch: Option<GitIdentity>) -> Self {
        Self {
            root,
            branch,
            error: None,
            error_scroll: 0,
            form: SurfaceForm {
                title: "Commit staged changes".into(),
                fields: vec![FormField {
                    label: "Message".into(),
                    kind: FormFieldKind::Text {
                        value: String::new(),
                        placeholder: "Commit summary".into(),
                        masked: false,
                    },
                }],
                focus: 0,
            },
        }
    }

    fn message(&self) -> &String {
        let FormFieldKind::Text { value, .. } = &self.form.fields[0].kind else {
            unreachable!("commit message field is text")
        };
        value
    }

    fn message_mut(&mut self) -> &mut String {
        let FormFieldKind::Text { value, .. } = &mut self.form.fields[0].kind else {
            unreachable!("commit message field is text")
        };
        value
    }

    fn set_error(&mut self, error: String) {
        self.error = Some(error);
        self.error_scroll = 0;
    }

    fn key(
        &mut self,
        key: KeyEvent,
        readiness: WriteReadiness,
        workspace: &Path,
    ) -> Option<ReviewWrite> {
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
            let target =
                match git::commit_target(workspace, self.root.as_deref(), self.branch.as_ref()) {
                    Ok(target) => target,
                    Err(error) => {
                        self.set_error(error);
                        return None;
                    }
                };
            let action = ReviewWrite::Commit {
                root: self.root.clone(),
                target,
                message: match message.split_once('\n') {
                    Some((summary, body)) if !body.is_empty() && !body.starts_with('\n') => {
                        format!("{summary}\n\n{body}")
                    }
                    _ => message.clone(),
                },
            };
            self.error = None;
            return Some(action);
        }
        None
    }
}

enum ReviewWrite {
    Stage {
        file: ReviewFile,
    },
    Unstage {
        file: ReviewFile,
    },
    StageHunk {
        file: ReviewFile,
        patch: git::HunkAction,
    },
    UnstageHunk {
        file: ReviewFile,
        patch: git::HunkAction,
    },
    Push {
        root: Option<Arc<git::WorkspaceRoot>>,
        target: PushTarget,
    },
    Commit {
        root: Option<Arc<git::WorkspaceRoot>>,
        target: git::CommitTarget,
        message: String,
    },
}

impl ReviewWrite {
    fn root(&self) -> Option<&git::WorkspaceRoot> {
        match self {
            Self::Stage { file }
            | Self::Unstage { file }
            | Self::StageHunk { file, .. }
            | Self::UnstageHunk { file, .. } => file.workspace_root.as_deref(),
            Self::Commit { root, .. } | Self::Push { root, .. } => root.as_deref(),
        }
    }
}

struct DiffView {
    file: ReviewFile,
    result: Option<Result<ReviewDiff, String>>,
    lines: Option<Vec<Line<'static>>>,
    width: u16,
    hunks: Vec<hunks::HunkPosition>,
    hunk_rows: Vec<usize>,
    selected_hunk: usize,
    jump_to_hunk: bool,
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
            hunks: Vec::new(),
            hunk_rows: Vec::new(),
            selected_hunk: 0,
            jump_to_hunk: false,
            scroll: 0,
            requested: true,
            refreshing: false,
        }
    }

    fn show_diff_result(&mut self, result: Result<ReviewDiff, String>) {
        self.hunks = result
            .as_ref()
            .map_or_else(|_| Vec::new(), |text| hunks::positions(text));
        self.result = Some(result);
        self.selected_hunk = self.selected_hunk.min(self.hunks.len().saturating_sub(1));
        self.lines = None;
        self.hunk_rows.clear();
    }

    fn selected_hunk(&self, page: usize) -> Option<&hunks::HunkPosition> {
        let hunk = self.hunks.get(self.selected_hunk)?;
        (!self.refreshing
            && (self.jump_to_hunk
                || self.hunk_rows.get(self.selected_hunk).is_none_or(|&row| {
                    (self.scroll..self.scroll.saturating_add(page)).contains(&row)
                })))
        .then_some(hunk)
    }

    fn can_write(&self, page: usize) -> bool {
        self.file.can_write()
            && self
                .result
                .as_ref()
                .and_then(|result| result.as_ref().ok())
                .is_some_and(ReviewDiff::can_stage)
            && self.selected_hunk(page).is_some()
    }
}

static NEXT_REVIEW_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

#[derive(PartialEq, Eq)]
struct ReviewInstance(u64);

impl Default for ReviewInstance {
    fn default() -> Self {
        Self(NEXT_REVIEW_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed))
    }
}

pub(crate) struct PendingWrite {
    token: u64,
    instance: u64,
    conversation: u64,
    workspace: String,
    git_dir: Option<std::path::PathBuf>,
    cancel: Option<(Arc<std::sync::atomic::AtomicBool>, &'static str)>,
}

impl PendingWrite {
    pub(super) fn status(&self) -> Option<&'static str> {
        self.cancel.as_ref().map(|(_, status)| *status)
    }
}

pub(crate) fn conversation_changed(state: &mut AppState) {
    if let Some(console) = &mut state.console {
        let review = &mut console.review;
        review.conversation = review.conversation.wrapping_add(1);
        review.commit = None;
        review.clear_notice();
    }
}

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
    if state.review_work.is_some() || state.review_write.is_some() {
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
                    diff.show_diff_result(Err(error));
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
        review.refreshing_after_write = false;
        if let Some(form) = &mut review.commit
            && form.error.as_deref() == Some(REFRESH_NOTICE)
        {
            form.error = None;
        }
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
                    && let Some(index) = same_group(&snapshot.files, &diff.file)
                {
                    review.selected = index;
                    review.diff = Some(DiffView {
                        selected_hunk: diff.selected_hunk,
                        jump_to_hunk: diff.selected_hunk > 0,
                        ..DiffView::pending(snapshot.files[index].clone())
                    });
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

fn same_group(files: &[ReviewFile], previous: &ReviewFile) -> Option<usize> {
    files
        .iter()
        .position(|file| file.path == previous.path && file.staged == previous.staged)
}

fn matching_file(files: &[ReviewFile], previous: &ReviewFile) -> Option<usize> {
    same_group(files, previous).or_else(|| files.iter().position(|file| file.path == previous.path))
}

pub(crate) fn apply_diff(
    state: &mut AppState,
    token: u64,
    path: &str,
    result: Result<ReviewDiff, String>,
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
        diff.show_diff_result(result);
    }
    start_work(state);
}

fn request_push(state: &mut AppState) {
    let review = &mut state.console.as_mut().unwrap().review;
    let ReviewState::Ready(snapshot) = &review.state else {
        return;
    };
    #[cfg(test)]
    let target = if !TEST_WORKER.get() {
        snapshot.push.clone()
    } else {
        git::current_push_target(Path::new(&state.workspace_path))
    };
    #[cfg(not(test))]
    let target = git::current_push_target(Path::new(&state.workspace_path));
    let target = match target {
        Ok(target) => target,
        Err(error) => {
            review.notice = Some(Err(error));
            return;
        }
    };
    let destination = format!("{}/{}", target.remote, target.destination);
    let body = match target.ahead {
        Some(1) => format!("1 commit to {destination}"),
        Some(count) => format!("{count} commits to {destination}"),
        None if target.upstream.is_empty() => format!("Sets the upstream to {destination}"),
        None => format!("Ahead count unknown for {destination}"),
    };
    let mut body = vec![body];
    if target.urls.len() > 1 {
        body.extend(target.urls.iter().map(|url| git::safe_push_text(url)));
    }
    state.confirm = Some(ConfirmRequest {
        title: format!("Push {}", target.branch),
        body,
        confirm_label: "Push".into(),
        action: ConfirmAction::GitPush(PushConfirmation {
            target,
            root: snapshot.workspace_root.clone(),
            instance: review.instance.0,
            conversation: review.conversation,
            workspace: state.workspace_path.clone(),
        }),
    });
    state.confirm_visible = false;
    state.confirm_body_scroll = 0;
}

pub(crate) fn push_confirmed(state: &mut AppState, confirmation: PushConfirmation) {
    let Some(console) = &mut state.console else {
        return;
    };
    let review = &mut console.review;
    if review.instance.0 != confirmation.instance
        || review.conversation != confirmation.conversation
        || state.workspace_path != confirmation.workspace
    {
        return;
    }
    if let Some(notice) = review
        .write_readiness(state.review_write.is_some())
        .notice()
    {
        review.notice = Some(Err(notice.into()));
        return;
    }
    start_write(
        state,
        ReviewWrite::Push {
            root: confirmation.root,
            target: confirmation.target,
        },
    );
}

fn start_write(state: &mut AppState, action: ReviewWrite) {
    let Some(events) = state.console_event_tx.clone() else {
        return;
    };
    let token = NEXT_REVIEW_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let workspace = state.workspace_path.clone();
    let review = &state.console.as_ref().unwrap().review;
    let deadlines = review.deadlines;
    let status = match action {
        ReviewWrite::Push { .. } => Some("Pushing… Esc to cancel"),
        ReviewWrite::Commit { .. } => Some("Committing… Esc to cancel"),
        _ => None,
    };
    let cancelled = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let pending = PendingWrite {
        token,
        instance: review.instance.0,
        conversation: review.conversation,
        workspace: workspace.clone(),
        cancel: status.map(|status| (Arc::clone(&cancelled), status)),
        git_dir: action
            .root()
            .and_then(git::WorkspaceRoot::git_dir)
            .map(Path::to_owned),
    };
    match std::thread::Builder::new()
        .name("orca-tui-review-write".into())
        .spawn(move || {
            let result =
                git::write_controlled(Path::new(&workspace), action, deadlines, &cancelled);
            let _ = events.send(TuiEvent::ReviewWriteFinished { token, result });
        }) {
        Ok(_) => state.review_write = Some(pending),
        Err(error) => {
            state
                .console
                .as_mut()
                .unwrap()
                .review
                .finish_write(Err(format!("Could not start Git: {error}")));
        }
    }
}

pub(crate) fn apply_write(state: &mut AppState, token: u64, result: Result<String, String>) {
    let Some(pending) = state.review_write.take_if(|pending| pending.token == token) else {
        return;
    };
    let Some(console) = &mut state.console else {
        return;
    };
    let review = &mut console.review;
    if review.instance.0 == pending.instance && review.conversation == pending.conversation {
        review.finish_write(result);
    }
    let git_dir = match &review.state {
        ReviewState::Ready(snapshot) => snapshot
            .workspace_root
            .as_deref()
            .and_then(git::WorkspaceRoot::git_dir),
        _ => None,
    };
    let same_repository = match (git_dir, pending.git_dir.as_deref()) {
        (Some(current), Some(previous)) => current == previous,
        _ => state.workspace_path == pending.workspace,
    };
    if same_repository {
        review.refreshing_after_write = true;
        // The single in-flight read started before this write finished.
        review.pending = None;
        refresh_diff(state);
    } else {
        start_work(state);
    }
}

impl Review {
    fn write_readiness(&self, working: bool) -> WriteReadiness {
        if working {
            WriteReadiness::Working
        } else if self.refreshing_after_write {
            WriteReadiness::Refreshing
        } else {
            WriteReadiness::Ready
        }
    }

    pub(crate) fn clear_notice(&mut self) {
        self.notice = None;
    }

    pub(super) fn has_commit_form(&self) -> bool {
        self.commit.is_some()
    }

    pub(super) fn paste_commit_message(&mut self, text: &str) {
        if let Some(form) = &mut self.commit {
            let text = text.replace("\r\n", "\n").replace('\r', "\n");
            form.message_mut().extend(
                text.chars()
                    .filter(|ch| !ch.is_control() || matches!(ch, '\n' | '\t')),
            );
        }
    }

    fn finish_write(&mut self, result: Result<String, String>) {
        match (&mut self.commit, result) {
            (Some(form), Err(error)) => form.set_error(error),
            (_, result) => {
                self.commit = None;
                self.notice = Some(result);
            }
        }
    }

    fn has_staged(&self) -> bool {
        matches!(&self.state, ReviewState::Ready(snapshot) if snapshot.has_staged)
    }

    fn open_commit(&mut self) {
        if let ReviewState::Ready(snapshot) = &self.state {
            if snapshot.has_staged {
                self.commit = Some(CommitForm::new(
                    snapshot.workspace_root.clone(),
                    snapshot.branch.clone(),
                ));
            } else {
                self.notice = Some(Err("Nothing is staged. s stages the selected file.".into()));
            }
        }
    }

    pub(super) fn title_status(&self, working: bool) -> Option<&str> {
        if working {
            Some("Working…")
        } else {
            match &self.notice {
                Some(Ok(message)) => Some(message),
                _ => None,
            }
        }
    }

    fn selected_file(&self) -> Option<&ReviewFile> {
        match &self.state {
            ReviewState::Ready(snapshot) => snapshot.files.get(self.selected),
            _ => None,
        }
    }

    fn editor_action(&self, workspace: &Path) -> Result<Option<EditorCommand>, String> {
        let Some(file) = self
            .diff
            .as_ref()
            .map(|diff| &diff.file)
            .or_else(|| self.selected_file())
        else {
            return Ok(None);
        };
        if file.status == ReviewStatus::Deleted {
            return Err("This file was deleted.".into());
        }
        if !file.can_write() {
            return Err("This file cannot be opened from Review.".into());
        }
        EditorCommand::new(workspace, &file.path, self.editor_line()).map(Some)
    }

    fn editor_line(&self) -> Option<usize> {
        self.diff.as_ref().and_then(|diff| {
            let text = diff.result.as_ref()?.as_ref().ok()?;
            let header = diff
                .selected_hunk(self.page_height)?
                .text(text)
                .split_once('\n')?
                .0;
            let [_, (line, _)] = crate::diff_highlight::hunk_ranges(header)?;
            Some(line.max(1))
        })
    }

    fn stage_action(&self) -> Option<ReviewWrite> {
        if let Some(diff) = &self.diff {
            if !diff.can_write(self.page_height) {
                return None;
            }
            let file = diff.file.clone();
            let text = diff.result.as_ref()?.as_ref().ok()?;
            let patch = text.action(diff.hunks.get(diff.selected_hunk)?.text(text))?;
            Some(if file.staged {
                ReviewWrite::UnstageHunk { file, patch }
            } else {
                ReviewWrite::StageHunk { file, patch }
            })
        } else {
            let file = self
                .selected_file()
                .filter(|file| file.can_write())?
                .clone();
            Some(if file.staged {
                ReviewWrite::Unstage { file }
            } else {
                ReviewWrite::Stage { file }
            })
        }
    }
}

fn refresh_diff(state: &mut AppState) {
    if let Some(diff) = state
        .console
        .as_mut()
        .and_then(|console| console.review.diff.as_mut())
    {
        diff.result = None;
        diff.lines = None;
        diff.hunks.clear();
        diff.hunk_rows.clear();
        diff.requested = false;
        diff.refreshing = true;
    }
    refresh(state);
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

struct PendingComment {
    text: String,
    origin_thread: Option<String>,
    origin_task: Option<String>,
    main_thread: Option<String>,
}

pub(super) fn comment_key(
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
    super::preview::close_saved_agent(state);
    let console = state.console.as_mut()?;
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
        if let Some(action) = form.key(
            crate::composer_input_actions::normalize_windows_altgr_key(key),
            readiness,
            Path::new(&state.workspace_path),
        ) {
            start_write(state, action);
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

pub(crate) fn render_review(
    frame: &mut Frame,
    area: Rect,
    review: &mut Review,
    theme: &Theme,
    working: bool,
) {
    if area.is_empty() || matches!(review.state, ReviewState::NotLoaded) {
        return;
    }
    let can_write = review.write_readiness(working) == WriteReadiness::Ready;
    if let Some(commit) = &mut review.commit {
        render_commit(frame, area, commit, theme, can_write);
        return;
    }
    let mut hints = Vec::new();
    if let Some(diff) = &review.diff {
        if can_write && diff.can_write(review.page_height) {
            hints.push(if diff.file.staged {
                "s to unstage hunk"
            } else {
                "s to stage hunk"
            });
        }
        if diff.selected_hunk(review.page_height).is_some() {
            hints.push("Enter to comment");
        }
        if diff.hunks.len() > 1 {
            hints.push("↑/↓ to select hunk");
        }
        hints.extend(["PgUp/PgDn to scroll", "Esc to return"]);
    } else if let Some(file) = review.selected_file() {
        hints.push("Enter to view diff");
        if can_write && file.can_write() {
            hints.push(if file.staged {
                "s to unstage file"
            } else {
                "s to stage file"
            });
        }
    }
    if can_write && review.has_staged() {
        hints.push("c to commit");
    }
    if review
        .diff
        .as_ref()
        .map(|diff| &diff.file)
        .or_else(|| review.selected_file())
        .is_some_and(|file| file.status != ReviewStatus::Deleted && file.can_write())
    {
        hints.push("o to open in editor");
    }
    if can_write && matches!(&review.state, ReviewState::Ready(snapshot) if snapshot.push.is_ok()) {
        hints.push("p to push");
    }
    hints.push("r to refresh");
    let lines = chrome::hint_sentences(theme, area.width, &hints);
    let hint_height = area.height.min(lines.len() as u16);
    let mut body = Rect {
        height: area.height - hint_height,
        ..area
    };
    if let Some(Err(error)) = &review.notice {
        let height = notice_height(error, body);
        render_notice(frame, Rect { height, ..body }, error, theme);
        body.y += height;
        body.height -= height;
    }
    if let Some(diff) = &mut review.diff {
        review.page_height = render_diff(frame, body, diff, theme);
    } else if let ReviewState::Ready(snapshot) = &review.state
        && !snapshot.files.is_empty()
    {
        render_list(
            frame,
            body,
            snapshot,
            review.selected,
            &mut review.list_scroll,
            &mut review.page_height,
            theme,
        );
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
    frame.render_widget(
        Paragraph::new(lines),
        Rect::new(area.x, area.bottom() - hint_height, area.width, hint_height),
    );
}

fn notice_height(message: &str, area: Rect) -> u16 {
    message
        .lines()
        .map(|line| {
            crate::transcript_view::wrapped_row_count(&Line::raw(line), usize::from(area.width))
        })
        .sum::<usize>()
        .min(3)
        .min(usize::from(area.height)) as u16
}

fn render_notice(frame: &mut Frame, area: Rect, message: &str, theme: &Theme) {
    frame.render_widget(
        Paragraph::new(message)
            .style(theme.muted_style())
            .wrap(ratatui::widgets::Wrap { trim: true }),
        area,
    );
}

fn render_commit(
    frame: &mut Frame,
    mut area: Rect,
    commit: &mut CommitForm,
    theme: &Theme,
    can_write: bool,
) {
    const ERROR_ROWS: usize = 3;
    let error_lines = commit.error.as_deref().map_or_else(Vec::new, |error| {
        error
            .lines()
            .flat_map(|line| {
                crate::transcript_view::wrap_styled_line(
                    Line::styled(line.to_owned(), theme.muted_style()),
                    area.width,
                )
            })
            .collect::<Vec<_>>()
    });
    let mut hints = Vec::new();
    if can_write {
        hints.push("Enter to commit");
    }
    hints.extend(["Ctrl+J for a new line", "Esc to cancel"]);
    if error_lines.len() > ERROR_ROWS {
        hints.push("PgUp/PgDn for hook output");
    }
    let hints = chrome::hint_sentences(theme, area.width, &hints);
    let hint_height = area.height.saturating_sub(1).min(hints.len() as u16);
    area.height -= hint_height;
    frame.render_widget(
        Paragraph::new(hints),
        Rect::new(area.x, area.bottom(), area.width, hint_height),
    );
    let error_height = error_lines
        .len()
        .min(ERROR_ROWS)
        .min(usize::from(area.height.saturating_sub(1))) as u16;
    let field_height = area.height.saturating_sub(error_height).min(2);
    crate::surface_view::render_form(
        frame,
        Rect {
            height: field_height,
            ..area
        },
        &commit.form,
        &[],
        None,
        theme,
        true,
    );
    area.y += field_height;
    area.height -= field_height;
    let body = commit.message().split_once('\n').map(|(_, body)| body);
    if let Some(body) = body {
        let width = area.width.saturating_sub(2);
        let available = usize::from(area.height.saturating_sub(error_height));
        let mut lines = body
            .split('\n')
            .flat_map(|line| {
                crate::transcript_view::wrap_styled_line(Line::raw(line.to_owned()), width)
            })
            .collect::<Vec<_>>();
        let first = lines.len().saturating_sub(available);
        let height = (lines.len() - first) as u16;
        frame.render_widget(
            Paragraph::new(lines.split_off(first)),
            Rect::new(area.x + 2, area.y, width, height),
        );
        area.y += height;
    }
    if error_height > 0 {
        let last_page = error_lines.len() - usize::from(error_height);
        commit.error_scroll = commit.error_scroll.min(last_page);
        let first = last_page - commit.error_scroll;
        let lines = error_lines
            .into_iter()
            .skip(first)
            .take(usize::from(error_height))
            .collect::<Vec<_>>();
        frame.render_widget(
            Paragraph::new(lines),
            Rect {
                height: error_height,
                ..area
            },
        );
    }
}

fn render_diff(frame: &mut Frame, mut body: Rect, diff: &mut DiffView, theme: &Theme) -> usize {
    if body.is_empty() {
        return 0;
    }
    frame.render_widget(
        Line::styled(
            chrome::truncate_renderer_width(
                &crate::command_surface::single_line(&diff.file.path),
                usize::from(body.width),
            ),
            theme.accent_style(),
        ),
        Rect { height: 1, ..body },
    );
    body.y += 1;
    body.height -= 1;
    let page = usize::from(body.height);
    if diff.width != body.width {
        diff.width = body.width;
        diff.lines = None;
    }
    let Some(result) = &diff.result else {
        frame.render_widget(Line::styled("Loading diff…", theme.muted_style()), body);
        return page;
    };
    let lines = diff.lines.get_or_insert_with(|| {
        let lines = match result {
            Ok(text) if text.is_empty() => vec![Line::styled(
                "No line changes for this file.",
                theme.muted_style(),
            )],
            Ok(text) => crate::diff_highlight::render_review_diff(text, theme),
            Err(error) => vec![Line::styled(error.clone(), theme.muted_style())],
        };
        let mut wrapped = Vec::new();
        diff.hunk_rows.clear();
        let mut hunks = diff.hunks.iter().peekable();
        for (index, mut line) in lines.into_iter().enumerate() {
            if hunks.next_if(|hunk| hunk.rendered_line == index).is_some() {
                diff.hunk_rows.push(wrapped.len());
                line.spans.insert(0, Span::raw("  "));
            }
            wrapped.extend(crate::transcript_view::wrap_styled_line(line, body.width));
        }
        wrapped
    });
    let selected_row = diff.hunk_rows.get(diff.selected_hunk).copied();
    if std::mem::take(&mut diff.jump_to_hunk)
        && let Some(row) = selected_row
    {
        diff.scroll = row;
    }
    diff.scroll = diff.scroll.min(lines.len().saturating_sub(page));
    let visible = lines
        .iter()
        .enumerate()
        .skip(diff.scroll)
        .take(page)
        .map(|(row, line)| {
            let mut line = line.clone();
            if Some(row) == selected_row
                && let Some(marker) = line.spans.first_mut()
            {
                *marker = Span::styled(format!("{} ", chrome::MARK_SELECTED), theme.accent_style());
            }
            line
        })
        .collect::<Vec<_>>();
    frame.render_widget(Paragraph::new(visible), body);
    page
}

fn render_list(
    frame: &mut Frame,
    body: Rect,
    snapshot: &ReviewSnapshot,
    selected: usize,
    scroll: &mut usize,
    page_height: &mut usize,
    theme: &Theme,
) {
    let more = (snapshot.more_files > 0 || snapshot.partial_status) && body.height > 1;
    let page = usize::from(body.height.saturating_sub(u16::from(more)));
    *page_height = page;
    let staged = snapshot.files.partition_point(|file| file.staged);
    let selected_row = selected + 1 + usize::from(staged > 0 && selected >= staged);
    *scroll = (*scroll)
        .min(selected_row)
        .max((selected_row + 1).saturating_sub(page));
    let lines = snapshot
        .files
        .iter()
        .enumerate()
        .flat_map(|(index, file)| {
            let heading = (index == 0 || index == staged)
                .then(|| chrome::group_line(theme, if file.staged { "Staged" } else { "Changes" }));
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
            let [line, _] =
                chrome::item_lines(theme, index == selected, None, &title, &[], body.width);
            heading.into_iter().chain(std::iter::once(line))
        })
        .skip(*scroll)
        .take(page)
        .collect::<Vec<_>>();
    frame.render_widget(Paragraph::new(lines), body);
    if more {
        let count = crate::surfaces::usage_status::count(snapshot.more_files as u64);
        let text = match (snapshot.partial_status, snapshot.more_files) {
            (true, 0) => "… more files".into(),
            (true, _) => format!("… at least {count} more files"),
            (false, _) => format!("… {count} more files"),
        };
        frame.render_widget(
            Line::styled(text, theme.muted_style()),
            Rect::new(body.x, body.bottom() - 1, body.width, 1),
        );
    }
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
                staged: false,
                insertions,
                deletions,
                binary: false,
                unreadable: false,
                valid_path: true,
                workspace_root: None,
                previous_path: None,
            }],
            has_staged: false,
            push: Err("Set an upstream to push this branch.".into()),
            workspace_root: None,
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
pub(crate) fn fixture_push(state: &mut AppState) {
    fixture_snapshot(state);
    let ReviewState::Ready(snapshot) = &mut state.console.as_mut().unwrap().review.state else {
        unreachable!()
    };
    snapshot.push = Ok(PushTarget {
        tip: "a".repeat(40),
        remote: "origin".into(),
        branch: "review-demo".into(),
        destination: "review-demo".into(),
        ahead: Some(2),
        upstream: "origin/review-demo".into(),
        urls: Vec::new(),
    });
}

#[cfg(test)]
pub(crate) fn fixture_review_groups(state: &mut AppState) {
    fixture_snapshot(state);
    let review = &mut state.console.as_mut().unwrap().review;
    let ReviewState::Ready(snapshot) = &mut review.state else {
        unreachable!("fixture snapshot")
    };
    let staged = ReviewFile {
        path: "README.md".into(),
        staged: true,
        ..snapshot.files[0].clone()
    };
    snapshot.files.insert(0, staged);
    snapshot.has_staged = true;
    review.fixture_diff = Some(concat!(
        "diff --git a/src/parser.rs b/src/parser.rs\n--- a/src/parser.rs\n+++ b/src/parser.rs\n",
        "@@ -1,2 +1,2 @@\n-old parser\n+new parser\n context\n",
        "@@ -20,2 +20,2 @@\n context\n-old fallback\n+new fallback\n",
    ).into());
    snapshot.insertions = 3;
    snapshot.deletions = 3;
    snapshot.files[1].insertions = 2;
    snapshot.files[1].deletions = 2;
    review.last_stats = Some((3, 3, false));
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
            .draw(|frame| render_review(frame, frame.area(), &mut review, &theme, false))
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
                        state.review_write.is_some(),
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
