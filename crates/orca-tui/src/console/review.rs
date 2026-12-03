mod editor;
mod git;
mod hunks;
mod keys;
mod render;

#[cfg(test)]
mod actions_tests;
#[cfg(test)]
mod push_tests;

use ratatui::text::Line;
use std::path::{Component, Path};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

#[cfg(test)]
use crate::theme::Theme;
#[cfg(test)]
use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};

use crate::command_surface::{
    ConfirmAction, ConfirmRequest, FormField, FormFieldKind, SurfaceForm,
};
use crate::protocol::TuiEvent;
use crate::types::AppState;
use crate::workspace_status::GitIdentity;
pub(crate) use editor::EditorCommand;
pub use git::ReviewDiff;
use git::{git, read_diff, read_snapshot};
pub(super) use keys::comment_key;
pub(crate) use keys::{
    drop_pending_comment, editor_finished, escape, handle_key, reject_side_comment, scroll,
    take_returned_comment,
};
pub(crate) use render::render_review;

#[derive(Clone, Debug)]
pub struct ReviewSnapshot {
    pub(crate) branch: Option<GitIdentity>,
    pub(crate) files: Vec<ReviewFile>,
    commit_scope: Option<Result<git::CommitScope, String>>,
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
    fetch_url: Option<String>,
    up_to_date: bool,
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
    Ready(Box<ReviewSnapshot>),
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
    preparation: Option<PendingPreparation>,
    page_height: usize,
    notice: Option<Result<String, String>>,
    commit: Option<CommitForm>,
    pending_comment: Option<PendingComment>,
    deadlines: git::Deadlines,
    #[cfg(test)]
    fixture_diff: Option<String>,
    #[cfg(test)]
    prepare_git: Option<TestGitRunner>,
}

#[cfg(test)]
type TestGitRunner =
    Box<dyn FnMut(&Path, &[&str]) -> std::io::Result<crate::git_command::GitCommandResult> + Send>;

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
    scope: git::CommitScope,
    scope_scroll: usize,
    root: Option<Arc<git::WorkspaceRoot>>,
    error: Option<String>,
    error_scroll: usize,
}

enum PrepareAction {
    Push,
    Commit {
        displayed: git::CommitTarget,
        message: String,
    },
}

struct PendingPreparation {
    token: u64,
    workspace: String,
    root: Option<Arc<git::WorkspaceRoot>>,
    cancelled: Arc<AtomicBool>,
}

impl Drop for PendingPreparation {
    fn drop(&mut self) {
        self.cancelled.store(true, Ordering::Relaxed);
    }
}

#[derive(Clone, Debug)]
pub struct PreparedReviewAction(PreparedAction);

#[derive(Clone, Debug)]
enum PreparedAction {
    Push(PushTarget),
    Commit {
        target: git::CommitTarget,
        message: String,
    },
}

impl CommitForm {
    fn new(root: Option<Arc<git::WorkspaceRoot>>, scope: git::CommitScope) -> Self {
        Self {
            root,
            scope,
            scope_scroll: 0,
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
        review.preparation = None;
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
                review.state = ReviewState::Ready(snapshot);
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
    let root = snapshot.workspace_root.clone();
    #[cfg(test)]
    if !TEST_WORKER.get() {
        match snapshot.push.clone() {
            Ok(target) => show_push_confirmation(state, root, target),
            Err(error) => review.notice = Some(Err(error)),
        }
        return;
    }
    start_preparation(state, root, PrepareAction::Push);
}

fn start_preparation(
    state: &mut AppState,
    root: Option<Arc<git::WorkspaceRoot>>,
    action: PrepareAction,
) {
    let Some(events) = state.console_event_tx.clone() else {
        return;
    };
    let review = &mut state.console.as_mut().unwrap().review;
    let token = NEXT_REVIEW_ID.fetch_add(1, Ordering::Relaxed);
    let workspace = state.workspace_path.clone();
    let cancelled = Arc::new(AtomicBool::new(false));
    let pending = PendingPreparation {
        token,
        workspace: workspace.clone(),
        root: root.clone(),
        cancelled: Arc::clone(&cancelled),
    };
    #[cfg(test)]
    let mut test_runner = review.prepare_git.take();
    match std::thread::Builder::new()
        .name("orca-tui-review-prepare".into())
        .spawn(move || {
            let workspace = Path::new(&workspace);
            let run = |path: &Path, args: &[&str]| {
                #[cfg(test)]
                if let Some(run) = &mut test_runner {
                    return run(path, args);
                }
                git::preparation_query(path, args, &cancelled)
            };
            let result = match action {
                PrepareAction::Push => {
                    git::read_push_target(workspace, run).map(PreparedAction::Push)
                }
                PrepareAction::Commit { displayed, message } => {
                    git::commit_target(workspace, root.as_deref(), displayed, run)
                        .map(|target| PreparedAction::Commit { target, message })
                }
            };
            let _ = events.send(TuiEvent::ReviewPrepared {
                token,
                result: result.map(PreparedReviewAction),
            });
        }) {
        Ok(_) => review.preparation = Some(pending),
        Err(error) => review.finish_write(Err(format!("Could not start Git: {error}"))),
    }
}

pub(crate) fn apply_preparation(
    state: &mut AppState,
    token: u64,
    result: Result<PreparedReviewAction, String>,
) {
    let Some(review) = state.console.as_mut().map(|console| &mut console.review) else {
        return;
    };
    let Some(pending) = review.preparation.take_if(|pending| pending.token == token) else {
        return;
    };
    if pending.workspace != state.workspace_path {
        return;
    }
    match result {
        Ok(PreparedReviewAction(PreparedAction::Push(target))) => {
            show_push_confirmation(state, pending.root.clone(), target);
        }
        Ok(PreparedReviewAction(PreparedAction::Commit { target, message })) => {
            start_write(
                state,
                ReviewWrite::Commit {
                    root: pending.root.clone(),
                    target,
                    message,
                },
            );
        }
        Err(error) => review.finish_write(Err(error)),
    }
}

fn show_push_confirmation(
    state: &mut AppState,
    root: Option<Arc<git::WorkspaceRoot>>,
    target: PushTarget,
) {
    if state.confirm.is_some() {
        return;
    }
    let destination = format!("{}/{}", target.remote, target.destination);
    let review = &mut state.console.as_mut().unwrap().review;
    if target.up_to_date {
        review.notice = Some(Ok(format!(
            "Nothing to push. {} is up to date with {destination}.",
            target.branch
        )));
        return;
    }
    let body = match target.ahead {
        Some(1) => format!("1 commit to {destination}"),
        Some(count) => format!("{count} commits to {destination}"),
        None if target.upstream.is_empty() => format!("Sets the upstream to {destination}"),
        None => format!("Ahead count unknown for {destination}"),
    };
    let mut body = vec![body];
    for url in &target.urls {
        let ahead = target
            .ahead
            .filter(|_| Some(url) == target.fetch_url.as_ref());
        let ahead = ahead.map_or_else(|| "unknown".into(), |count| count.to_string());
        body.push(format!("{} · ahead: {ahead}", git::safe_push_text(url)));
    }
    state.confirm = Some(ConfirmRequest {
        title: format!("Push {}", target.branch),
        body,
        confirm_label: "Push".into(),
        action: ConfirmAction::GitPush(PushConfirmation {
            target,
            root,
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
        if working || self.preparation.is_some() {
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
        if self.preparation.is_none()
            && let Some(form) = &mut self.commit
        {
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
        matches!(&self.state, ReviewState::Ready(snapshot) if matches!(snapshot.commit_scope, Some(Ok(_))))
    }

    fn open_commit(&mut self) {
        if let ReviewState::Ready(snapshot) = &self.state {
            match snapshot.commit_scope.as_ref() {
                Some(Ok(scope)) => {
                    self.commit = Some(CommitForm::new(
                        snapshot.workspace_root.clone(),
                        scope.clone(),
                    ));
                }
                Some(Err(error)) => self.notice = Some(Err(error.clone())),
                None => {
                    self.notice = Some(Err("Nothing is staged. s stages the selected file.".into()))
                }
            }
        }
    }

    pub(super) fn title_status(&self, working: bool) -> Option<&str> {
        if self.preparation.is_some() {
            Some("Preparing…")
        } else if working {
            Some("Working…")
        } else {
            match &self.notice {
                Some(Ok(message)) => Some(message),
                _ if self.pending_comment.is_some() => Some("Comment already on its way to main."),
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

struct PendingComment {
    text: String,
    origin_thread: Option<String>,
    origin_task: Option<String>,
    main_thread: Option<String>,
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
            commit_scope: None,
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
    let url = "https://example.com/orca/review-demo.git".to_string();
    snapshot.push = Ok(PushTarget {
        tip: "a".repeat(40),
        remote: "origin".into(),
        branch: "review-demo".into(),
        destination: "review-demo".into(),
        ahead: Some(2),
        fetch_url: Some(url.clone()),
        up_to_date: false,
        upstream: "origin/review-demo".into(),
        urls: vec![url],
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
    snapshot.commit_scope = Some(Ok(git::CommitScope::fixture()));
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
            state: ReviewState::Ready(Box::new(snapshot)),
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
