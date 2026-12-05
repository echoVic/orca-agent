use super::*;

pub(super) struct ReviewFixture {
    pub(super) directory: tempfile::TempDir,
    pub(super) state: AppState,
    events: crossbeam_channel::Receiver<TuiEvent>,
}

impl ReviewFixture {
    pub(super) fn new() -> Option<Self> {
        let directory = tempfile::tempdir().unwrap();
        if !init_test_repository(directory.path()) {
            return None;
        }
        let mut state = AppState::new(
            crossbeam_channel::unbounded().0,
            "test".into(),
            "mock".into(),
            directory
                .path()
                .canonicalize()
                .unwrap()
                .display()
                .to_string(),
        );
        let (sender, events) = crossbeam_channel::unbounded();
        state.console_event_tx = Some(sender);
        state.console = Some(Default::default());
        Some(Self {
            directory,
            state,
            events,
        })
    }

    fn set_file(&self, name: &str, contents: &str) {
        std::fs::write(self.directory.path().join(name), contents).unwrap();
    }

    pub(super) fn git(&self, args: &[&str]) -> String {
        let output = git(self.directory.path(), args).unwrap();
        assert!(
            output.success,
            "{args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap()
    }

    pub(super) fn seed(&self, name: &str, contents: &str) {
        self.set_file(name, contents);
        self.git(&["--literal-pathspecs", "add", "--", name]);
        self.git(&[
            "-c",
            "user.name=Orca Test",
            "-c",
            "user.email=orca@example.invalid",
            "-c",
            "commit.gpgsign=false",
            "-c",
            "core.hooksPath=.git/fixture-hooks",
            "commit",
            "-qm",
            "fixture",
        ]);
    }

    pub(super) fn load(&mut self) {
        refresh(&mut self.state);
        self.receive();
    }

    pub(super) fn press(&mut self, key: KeyCode) {
        handle_key(
            &mut self.state,
            KeyEvent::new(key, crossterm::event::KeyModifiers::NONE),
        );
    }

    pub(super) fn receive(&mut self) {
        let event = self
            .events
            .recv_timeout(std::time::Duration::from_secs(12))
            .expect("Review should deliver a worker result");
        self.state.update(event);
    }

    fn write(&mut self) {
        self.press(KeyCode::Char('s'));
        self.receive();
        self.receive();
    }

    fn title_status(&self) -> Option<&str> {
        self.state
            .console
            .as_ref()
            .unwrap()
            .review
            .title_status(false)
    }

    pub(super) fn screen(&mut self) -> String {
        let theme = Theme::named(orca_core::config::ThemeName::Dark);
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(45, 20)).unwrap();
        let review = &mut self.state.console.as_mut().unwrap().review;
        terminal
            .draw(|frame| {
                render_review(
                    frame,
                    frame.area(),
                    review,
                    &theme,
                    self.state.review_write.is_some(),
                )
            })
            .unwrap();
        terminal.backend().to_string()
    }
}

#[test]
fn review_groups_staged_and_unstaged_changes() {
    let Some(mut fixture) = ReviewFixture::new() else {
        return;
    };
    fixture.set_file("staged.txt", "in index\n");
    fixture.git(&["add", "--", "staged.txt"]);
    fixture.set_file("unstaged.txt", "in worktree\n");
    with_worker(|| {
        fixture.load();
        let screen = fixture.screen();
        let positions = ["Staged", "A staged.txt", "Changes", "? unstaged.txt"].map(|text| {
            screen
                .find(text)
                .unwrap_or_else(|| panic!("Missing {text} in {screen}"))
        });
        assert!(
            positions.windows(2).all(|pair| pair[0] < pair[1]),
            "{screen}"
        );
    });
}

#[test]
fn a_partly_staged_file_appears_in_both_groups_and_moves_whole() {
    let Some(mut fixture) = ReviewFixture::new() else {
        return;
    };
    fixture.seed("notes.txt", "base\n");
    fixture.set_file("notes.txt", "staged line\n");
    fixture.git(&["add", "--", "notes.txt"]);
    fixture.set_file("notes.txt", "unstaged line\n");
    with_worker(|| {
        fixture.load();
        let screen = fixture.screen();
        assert_eq!(screen.matches("M notes.txt").count(), 2, "{screen}");
        fixture.press(KeyCode::Enter);
        fixture.receive();
        let screen = fixture.screen();
        assert!(
            screen.contains("staged line") && !screen.contains("unstaged line"),
            "{screen}"
        );
        fixture.state.console.as_mut().unwrap().review.diff = None;
        fixture.press(KeyCode::Down);
        fixture.press(KeyCode::Enter);
        fixture.receive();
        let screen = fixture.screen();
        assert!(
            screen.contains("unstaged line") && !screen.contains("base"),
            "{screen}"
        );
        fixture.state.console.as_mut().unwrap().review.diff = None;
        fixture.write();
        assert_eq!(fixture.git(&["status", "--porcelain"]), "M  notes.txt\n");
        assert_eq!(fixture.screen().matches("M notes.txt").count(), 1);
        fixture.write();
        assert_eq!(fixture.git(&["status", "--porcelain"]), " M notes.txt\n");
        assert_eq!(fixture.screen().matches("M notes.txt").count(), 1);
    });
}

#[test]
fn s_stages_and_unstages_a_file() {
    let Some(mut fixture) = ReviewFixture::new() else {
        return;
    };
    fixture.seed("note[1].txt", "before\n");
    fixture.set_file("note[1].txt", "after\n");
    with_worker(|| {
        fixture.load();
        fixture.write();
        assert_eq!(fixture.title_status(), Some("Staged note[1].txt"));
        assert_eq!(fixture.git(&["show", ":note[1].txt"]), "after\n");
        fixture.write();
        assert_eq!(fixture.title_status(), Some("Unstaged note[1].txt"));
        assert_eq!(fixture.git(&["show", ":note[1].txt"]), "before\n");
        assert_eq!(
            std::fs::read_to_string(fixture.directory.path().join("note[1].txt")).unwrap(),
            "after\n"
        );
    });
}

#[test]
fn staging_a_deleted_file_leaves_its_replacement_directory_untracked() {
    let Some(mut fixture) = ReviewFixture::new() else {
        return;
    };
    fixture.seed("notes", "old\n");
    let directory = fixture.directory.path().join("notes");
    std::fs::remove_file(&directory).unwrap();
    std::fs::create_dir(&directory).unwrap();
    fixture.set_file("notes/draft.txt", "draft\n");
    with_worker(|| {
        fixture.load();
        fixture.write();
        assert_eq!(
            fixture.git(&["diff", "--cached", "--name-status"]),
            "D\tnotes\n"
        );
        assert_eq!(
            fixture.git(&["ls-files", "--others", "--exclude-standard"]),
            "notes/draft.txt\n"
        );
    });
}

#[test]
fn staging_a_deleted_row_refuses_a_file_restored_since_review() {
    let Some(mut fixture) = ReviewFixture::new() else {
        return;
    };
    fixture.seed("notes.txt", "old\n");
    std::fs::remove_file(fixture.directory.path().join("notes.txt")).unwrap();
    with_worker(|| {
        fixture.load();
        fixture.set_file("notes.txt", "restored\n");
        fixture.write();
        assert_eq!(fixture.git(&["show", ":notes.txt"]), "old\n");
        assert!(fixture.screen().contains("This file changed"));
    });
}

#[test]
fn s_in_a_diff_stages_only_the_selected_hunk() {
    let Some(mut fixture) = ReviewFixture::new() else {
        return;
    };
    let base: String = (1..=24).map(|line| format!("line {line}\n")).collect();
    let path = "nested dir/notes file.txt";
    let nested = fixture.directory.path().join("nested dir");
    std::fs::create_dir(&nested).unwrap();
    fixture.state.workspace_path = nested.canonicalize().unwrap().display().to_string();
    fixture.seed(path, &base);
    let second_only = base.replace("line 20\n", "changed last\n");
    let edited = second_only.replace("line 2\n", "line 2\nfirst insertion\nsecond insertion\n");
    fixture.set_file(path, &edited);
    with_worker(|| {
        fixture.load();
        fixture.press(KeyCode::Enter);
        fixture.receive();
        fixture.press(KeyCode::Down);
        fixture.write();
        fixture.receive();
        assert_eq!(
            fixture.title_status(),
            Some("Staged a hunk in notes file.txt")
        );
        assert_eq!(
            fixture.git(&["show", ":nested dir/notes file.txt"]),
            second_only
        );
        fixture.state.console.as_mut().unwrap().review.diff = None;
        fixture.press(KeyCode::Up);
        fixture.press(KeyCode::Enter);
        fixture.receive();
        fixture.write();
        assert_eq!(
            fixture.title_status(),
            Some("Unstaged a hunk in notes file.txt")
        );
        assert_eq!(fixture.git(&["show", ":nested dir/notes file.txt"]), base);
        assert_eq!(
            std::fs::read_to_string(fixture.directory.path().join(path)).unwrap(),
            edited
        );
    });
}

#[test]
fn untracked_files_stage_with_s() {
    let Some(mut fixture) = ReviewFixture::new() else {
        return;
    };
    fixture.set_file("new.txt", "first commit\n");
    with_worker(|| {
        fixture.load();
        fixture.write();
        assert_eq!(fixture.git(&["show", ":new.txt"]), "first commit\n");
        fixture.write();
        assert_eq!(fixture.git(&["status", "--porcelain"]), "?? new.txt\n");
    });
}

fn configure_commit(fixture: &ReviewFixture) {
    fixture.git(&["config", "--local", "user.name", "Orca Test"]);
    fixture.git(&["config", "--local", "user.email", "orca@example.invalid"]);
    fixture.git(&["config", "--local", "commit.gpgsign", "false"]);
    fixture.git(&["config", "--local", "core.hooksPath", ".git/review-hooks"]);
}

fn type_message(fixture: &mut ReviewFixture, message: &str) {
    for character in message.chars() {
        if character == '\n' {
            handle_key(
                &mut fixture.state,
                KeyEvent::new(KeyCode::Char('j'), crossterm::event::KeyModifiers::CONTROL),
            );
        } else {
            fixture.press(KeyCode::Char(character));
        }
    }
}

#[test]
fn c_with_nothing_staged_shows_the_notice() {
    let Some(mut fixture) = ReviewFixture::new() else {
        return;
    };
    fixture.set_file("unstaged.txt", "untracked\n");
    with_worker(|| {
        fixture.load();
        fixture.press(KeyCode::Char('c'));
        let screen = fixture.screen();
        assert!(
            screen.contains("Nothing is staged. s stages the") && !screen.contains("Message"),
            "{screen}"
        );
    });
}

#[test]
fn c_commits_the_staged_changes_with_the_message() {
    let Some(mut fixture) = ReviewFixture::new() else {
        return;
    };
    configure_commit(&fixture);
    fixture.set_file("notes.txt", "stage me\n");
    fixture.git(&["add", "--", "notes.txt"]);
    fixture.set_file("notes.txt", "stage me\nkeep me out\n");
    with_worker(|| {
        fixture.load();
        fixture.press(KeyCode::Char('c'));
        type_message(&mut fixture, "Update notes\nExplain the change");
        fixture.press(KeyCode::Enter);
        fixture.receive();
        fixture.receive();
        fixture.receive();
        assert_eq!(
            fixture.git(&["log", "-1", "--format=%B"]),
            "Update notes\n\nExplain the change\n\n"
        );
        assert_eq!(fixture.git(&["show", "HEAD:notes.txt"]), "stage me\n");
        assert_eq!(fixture.git(&["status", "--porcelain"]), " M notes.txt\n");
        let short = fixture.git(&["rev-parse", "--short", "HEAD"]);
        let review = &fixture.state.console.as_ref().unwrap().review;
        assert_eq!(
            review.title_status(false),
            Some(format!("Committed {} Update notes", short.trim()).as_str())
        );
        fixture.press(KeyCode::Down);
        assert_eq!(
            fixture
                .state
                .console
                .as_ref()
                .unwrap()
                .review
                .title_status(false),
            None
        );
    });
}

#[test]
fn escape_cancels_commit_preparation_and_keeps_the_message() {
    use crate::console::{ConsoleFocus, DetailsTab};
    use std::time::Duration;

    let Some(mut fixture) = ReviewFixture::new() else {
        return;
    };
    configure_commit(&fixture);
    fixture.set_file("notes.txt", "staged\n");
    fixture.git(&["add", "notes.txt"]);
    with_worker(|| {
        fixture.load();
        let (release, blocked) = crossbeam_channel::bounded(1);
        let (started, running) = crossbeam_channel::bounded(1);
        let console = fixture.state.console.as_mut().unwrap();
        console.details_tab = DetailsTab::Review;
        console.focus = ConsoleFocus::Details;
        console.review.prepare_git = Some(Box::new(move |path, args| {
            if args == ["write-tree"] {
                started.send(()).unwrap();
                blocked.recv_timeout(Duration::from_secs(4)).unwrap();
            }
            git(path, args)
        }));
        fixture.press(KeyCode::Char('c'));
        type_message(&mut fixture, "Keep these notes");
        fixture.press(KeyCode::Enter);
        running.recv_timeout(Duration::from_secs(4)).unwrap();
        assert!(escape(&mut fixture.state));
        release.send(()).unwrap();
        fixture.receive();

        let review = &fixture.state.console.as_ref().unwrap().review;
        assert!(fixture.state.review_write.is_none());
        assert_eq!(review.title_status(false), None);
        assert_eq!(
            review.commit.as_ref().unwrap().message(),
            "Keep these notes"
        );
        assert_eq!(fixture.git(&["status", "--porcelain"]), "A  notes.txt\n");
    });
}

#[test]
fn a_rejected_commit_keeps_the_form_and_shows_the_hook_output() {
    let Some(mut fixture) = ReviewFixture::new() else {
        return;
    };
    configure_commit(&fixture);
    fixture.seed("notes.txt", "before\n");
    let before = fixture.git(&["rev-parse", "HEAD"]);
    let hooks = fixture.directory.path().join(".git/review-hooks");
    std::fs::create_dir(&hooks).unwrap();
    let hook = hooks.join("pre-commit");
    std::fs::write(
        &hook,
        "#!/bin/sh\nprintf 'Hook setup one\\nHook setup two\\nHook setup three\\nHook setup four\\nHook says fix the notes\\n' >&2\nexit 1\n",
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    fixture.set_file("notes.txt", "after\n");
    fixture.git(&["add", "--", "notes.txt"]);
    with_worker(|| {
        fixture.load();
        fixture.press(KeyCode::Char('c'));
        type_message(&mut fixture, "Keep this message");
        fixture.press(KeyCode::Enter);
        fixture.receive();
        fixture.receive();
        fixture.receive();
        let screen = fixture.screen();
        assert!(
            screen.contains("Message  Keep this message")
                && screen.contains("Hook says fix the notes"),
            "{screen}"
        );
        assert!(screen.contains("PgUp/PgDn for hook output"), "{screen}");
        fixture.press(KeyCode::PageUp);
        assert!(fixture.screen().contains("Hook setup one"));
        assert_eq!(fixture.git(&["rev-parse", "HEAD"]), before);
        assert_eq!(fixture.git(&["status", "--porcelain"]), "M  notes.txt\n");
    });
}

#[test]
fn scrolling_past_the_selection_does_not_stage_a_hidden_hunk() {
    let Some(mut fixture) = ReviewFixture::new() else {
        return;
    };
    let base: String = (1..=70).map(|line| format!("line {line}\n")).collect();
    fixture.seed("notes.txt", &base);
    let first = (0..40)
        .map(|line| format!("inserted {line}\n"))
        .collect::<String>();
    let second = base.replace("line 60\n", "changed last\n");
    fixture.set_file(
        "notes.txt",
        &second.replace("line 2\n", &format!("line 2\n{first}")),
    );
    with_worker(|| {
        fixture.load();
        fixture.press(KeyCode::Enter);
        fixture.receive();
        fixture.screen();
        for _ in 0..4 {
            fixture.press(KeyCode::PageDown);
        }
        let screen = fixture.screen();
        assert!(
            screen.contains("changed last") && !screen.contains("s to stage hunk"),
            "{screen}"
        );
        fixture.press(KeyCode::Char('s'));
        assert!(fixture.state.review_write.is_none());
        assert_eq!(fixture.git(&["show", ":notes.txt"]), base);
        fixture.press(KeyCode::Down);
        fixture.write();
        assert_eq!(fixture.git(&["show", ":notes.txt"]), second);
        fixture.receive();
    });
}

#[test]
fn a_changed_index_rejects_the_displayed_zero_context_insertion() {
    let Some(mut fixture) = ReviewFixture::new() else {
        return;
    };
    fixture.seed("notes.txt", "same\nrepeat\nsame\nrepeat\n");
    fixture.git(&["config", "diff.context", "0"]);
    let edited = "same\nrepeat\nsame\ninserted\nrepeat\n";
    fixture.set_file("notes.txt", edited);
    with_worker(|| {
        fixture.load();
        fixture.press(KeyCode::Enter);
        fixture.receive();
        let replacement = "new header\nsame\nrepeat\nsame\nrepeat\n";
        fixture.set_file("notes.txt", replacement);
        fixture.git(&["add", "notes.txt"]);
        fixture.set_file("notes.txt", &format!("new header\n{edited}"));
        let index = fixture.directory.path().join(".git/index");
        let before = std::fs::read(&index).unwrap();
        fixture.write();
        assert_eq!(std::fs::read(index).unwrap(), before);
        assert_eq!(fixture.git(&["show", ":notes.txt"]), replacement);
        assert_eq!(
            fixture
                .state
                .console
                .as_ref()
                .unwrap()
                .review
                .notice
                .as_ref()
                .unwrap()
                .as_ref()
                .unwrap_err(),
            "This file changed since Review read it. Refresh Review."
        );
    });
}

#[test]
fn an_untracked_hunk_stages_the_bytes_review_displayed() {
    let Some(mut fixture) = ReviewFixture::new() else {
        return;
    };
    fixture.set_file("notes.txt", "shown\nlast line without a newline");
    with_worker(|| {
        fixture.load();
        fixture.press(KeyCode::Enter);
        fixture.receive();
        fixture.set_file("notes.txt", "replacement\n");
        fixture.write();
        assert_eq!(
            fixture.git(&["show", ":notes.txt"]),
            "shown\nlast line without a newline"
        );
    });
}

#[cfg(unix)]
#[test]
fn cancelling_a_running_post_commit_hook_reports_the_commit_and_closes_the_form() {
    use std::io::Read;
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::PermissionsExt;

    let Some(mut fixture) = ReviewFixture::new() else {
        return;
    };
    configure_commit(&fixture);
    fixture.seed("notes.txt", "base\n");
    let parent = fixture.git(&["rev-parse", "HEAD"]);
    let hooks = fixture.directory.path().join(".git/review-hooks");
    std::fs::create_dir(&hooks).unwrap();
    let hook = hooks.join("post-commit");
    let reached = hooks.join("reached");
    assert!(
        std::process::Command::new("mkfifo")
            .arg(&reached)
            .arg(hooks.join("hold"))
            .status()
            .unwrap()
            .success()
    );
    let mut reached = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(reached)
        .unwrap();
    std::fs::write(
        &hook,
        "#!/bin/sh\nprintf R > .git/review-hooks/reached\nread -r release < .git/review-hooks/hold\n",
    )
    .unwrap();
    std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o700)).unwrap();
    fixture.set_file("notes.txt", "staged\n");
    fixture.git(&["add", "notes.txt"]);
    with_worker(|| {
        fixture.load();
        fixture.press(KeyCode::Char('c'));
        type_message(&mut fixture, "Published notes");
        fixture.press(KeyCode::Enter);
        fixture.receive();
        let mut signal = libc::pollfd {
            fd: reached.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: poll borrows one initialized descriptor for the duration of the call.
        assert_eq!(unsafe { libc::poll(&mut signal, 1, 12_000) }, 1);
        assert_ne!(signal.revents & libc::POLLIN, 0, "hook did not signal");
        let mut ready = [0];
        reached.read_exact(&mut ready).unwrap();
        assert_eq!(ready, *b"R");
        let console = fixture.state.console.as_mut().unwrap();
        console.details_tab = crate::console::DetailsTab::Review;
        console.focus = crate::console::ConsoleFocus::Details;
        assert!(escape(&mut fixture.state), "Review should cancel the hook");
        fixture.receive();
        assert_eq!(fixture.git(&["rev-parse", "HEAD^"]), parent);
        let short = fixture.git(&["rev-parse", "--short", "HEAD"]);
        let review = &fixture.state.console.as_ref().unwrap().review;
        assert_eq!(
            review.title_status(false),
            Some(
                format!(
                    "Committed {} Published notes (cancelled after the commit)",
                    short.trim()
                )
                .as_str()
            )
        );
        assert!(!review.has_commit_form());
    });
}

#[test]
fn writes_wait_for_a_snapshot_started_after_the_previous_write() {
    let Some(mut fixture) = ReviewFixture::new() else {
        return;
    };
    fixture.set_file("notes.txt", "stage this\n");
    with_worker(|| {
        fixture.load();
        refresh(&mut fixture.state);
        let stale = fixture
            .events
            .recv_timeout(std::time::Duration::from_secs(12))
            .unwrap();
        fixture.press(KeyCode::Char('s'));
        fixture.receive();
        fixture.state.update(stale);
        let screen = fixture.screen();
        assert!(!screen.contains("s to stage file"), "{screen}");
        fixture.press(KeyCode::Char('c'));
        assert!(fixture.screen().contains("Refreshing Review…"));
        assert!(
            !fixture
                .state
                .console
                .as_ref()
                .unwrap()
                .review
                .has_commit_form()
        );
        fixture.receive();
        assert!(fixture.screen().contains("c to commit"));
        fixture.press(KeyCode::Char('c'));
        assert!(
            fixture
                .state
                .console
                .as_ref()
                .unwrap()
                .review
                .has_commit_form()
        );
    });
}

#[test]
fn a_write_refreshes_review_without_leaking_into_a_reopened_console() {
    let Some(mut fixture) = ReviewFixture::new() else {
        return;
    };
    fixture.set_file("notes.txt", "stage this\n");
    with_worker(|| {
        fixture.load();
        fixture.press(KeyCode::Char('s'));
        fixture.state.console = Some(Default::default());
        refresh(&mut fixture.state);
        assert!(fixture.state.review_write.is_some());
        fixture.receive();
        assert_eq!(
            fixture
                .state
                .console
                .as_ref()
                .unwrap()
                .review
                .title_status(false),
            None
        );
        fixture.receive();
        assert!(fixture.screen().contains("c to commit"));
    });
}

#[test]
fn switching_conversations_drops_the_old_commit_form_and_its_result() {
    let Some(mut fixture) = ReviewFixture::new() else {
        return;
    };
    configure_commit(&fixture);
    fixture.set_file("notes.txt", "commit this\n");
    fixture.git(&["add", "notes.txt"]);
    with_worker(|| {
        fixture.load();
        fixture.press(KeyCode::Char('c'));
        type_message(&mut fixture, "First conversation");
        fixture.press(KeyCode::Enter);
        fixture.receive();
        fixture.state.reset_view_projection();
        assert!(
            !fixture
                .state
                .console
                .as_ref()
                .unwrap()
                .review
                .has_commit_form()
        );
        assert!(fixture.state.review_write.is_some());
        fixture.receive();
        assert_eq!(
            fixture
                .state
                .console
                .as_ref()
                .unwrap()
                .review
                .title_status(false),
            None
        );
        fixture.receive();
        assert!(!fixture.screen().contains("c to commit"));
    });
}

#[test]
fn a_replaced_git_directory_cannot_receive_a_review_write() {
    let Some(mut fixture) = ReviewFixture::new() else {
        return;
    };
    fixture.set_file("notes.txt", "do not stage in the replacement\n");
    with_worker(|| {
        fixture.load();
        let root = fixture.directory.path();
        std::fs::rename(root.join(".git"), root.join("original-git")).unwrap();
        assert!(init_test_repository(root));
        fixture.write();
        assert!(fixture.git(&["ls-files"]).is_empty());
        assert!(fixture.screen().contains("repository directory changed"));
    });
}

#[test]
fn hunk_index_update_excludes_concurrent_git_add() {
    let Some(mut fixture) = ReviewFixture::new() else {
        return;
    };
    fixture.seed("notes.txt", "base\n");
    fixture.set_file("notes.txt", "hunk\n");
    let workspace = fixture.directory.path().to_owned();
    with_worker(|| {
        fixture.load();
        let file = git::read_snapshot(&workspace, git)
            .unwrap()
            .unwrap()
            .files
            .remove(0);
        let diff = git::read_diff(&workspace, &file, git).unwrap();
        let patch = diff.action(hunks::positions(&diff)[0].text(&diff)).unwrap();
        git::AFTER_HUNK_INDEX_CHECK.with(|hook| {
            let workspace = workspace.clone();
            hook.replace(Some(Box::new(move || {
                std::fs::write(workspace.join("notes.txt"), "concurrent\n").unwrap();
                let add = git(&workspace, &["add", "--", "notes.txt"]).unwrap();
                assert!(!add.success, "concurrent git add took the index lock");
                assert!(String::from_utf8_lossy(&add.stderr).contains("index.lock"));
            })));
        });
        assert!(git::write(&workspace, ReviewWrite::StageHunk { file, patch }).is_ok());
        assert_eq!(fixture.git(&["show", ":notes.txt"]), "hunk\n");
        fixture.git(&["add", "--", "notes.txt"]);
        assert_eq!(fixture.git(&["show", ":notes.txt"]), "concurrent\n");
    });
}

#[test]
fn unstaging_a_hunk_refuses_a_changed_head_base() {
    let Some(fixture) = ReviewFixture::new() else {
        return;
    };
    fixture.seed("notes.txt", "first base\n");
    fixture.seed("notes.txt", "second base\n");
    fixture.set_file("notes.txt", "staged\n");
    fixture.git(&["add", "notes.txt"]);
    let workspace = fixture.directory.path().to_owned();
    let file = git::read_snapshot(&workspace, git)
        .unwrap()
        .unwrap()
        .files
        .remove(0);
    let diff = git::read_diff(&workspace, &file, git).unwrap();
    let patch = diff.action(hunks::positions(&diff)[0].text(&diff)).unwrap();
    git::AFTER_HUNK_INDEX_CHECK.with(|hook| {
        let workspace = workspace.clone();
        hook.replace(Some(Box::new(move || {
            assert!(
                git(&workspace, &["reset", "--soft", "HEAD^"])
                    .unwrap()
                    .success
            );
        })));
    });
    let result = git::write(&workspace, ReviewWrite::UnstageHunk { file, patch });
    assert_eq!(fixture.git(&["show", ":notes.txt"]), "staged\n");
    assert_eq!(
        result.unwrap_err(),
        "This file changed since Review read it. Refresh Review."
    );
}

#[test]
fn hunk_index_update_refuses_a_split_index() {
    let Some(fixture) = ReviewFixture::new() else {
        return;
    };
    fixture.seed("notes.txt", "base\n");
    fixture.git(&["update-index", "--split-index"]);
    fixture.set_file("notes.txt", "hunk\n");
    let workspace = fixture.directory.path();
    let file = git::read_snapshot(workspace, git)
        .unwrap()
        .unwrap()
        .files
        .remove(0);
    let diff = git::read_diff(workspace, &file, git).unwrap();
    let patch = diff.action(hunks::positions(&diff)[0].text(&diff)).unwrap();
    assert_eq!(
        git::write(workspace, ReviewWrite::StageHunk { file, patch }).unwrap_err(),
        "Hunk staging needs a regular index. Stage the whole file instead."
    );
}

#[test]
fn repeated_review_write_keys_do_not_act() {
    let Some(mut fixture) = ReviewFixture::new() else {
        return;
    };
    fixture.seed("notes.txt", "base\n");
    fixture.set_file("notes.txt", "change\n");
    fixture.git(&["add", "notes.txt"]);
    fixture.git(&["remote", "add", "origin", "."]);
    with_worker(|| {
        fixture.load();
        for character in ['p', 'c', 's'] {
            handle_key(
                &mut fixture.state,
                KeyEvent::new_with_kind(
                    KeyCode::Char(character),
                    KeyModifiers::NONE,
                    KeyEventKind::Repeat,
                ),
            );
            assert!(fixture.state.confirm.is_none(), "{character}");
            assert!(
                !fixture
                    .state
                    .console
                    .as_ref()
                    .unwrap()
                    .review
                    .has_commit_form(),
                "{character}"
            );
            assert!(fixture.state.review_write.is_none(), "{character}");
        }
    });
}

#[test]
fn commit_refuses_a_checkout_changed_since_the_form_opened() {
    let Some(mut fixture) = ReviewFixture::new() else {
        return;
    };
    configure_commit(&fixture);
    fixture.seed("notes.txt", "base\n");
    fixture.git(&["branch", "changed-checkout"]);
    fixture.set_file("notes.txt", "staged\n");
    fixture.git(&["add", "notes.txt"]);
    let original = fixture.git(&["rev-parse", "HEAD"]);
    with_worker(|| {
        fixture.load();
        fixture.press(KeyCode::Char('c'));
        type_message(&mut fixture, "Commit from Review");
        fixture.git(&["checkout", "-q", "changed-checkout"]);
        fixture.press(KeyCode::Enter);
        fixture.receive();
        let review = &fixture.state.console.as_ref().unwrap().review;
        assert_eq!(
            review
                .commit
                .as_ref()
                .and_then(|form| form.error.as_deref()),
            Some("The branch or staged changes changed. Review the changes and commit again.")
        );
        assert_eq!(fixture.git(&["rev-parse", "HEAD"]), original);
    });
}

#[test]
fn commit_refuses_an_index_changed_since_the_form_opened() {
    let Some(mut fixture) = ReviewFixture::new() else {
        return;
    };
    configure_commit(&fixture);
    fixture.seed("notes.txt", "base\n");
    fixture.set_file("notes.txt", "reviewed\n");
    fixture.git(&["add", "notes.txt"]);
    let original = fixture.git(&["rev-parse", "HEAD"]);
    with_worker(|| {
        fixture.load();
        fixture.press(KeyCode::Char('c'));
        type_message(&mut fixture, "Commit from Review");
        fixture.set_file("notes.txt", "changed\n");
        fixture.git(&["add", "notes.txt"]);
        fixture.press(KeyCode::Enter);
        fixture.receive();
        if fixture.state.review_write.is_some() {
            fixture.receive();
        }
        assert_eq!(fixture.git(&["rev-parse", "HEAD"]), original);
        let review = &fixture.state.console.as_ref().unwrap().review;
        assert_eq!(
            review
                .commit
                .as_ref()
                .and_then(|form| form.error.as_deref()),
            Some("The staged changes changed. Review them and commit again.")
        );
        assert_eq!(fixture.git(&["show", ":notes.txt"]), "changed\n");
    });
}

#[test]
fn commit_scope_refuses_an_index_changed_while_review_loaded() {
    let Some(fixture) = ReviewFixture::new() else {
        return;
    };
    fixture.seed("notes.txt", "base\n");
    fixture.set_file("notes.txt", "shown\n");
    fixture.git(&["add", "notes.txt"]);
    let snapshot = git::read_snapshot(fixture.directory.path(), |path, args| {
        let output = git(path, args);
        if args.first() == Some(&"status") {
            fixture.set_file("notes.txt", "not shown\n");
            fixture.git(&["add", "notes.txt"]);
        }
        output
    })
    .unwrap()
    .unwrap();
    assert!(snapshot.commit_scope.is_some_and(|scope| scope.is_err()));
}

#[test]
fn commit_form_discloses_staged_files_outside_review() {
    let Some(mut fixture) = ReviewFixture::new() else {
        return;
    };
    std::fs::create_dir(fixture.directory.path().join("app")).unwrap();
    std::fs::create_dir(fixture.directory.path().join("docs")).unwrap();
    fixture.seed("app/main.txt", "base\n");
    fixture.set_file("app/main.txt", "reviewed\n");
    fixture.set_file("docs/notes.txt", "also staged\n");
    fixture.git(&["add", "app/main.txt", "docs/notes.txt"]);
    fixture.state.workspace_path = fixture
        .directory
        .path()
        .canonicalize()
        .unwrap()
        .join("app")
        .display()
        .to_string();
    with_worker(|| {
        fixture.load();
        fixture.press(KeyCode::Char('c'));
        let screen = fixture.screen();
        assert!(screen.contains("Commits 2 staged files in"), "{screen}");
        assert!(screen.contains("Outside this Review"), "{screen}");
        assert!(screen.contains("docs/notes.txt"), "{screen}");
        assert!(!screen.contains("app/main.txt"), "{screen}");
    });
}

#[test]
fn a_commit_without_an_attributable_reflog_entry_is_uncertain() {
    let Some(mut fixture) = ReviewFixture::new() else {
        return;
    };
    configure_commit(&fixture);
    fixture.seed("notes.txt", "base\n");
    let reference = fixture.git(&["symbolic-ref", "HEAD"]);
    fixture.git(&["config", "core.logAllRefUpdates", "false"]);
    let log = fixture
        .directory
        .path()
        .join(".git/logs")
        .join(reference.trim());
    if log.exists() {
        std::fs::remove_file(log).unwrap();
    }
    fixture.set_file("notes.txt", "staged\n");
    fixture.git(&["add", "notes.txt"]);
    with_worker(|| {
        fixture.load();
        fixture.press(KeyCode::Char('c'));
        type_message(&mut fixture, "Commit from Review");
        fixture.press(KeyCode::Enter);
        fixture.receive();
        fixture.receive();
        assert_eq!(
            fixture.git(&["log", "-1", "--format=%s"]),
            "Commit from Review\n"
        );
        assert_eq!(
            fixture
                .state
                .console
                .as_ref()
                .unwrap()
                .review
                .title_status(false),
            Some("The commit may have succeeded. Check git log.")
        );
    });
}

#[test]
fn editor_refuses_a_staged_row_when_its_working_file_was_deleted() {
    let Some(mut fixture) = ReviewFixture::new() else {
        return;
    };
    fixture.seed("notes.txt", "base\n");
    fixture.set_file("notes.txt", "staged\n");
    fixture.git(&["add", "notes.txt"]);
    with_worker(|| {
        fixture.load();
        std::fs::remove_file(fixture.directory.path().join("notes.txt")).unwrap();
        fixture.press(KeyCode::Char('o'));
        assert!(fixture.state.review_editor.is_none());
        let review = &fixture.state.console.as_ref().unwrap().review;
        assert_eq!(
            review
                .notice
                .as_ref()
                .and_then(|result| result.as_ref().err())
                .map(String::as_str),
            Some("This file was deleted.")
        );
    });
}

#[test]
fn editor_line_follows_a_later_deletion_only_hunk() {
    let Some(mut fixture) = ReviewFixture::new() else {
        return;
    };
    let base: String = (1..=45).map(|line| format!("line {line}\n")).collect();
    fixture.seed("notes.txt", &base);
    fixture.git(&["config", "diff.context", "0"]);
    fixture.set_file(
        "notes.txt",
        &base
            .replace("line 2\n", "changed\n")
            .replace("line 30\n", ""),
    );
    with_worker(|| {
        fixture.load();
        fixture.press(KeyCode::Enter);
        fixture.receive();
        fixture.screen();
        assert_eq!(
            fixture.state.console.as_ref().unwrap().review.editor_line(),
            Some(2)
        );
        fixture.press(KeyCode::Down);
        fixture.screen();
        let review = &fixture.state.console.as_ref().unwrap().review;
        assert_eq!(review.editor_line(), Some(29));
    });
}

#[test]
fn hunk_staging_refuses_index_blobs_over_eight_mib() {
    let Some(fixture) = ReviewFixture::new() else {
        return;
    };
    let tail = "unchanged data\n".repeat(600_000);
    fixture.seed("notes.txt", &format!("base\n{tail}"));
    fixture.set_file("notes.txt", &format!("new\n{tail}"));
    let workspace = fixture.directory.path();
    let file = git::read_snapshot(workspace, git)
        .unwrap()
        .unwrap()
        .files
        .remove(0);
    let diff = git::read_diff(workspace, &file, git).unwrap();
    let patch = diff.action(hunks::positions(&diff)[0].text(&diff)).unwrap();
    assert_eq!(
        git::write(workspace, ReviewWrite::StageHunk { file, patch }).unwrap_err(),
        "This file is too large to stage by hunk. Stage the whole file instead."
    );
}

#[cfg(unix)]
#[test]
fn hunk_staging_skips_clean_filters_for_untracked_symlinks() {
    let Some(fixture) = ReviewFixture::new() else {
        return;
    };
    fixture.seed(".gitattributes", "*.txt filter=fixture\n");
    fixture.git(&["config", "filter.fixture.clean", "tr a-z A-Z"]);
    let workspace = fixture.directory.path();
    std::os::unix::fs::symlink("target.txt", workspace.join("link.txt")).unwrap();
    let file = git::read_snapshot(workspace, git)
        .unwrap()
        .unwrap()
        .files
        .remove(0);
    let diff = git::read_diff(workspace, &file, git).unwrap();
    let patch = diff.action(hunks::positions(&diff)[0].text(&diff)).unwrap();
    git::write(workspace, ReviewWrite::StageHunk { file, patch }).unwrap();
    assert!(
        fixture
            .git(&["ls-files", "-s", "link.txt"])
            .starts_with("120000 ")
    );
    assert_eq!(fixture.git(&["show", ":link.txt"]), "target.txt");
}
