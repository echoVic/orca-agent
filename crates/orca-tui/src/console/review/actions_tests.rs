use super::*;

struct ReviewFixture {
    directory: tempfile::TempDir,
    state: AppState,
    events: crossbeam_channel::Receiver<TuiEvent>,
}

impl ReviewFixture {
    fn new() -> Option<Self> {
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

    fn git(&self, args: &[&str]) -> String {
        let output = git(self.directory.path(), args).unwrap();
        assert!(
            output.success,
            "{args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap()
    }

    fn seed(&self, name: &str, contents: &str) {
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

    fn load(&mut self) {
        refresh(&mut self.state);
        self.receive();
    }

    fn press(&mut self, key: KeyCode) {
        handle_key(
            &mut self.state,
            KeyEvent::new(key, crossterm::event::KeyModifiers::NONE),
        );
    }

    fn receive(&mut self) {
        let event = self
            .events
            .recv_timeout(std::time::Duration::from_secs(4))
            .expect("Review should deliver a worker result");
        self.state.update(event);
    }

    fn write(&mut self) {
        self.press(KeyCode::Char('s'));
        self.receive();
        self.receive();
    }

    fn screen(&mut self) -> String {
        let theme = Theme::named(orca_core::config::ThemeName::Dark);
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(45, 20)).unwrap();
        let review = &mut self.state.console.as_mut().unwrap().review;
        terminal
            .draw(|frame| render_review(frame, frame.area(), review, &theme))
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
        assert_eq!(fixture.git(&["show", ":note[1].txt"]), "after\n");
        fixture.write();
        assert_eq!(fixture.git(&["show", ":note[1].txt"]), "before\n");
        assert_eq!(
            std::fs::read_to_string(fixture.directory.path().join("note[1].txt")).unwrap(),
            "after\n"
        );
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
            fixture.git(&["show", ":nested dir/notes file.txt"]),
            second_only
        );
        fixture.state.console.as_mut().unwrap().review.diff = None;
        fixture.press(KeyCode::Up);
        fixture.press(KeyCode::Enter);
        fixture.receive();
        fixture.write();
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
