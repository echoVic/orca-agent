use std::collections::HashMap;
use std::fmt;
use std::io::{self, Read};
use std::path::{Component, Path};
use std::sync::Arc;
use std::time::Duration;

use orca_platform::fs::{FileIdentity, VerifiedDirectory};
use orca_tools::{open_relative_file, open_workspace_root, read_relative_link};

use super::{ReviewFile, ReviewSnapshot, ReviewStatus};
use crate::git_command::{GitCommandResult, run_git};
use crate::workspace_status::discover_git_identity;

const MAX_FILES: usize = 500;
const MAX_DIFF_BYTES: usize = 256 * 1024;
const GIT_LIMIT: usize = 1024 * 1024;
const GIT_TIMEOUT: Duration = Duration::from_secs(2);
const TRUNCATED: &str = "\n… diff truncated";

pub(super) struct WorkspaceRoot {
    directory: VerifiedDirectory,
    identity: FileIdentity,
}

impl WorkspaceRoot {
    fn open(workspace: &Path) -> io::Result<Self> {
        let directory = open_workspace_root(&workspace.canonicalize()?)?;
        let identity = directory.identity()?;
        Ok(Self {
            directory,
            identity,
        })
    }

    fn verify(&self, workspace: &Path) -> io::Result<()> {
        if Self::open(workspace)?.identity != self.identity {
            return Err(io::Error::other("the workspace directory changed."));
        }
        Ok(())
    }
}

impl fmt::Debug for WorkspaceRoot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WorkspaceRoot")
            .field("identity", &self.identity)
            .finish_non_exhaustive()
    }
}

pub(super) fn git(workspace: &Path, args: &[&str]) -> io::Result<GitCommandResult> {
    run_git(workspace, args, "tui:review", GIT_TIMEOUT, GIT_LIMIT)
}

fn checked(
    output: io::Result<GitCommandResult>,
    operation: &str,
) -> Result<GitCommandResult, String> {
    let output = output.map_err(|error| format!("Could not {operation}: {error}"))?;
    if output.timed_out {
        return Err(format!("Git timed out while trying to {operation}."));
    }
    Ok(output)
}

fn require_success(output: GitCommandResult, operation: &str) -> Result<GitCommandResult, String> {
    if output.success {
        Ok(output)
    } else {
        Err(format!("Git could not {operation}."))
    }
}

fn diff_bases(
    workspace: &Path,
    run: &mut impl FnMut(&Path, &[&str]) -> io::Result<GitCommandResult>,
) -> Result<&'static [&'static [&'static str]], String> {
    let output = checked(
        run(workspace, &["rev-parse", "--verify", "--quiet", "HEAD"]),
        "find the base revision",
    )?;
    Ok(if output.success {
        &[&["HEAD"]]
    } else {
        &[&["--cached"], &[]]
    })
}

fn repository_prefix(
    workspace: &Path,
    run: &mut impl FnMut(&Path, &[&str]) -> io::Result<GitCommandResult>,
) -> Result<String, String> {
    let operation = "find the workspace in the repository";
    let output = require_success(
        checked(run(workspace, &["rev-parse", "--show-prefix"]), operation)?,
        operation,
    )?;
    let text =
        std::str::from_utf8(&output.stdout).map_err(|_| format!("Git could not {operation}."))?;
    Ok(text.strip_suffix('\n').unwrap_or(text).to_owned())
}

pub(super) fn read_snapshot(
    workspace: &Path,
    mut run: impl FnMut(&Path, &[&str]) -> io::Result<GitCommandResult>,
) -> Result<Option<ReviewSnapshot>, String> {
    let root = WorkspaceRoot::open(workspace).ok().map(Arc::new);
    let inside = checked(
        run(workspace, &["rev-parse", "--is-inside-work-tree"]),
        "find the working tree",
    )?;
    if !inside.success || inside.stdout.trim_ascii() != b"true" {
        return Ok(None);
    }
    let prefix = repository_prefix(workspace, &mut run)?;
    let bases = diff_bases(workspace, &mut run)?;
    let operation = "list working-tree changes";
    let status = require_success(
        checked(
            run(
                workspace,
                &[
                    "status",
                    "--porcelain=v1",
                    "-z",
                    "--untracked-files=all",
                    "--",
                    ".",
                ],
            ),
            operation,
        )?,
        operation,
    )?;
    let operation = "count changed lines";
    let mut numbers = Vec::with_capacity(bases.len());
    for base in bases {
        let mut args = vec![
            "diff",
            "--no-ext-diff",
            "--no-textconv",
            "--relative",
            "--numstat",
            "-z",
        ];
        args.extend_from_slice(base);
        args.extend(["--", "."]);
        numbers.push(require_success(
            checked(run(workspace, &args), operation)?,
            operation,
        )?);
    }
    let mut stats = HashMap::<_, (usize, usize, bool)>::new();
    for output in &numbers {
        for (path, (added, removed, binary)) in numstat(complete_records(output)) {
            let total = stats.entry(path).or_default();
            total.0 = total.0.saturating_add(added);
            total.1 = total.1.saturating_add(removed);
            total.2 |= binary;
        }
    }
    let mut snapshot = ReviewSnapshot {
        branch: discover_git_identity(workspace, |path, args| {
            let output = run(path, args)?;
            if output.timed_out {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "Git timed out while reading the branch.",
                ));
            }
            Ok(output)
        }),
        files: Vec::new(),
        more_files: 0,
        partial_status: status.stdout_omitted,
        partial_stats: status.stdout_omitted || numbers.iter().any(|output| output.stdout_omitted),
        insertions: 0,
        deletions: 0,
    };
    for file in status_files(complete_records(&status), prefix.as_bytes()) {
        if snapshot.files.len() < MAX_FILES {
            snapshot.files.push(file);
        } else {
            snapshot.more_files += 1;
            snapshot.partial_stats |= file.status == ReviewStatus::Untracked;
        }
    }
    for &(insertions, deletions, _) in stats.values() {
        snapshot.insertions = snapshot.insertions.saturating_add(insertions);
        snapshot.deletions = snapshot.deletions.saturating_add(deletions);
    }
    let verified_root = root.as_ref().filter(|root| root.verify(workspace).is_ok());
    for file in &mut snapshot.files {
        file.workspace_root = root.clone();
        if file.status == ReviewStatus::Untracked {
            if let Some(contents) =
                verified_root.and_then(|root| read_untracked(&root.directory, file).ok())
            {
                file.binary = contents.binary();
                if !file.binary {
                    snapshot.partial_stats |= contents.truncated;
                    file.insertions = contents.lines();
                    snapshot.insertions = snapshot.insertions.saturating_add(file.insertions);
                }
            } else {
                file.unreadable = true;
                snapshot.partial_stats = true;
            }
        } else if let Some(&(insertions, deletions, binary)) = stats.get(file.path.as_bytes()) {
            file.insertions = insertions;
            file.deletions = deletions;
            file.binary = binary;
        }
    }
    Ok(Some(snapshot))
}

fn complete_records(output: &GitCommandResult) -> &[u8] {
    let bytes = &output.stdout;
    if output.stdout_omitted {
        let end = bytes
            .iter()
            .rposition(|byte| *byte == 0)
            .map_or(0, |index| index + 1);
        &bytes[..end]
    } else {
        bytes
    }
}

fn status_files<'a>(bytes: &'a [u8], prefix: &'a [u8]) -> impl Iterator<Item = ReviewFile> + 'a {
    let mut records = bytes.split(|byte| *byte == 0);
    std::iter::from_fn(move || {
        loop {
            let record = records.next()?;
            let Some(code) = record.get(..2) else {
                continue;
            };
            let status = ReviewStatus::from_status(code);
            let previous_path = if status == ReviewStatus::Renamed {
                let old = records.next().filter(|path| !path.is_empty())?;
                old.strip_prefix(prefix)
                    .and_then(|path| std::str::from_utf8(path).ok())
                    .map(str::to_owned)
            } else {
                None
            };
            let Some(path) = record.get(3..).and_then(|path| path.strip_prefix(prefix)) else {
                continue;
            };
            return Some(ReviewFile {
                path: String::from_utf8_lossy(path).into_owned(),
                status,
                previous_path,
                valid_path: std::str::from_utf8(path).is_ok(),
                insertions: 0,
                deletions: 0,
                binary: false,
                unreadable: false,
                workspace_root: None,
            });
        }
    })
}

fn numstat(bytes: &[u8]) -> HashMap<&[u8], (usize, usize, bool)> {
    let mut stats = HashMap::new();
    let mut records = bytes.split(|byte| *byte == 0);
    while let Some(record) = records.next() {
        let mut parts = record.splitn(3, |byte| *byte == b'\t');
        let (Some(added), Some(removed), Some(mut path)) =
            (parts.next(), parts.next(), parts.next())
        else {
            continue;
        };
        if path.is_empty() {
            let _old = records.next();
            let Some(new) = records.next() else {
                break;
            };
            path = new;
        }
        let parse = |value: &[u8]| {
            std::str::from_utf8(value)
                .ok()
                .and_then(|text| text.parse().ok())
                .unwrap_or(0)
        };
        stats.insert(
            path,
            (
                parse(added),
                parse(removed),
                added == b"-" || removed == b"-",
            ),
        );
    }
    stats
}

struct Untracked {
    bytes: Vec<u8>,
    symlink: bool,
    truncated: bool,
}

impl Untracked {
    fn binary(&self) -> bool {
        self.bytes[..self.bytes.len().min(8192)].contains(&0)
    }

    fn lines(&self) -> usize {
        self.bytes.iter().filter(|byte| **byte == b'\n').count()
            + usize::from(self.bytes.last().is_some_and(|byte| *byte != b'\n'))
    }
}

fn read_untracked(root: &VerifiedDirectory, file: &ReviewFile) -> io::Result<Untracked> {
    let relative = Path::new(&file.path);
    let invalid = || {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "Expected a file inside the workspace.",
        )
    };
    if !file.valid_path
        || !relative
            .components()
            .all(|part| matches!(part, Component::Normal(_)))
    {
        return Err(invalid());
    }
    let mut contents = Untracked {
        bytes: Vec::new(),
        symlink: false,
        truncated: false,
    };
    match open_relative_file(root, relative) {
        Ok(file) => {
            contents.truncated = file.metadata()?.len() > MAX_DIFF_BYTES as u64;
            file.take(MAX_DIFF_BYTES as u64)
                .read_to_end(&mut contents.bytes)?;
        }
        Err(error) => {
            let target = read_relative_link(root, relative).map_err(|_| error)?;
            contents.symlink = true;
            contents.bytes = target.to_string_lossy().as_bytes().to_vec();
        }
    }
    Ok(contents)
}

pub(super) fn read_diff(
    workspace: &Path,
    file: &ReviewFile,
    mut run: impl FnMut(&Path, &[&str]) -> io::Result<GitCommandResult>,
) -> Result<String, String> {
    if !file.valid_path {
        return Err("The filename cannot be displayed as text.".into());
    }
    if file.status == ReviewStatus::Untracked {
        let unreadable = |error| format!("Could not read the file: {error}");
        let root = file
            .workspace_root
            .as_ref()
            .ok_or("Could not read the file: the workspace directory could not be opened.")?;
        root.verify(workspace).map_err(unreadable)?;
        let contents = read_untracked(&root.directory, file).map_err(unreadable)?;
        if contents.binary() {
            return Ok("Binary file".into());
        }
        let path = crate::command_surface::single_line(&file.path);
        let mode = if contents.symlink { "120000" } else { "100644" };
        let mut diff = format!(
            "diff --git a/{path} b/{path}\nnew file mode {mode}\n--- /dev/null\n+++ b/{path}\n@@ -0,0 +1,{} @@\n",
            contents.lines()
        );
        for line in String::from_utf8_lossy(&contents.bytes).split_inclusive('\n') {
            diff.push('+');
            diff.push_str(line);
        }
        if contents.bytes.last().is_some_and(|byte| *byte != b'\n') && !contents.truncated {
            diff.push_str("\n\\ No newline at end of file\n");
        }
        return Ok(bounded_diff(diff.as_bytes(), contents.truncated));
    }
    file.workspace_root
        .as_ref()
        .filter(|root| root.verify(workspace).is_ok())
        .ok_or(
            "The workspace directory changed or is unavailable. Refresh Review to open this diff.",
        )?;
    let bases = diff_bases(workspace, &mut run)?;
    let mut diff = Vec::new();
    let mut omitted = false;
    let operation = "read the file diff";
    for base in bases {
        let mut args = vec![
            "--literal-pathspecs",
            "diff",
            "--no-color",
            "--no-ext-diff",
            "--no-textconv",
            "--relative",
        ];
        args.extend_from_slice(base);
        args.extend(["--", &file.path]);
        args.extend(file.previous_path.as_deref());
        let output = require_success(checked(run(workspace, &args), operation)?, operation)?;
        diff.extend(output.stdout);
        omitted |= output.output_omitted;
    }
    Ok(bounded_diff(&diff, omitted))
}

fn bounded_diff(bytes: &[u8], omitted: bool) -> String {
    let mut diff = String::from_utf8_lossy(&bytes[..bytes.len().min(MAX_DIFF_BYTES)]).into_owned();
    if omitted || bytes.len() > MAX_DIFF_BYTES || diff.len() > MAX_DIFF_BYTES {
        let mut end = diff.len().min(MAX_DIFF_BYTES);
        while !diff.is_char_boundary(end) {
            end -= 1;
        }
        diff.truncate(end);
        diff.push_str(TRUNCATED);
    }
    diff
}

#[cfg(test)]
mod tests {
    use super::*;

    fn git_available(workspace: &std::path::Path) -> bool {
        git(workspace, &["--version"]).is_ok_and(|output| output.success)
    }

    fn repo_git(workspace: &std::path::Path, args: &[&str]) {
        assert!(git(workspace, args).unwrap().success, "{args:?}");
    }

    fn ready(workspace: &std::path::Path) -> ReviewSnapshot {
        read_snapshot(workspace, git).unwrap().expect("repository")
    }

    #[test]
    fn review_lists_changed_and_untracked_files_with_counts() {
        let directory = tempfile::tempdir().unwrap();
        let canonical = directory.path().canonicalize().unwrap();
        let workspace = canonical.as_path();
        if !git_available(workspace) {
            return;
        }
        repo_git(workspace, &["init", "-q"]);
        std::fs::write(workspace.join("tracked.txt"), "before\n").unwrap();
        repo_git(workspace, &["add", "tracked.txt"]);
        repo_git(
            workspace,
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
        );
        std::fs::write(workspace.join("tracked.txt"), "after\nsecond\n").unwrap();
        std::fs::write(workspace.join("new.txt"), "new\n").unwrap();
        std::fs::write(workspace.join("binary"), [0, 1]).unwrap();
        let snapshot = ready(workspace);
        assert_eq!((snapshot.insertions, snapshot.deletions), (3, 1));
        assert!(snapshot.files.iter().any(|file| file.path == "tracked.txt"
            && file.status == ReviewStatus::Modified
            && file.insertions == 2
            && file.deletions == 1));
        assert!(snapshot.files.iter().any(|file| file.path == "new.txt"
            && file.status == ReviewStatus::Untracked
            && file.insertions == 1));
        assert!(
            snapshot
                .files
                .iter()
                .any(|file| file.path == "binary" && file.binary)
        );
        let tracked = snapshot
            .files
            .iter()
            .find(|file| file.path == "tracked.txt")
            .unwrap();
        assert!(
            read_diff(workspace, tracked, git)
                .unwrap()
                .contains("+second")
        );
    }

    #[test]
    fn refreshing_an_open_diff_uses_the_replaced_workspace() {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

        use super::super::{ReviewState, handle_key, with_worker};
        use crate::protocol::TuiEvent;
        use crate::types::AppState;

        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        let workspace = root.join("workspace");
        let replacement = root.join("replacement");
        for (path, edit) in [
            (&workspace, "original workspace edit\n"),
            (&replacement, "replacement workspace edit\n"),
        ] {
            std::fs::create_dir(path).unwrap();
            if !git_available(path) {
                return;
            }
            repo_git(path, &["init", "-q"]);
            std::fs::write(path.join("notes.txt"), "original notes\n").unwrap();
            repo_git(path, &["add", "notes.txt"]);
            std::fs::write(path.join("notes.txt"), edit).unwrap();
        }

        let before = ready(&workspace);
        let [tracked] = before.files.as_slice() else {
            panic!("expected one tracked row, got {:?}", before.files);
        };
        assert_eq!(tracked.path, "notes.txt");
        let diff = read_diff(&workspace, tracked, git).unwrap();
        assert!(diff.contains("+original workspace edit"), "{diff}");

        let (events, results) = crossbeam_channel::unbounded();
        let mut state = AppState::new(
            crossbeam_channel::unbounded().0,
            "test".into(),
            "mock".into(),
            workspace.display().to_string(),
        );
        state.console_event_tx = Some(events);
        state.console = Some(Default::default());
        state.console.as_mut().unwrap().review.state = ReviewState::Ready(before);
        std::fs::rename(&workspace, root.join("moved")).unwrap();
        std::fs::rename(&replacement, &workspace).unwrap();
        let timeout = std::time::Duration::from_secs(4);
        with_worker(|| {
            handle_key(
                &mut state,
                KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            );
            let stale = results.recv_timeout(timeout).unwrap();
            assert!(matches!(
                &stale,
                TuiEvent::ReviewDiffLoaded { result: Err(error), .. }
                    if error.contains("Refresh Review")
            ));
            state.update(stale);

            handle_key(
                &mut state,
                KeyEvent::new(KeyCode::Char('r'), KeyModifiers::NONE),
            );
            let review = &state.console.as_ref().unwrap().review;
            assert!(
                review
                    .diff
                    .as_ref()
                    .is_some_and(|diff| diff.result.is_none())
            );
            state.update(results.recv_timeout(timeout).unwrap());
            state.update(results.recv_timeout(timeout).unwrap());
            let review = &state.console.as_ref().unwrap().review;
            let diff = review
                .diff
                .as_ref()
                .unwrap()
                .result
                .as_ref()
                .unwrap()
                .as_ref()
                .unwrap();
            assert!(diff.contains("+replacement workspace edit"), "{diff}");
        });
    }

    #[cfg(unix)]
    #[test]
    fn review_shows_untracked_changes_in_a_symlinked_workspace() {
        let directory = tempfile::tempdir().unwrap();
        let parent = directory.path().canonicalize().unwrap();
        let repository = parent.join("repo");
        let workspace = parent.join("workspace");
        std::fs::create_dir(&repository).unwrap();
        std::os::unix::fs::symlink(&repository, &workspace).unwrap();
        if !git_available(&workspace) {
            return;
        }
        repo_git(&workspace, &["init", "-q"]);
        std::fs::write(workspace.join("todo.md"), "Write the review\n").unwrap();

        let snapshot = ready(&workspace);
        let [file] = snapshot.files.as_slice() else {
            panic!("expected one file, got {:?}", snapshot.files);
        };
        assert_eq!(file.path, "todo.md");
        assert_eq!((file.insertions, file.deletions), (1, 0));
        assert_eq!((snapshot.insertions, snapshot.deletions), (1, 0));
        assert!(!snapshot.partial_stats);
        let diff = read_diff(&workspace, file, git).unwrap();
        assert!(diff.contains("+Write the review"), "{diff}");
    }

    #[test]
    fn nested_workspace_review_only_lists_its_own_changes() {
        let directory = tempfile::tempdir().unwrap();
        let repo = directory.path().canonicalize().unwrap();
        if !git_available(&repo) {
            return;
        }
        let workspace = repo.join("nested");
        let outside = repo.join("outside");
        repo_git(&repo, &["init", "-q"]);
        std::fs::write(repo.join(".gitignore"), "ignored.txt\n").unwrap();
        for path in [&workspace, &outside] {
            std::fs::create_dir(path).unwrap();
            std::fs::write(path.join("tracked.txt"), "first line\n").unwrap();
            std::fs::write(path.join("old.txt"), "rename this file content\n").unwrap();
        }
        repo_git(&repo, &["add", "."]);
        repo_git(
            &repo,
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
        );
        for (prefix, path) in [("nested", &workspace), ("outside", &outside)] {
            std::fs::write(path.join("tracked.txt"), format!("{prefix} edited\n")).unwrap();
            std::fs::write(path.join("new.txt"), format!("{prefix} untracked\n")).unwrap();
            std::fs::write(path.join("ignored.txt"), format!("{prefix} ignored\n")).unwrap();
            repo_git(
                &repo,
                &[
                    "mv",
                    &format!("{prefix}/old.txt"),
                    &format!("{prefix}/renamed.txt"),
                ],
            );
        }
        let snapshot = ready(&workspace);
        let rows: Vec<_> = snapshot
            .files
            .iter()
            .map(|file| (file.path.as_str(), file.status))
            .collect();
        assert_eq!(
            rows,
            [
                ("renamed.txt", ReviewStatus::Renamed),
                ("tracked.txt", ReviewStatus::Modified),
                ("new.txt", ReviewStatus::Untracked)
            ]
        );
        assert_eq!((snapshot.insertions, snapshot.deletions), (2, 1));
        for (file, marker) in snapshot.files.iter().zip([
            "rename from old.txt",
            "+nested edited",
            "+nested untracked",
        ]) {
            let diff = read_diff(&workspace, file, git).unwrap();
            assert!(diff.contains(marker) && !diff.contains("outside"), "{diff}");
        }
    }

    #[test]
    fn unborn_review_shows_changes_staged_for_the_first_commit() {
        let directory = tempfile::tempdir().unwrap();
        let canonical = directory.path().canonicalize().unwrap();
        let workspace = canonical.as_path();
        if !git_available(workspace) {
            return;
        }
        repo_git(workspace, &["init", "-q"]);
        std::fs::write(workspace.join("staged.txt"), "staged\n").unwrap();
        repo_git(workspace, &["add", "staged.txt"]);
        let snapshot = ready(workspace);
        assert_eq!(snapshot.files[0].status, ReviewStatus::Added);
        assert_eq!(snapshot.insertions, 1);
        assert!(
            read_diff(workspace, &snapshot.files[0], git)
                .unwrap()
                .contains("+staged")
        );
    }

    #[test]
    fn unborn_sha256_review_shows_staged_and_unstaged_edits() {
        let directory = tempfile::tempdir().unwrap();
        let workspace = directory.path().canonicalize().unwrap();
        if !git(&workspace, &["init", "-q", "--object-format=sha256"])
            .is_ok_and(|output| output.success)
        {
            return;
        }
        std::fs::write(workspace.join("staged.txt"), "staged\n").unwrap();
        repo_git(&workspace, &["add", "staged.txt"]);
        std::fs::write(workspace.join("staged.txt"), "staged\nunstaged\n").unwrap();
        let snapshot = ready(&workspace);
        assert_eq!((snapshot.insertions, snapshot.deletions), (2, 0));
        let diff = read_diff(&workspace, &snapshot.files[0], git).unwrap();
        assert!(
            diff.contains("+staged") && diff.contains("+unstaged"),
            "{diff}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn review_marks_files_unreadable_when_the_workspace_directory_moves_after_listing() {
        let directory = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(directory.path()).unwrap();
        let workspace = root.join("workspace");
        let other = root.join("other");
        for (path, contents) in [(&workspace, "original\n"), (&other, "outside\noutside\n")] {
            std::fs::create_dir(path).unwrap();
            if !git_available(path) {
                return;
            }
            repo_git(path, &["init", "-q"]);
            std::fs::write(path.join("notes.txt"), contents).unwrap();
        }
        let listed = read_snapshot(&workspace, |path, args| {
            let output = git(path, args)?;
            if args.first() == Some(&"status") {
                std::fs::rename(&workspace, root.join("moved"))?;
                std::os::unix::fs::symlink(&other, &workspace)?;
            }
            Ok(output)
        })
        .unwrap()
        .unwrap();
        assert_eq!(listed.files[0].path, "notes.txt");
        assert!(listed.files[0].unreadable);
        assert_eq!(
            listed.files[0].insertions, 0,
            "the original workspace was moved"
        );
        assert!(listed.partial_stats);
        assert!(
            read_diff(&workspace, &listed.files[0], git)
                .unwrap_err()
                .contains("Could not read the file")
        );
    }

    #[test]
    fn review_outside_a_repository_says_so() {
        let directory = tempfile::tempdir().unwrap();
        if !git_available(directory.path()) {
            return;
        }
        assert!(read_snapshot(directory.path(), git).unwrap().is_none());
    }

    #[test]
    fn review_caps_files_and_diff_and_reports_timeouts() {
        let status: String = (0..10_000)
            .map(|index| format!(" M file-{index:05}\0"))
            .collect();
        let output = |stdout: Vec<u8>| crate::git_command::GitCommandResult {
            stderr: Vec::new(),
            success: true,
            exit_code: Some(0),
            timed_out: false,
            output_omitted: false,
            stdout_omitted: false,
            stdout,
        };
        let workspace = std::path::Path::new(".");
        let snapshot = read_snapshot(workspace, |_, args| {
            Ok(output(match args {
                ["rev-parse", "--is-inside-work-tree"] => b"true\n".to_vec(),
                ["status", ..] => status.as_bytes().to_vec(),
                _ => Vec::new(),
            }))
        })
        .unwrap()
        .unwrap();
        assert_eq!((snapshot.files.len(), snapshot.more_files), (500, 9500));
        let diff = read_diff(workspace, &snapshot.files[0], |_, args| {
            Ok(output(if args[0] == "rev-parse" {
                vec![]
            } else {
                vec![b'x'; MAX_DIFF_BYTES + 1]
            }))
        })
        .unwrap();
        assert!(diff.ends_with("… diff truncated"));
        assert!(diff.len() <= MAX_DIFF_BYTES + "\n… diff truncated".len());
        let failure = read_snapshot(workspace, |_, _| {
            Ok(crate::git_command::GitCommandResult {
                timed_out: true,
                ..output(Vec::new())
            })
        })
        .unwrap_err();
        assert!(failure.contains("timed out"), "{failure}");
    }

    #[test]
    fn review_keeps_available_rows_when_git_omits_part_of_the_file_list() {
        let status: String = (0..600)
            .map(|index| format!(" M {index:05}-{}\0", "p".repeat(110)))
            .collect();
        let snapshot = read_snapshot(std::path::Path::new("."), |_, args| {
            let (stdout, output_omitted) = match args {
                ["rev-parse", "--is-inside-work-tree"] => (b"true\n".to_vec(), false),
                ["status", ..] => (format!("{status} M partial-record").into_bytes(), true),
                _ => (Vec::new(), false),
            };
            Ok(GitCommandResult {
                stderr: Vec::new(),
                success: true,
                exit_code: Some(0),
                timed_out: false,
                output_omitted,
                stdout_omitted: output_omitted,
                stdout,
            })
        })
        .unwrap()
        .unwrap();
        assert_eq!(snapshot.files.len(), 500);
        assert_eq!(snapshot.more_files, 100);
        assert!(snapshot.partial_status);
    }

    #[cfg(unix)]
    #[test]
    fn review_displays_untracked_link_targets_without_opening_them() {
        let directory = tempfile::tempdir().unwrap();
        let workspace = directory.path().canonicalize().unwrap().join("repo");
        std::fs::create_dir(&workspace).unwrap();
        if !git_available(&workspace) {
            return;
        }
        repo_git(&workspace, &["init", "-q"]);
        std::fs::write(
            directory.path().join("outside.txt"),
            "Outside file contents",
        )
        .unwrap();
        std::os::unix::fs::symlink("../outside.txt", workspace.join("link")).unwrap();
        std::os::unix::fs::symlink("missing", workspace.join("dangling")).unwrap();
        let snapshot = ready(&workspace);
        for (name, target) in [("link", "../outside.txt"), ("dangling", "missing")] {
            let file = snapshot
                .files
                .iter()
                .find(|file| file.path == name)
                .unwrap();
            let diff = read_diff(&workspace, file, git).unwrap();
            assert!(
                diff.contains(&format!("+{target}")) && diff.contains("120000"),
                "{diff}"
            );
            assert!(!diff.contains("Outside file contents"));
        }
    }
}
