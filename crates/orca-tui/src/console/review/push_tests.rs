use super::actions_tests::ReviewFixture;
use super::*;
#[cfg(unix)]
use crate::console::{ConsoleFocus, DetailsTab};

fn repositories() -> Option<(ReviewFixture, tempfile::TempDir)> {
    let fixture = ReviewFixture::new()?;
    let remote = tempfile::tempdir().unwrap();
    assert!(
        git(remote.path(), &["init", "--bare", "-q"])
            .unwrap()
            .success
    );
    fixture.seed("notes.txt", "initial\n");
    fixture.git(&["branch", "-m", "review-test"]);
    fixture.git(&["remote", "add", "origin", remote.path().to_str().unwrap()]);
    Some((fixture, remote))
}

fn confirm(fixture: &mut ReviewFixture, visible: bool) {
    fixture.state.confirm_visible = visible;
    crate::command_surface_actions::handle_confirm_key(
        &mut fixture.state,
        KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
        &crossbeam_channel::unbounded().0,
    );
}

fn tip(remote: &Path, branch: &str) -> Option<String> {
    let output = git(
        remote,
        &["rev-parse", "--verify", &format!("refs/heads/{branch}")],
    )
    .unwrap();
    output
        .success
        .then(|| String::from_utf8(output.stdout).unwrap())
}

fn prepare_push(fixture: &mut ReviewFixture) {
    fixture.press(KeyCode::Char('p'));
    fixture.receive();
}

fn push(fixture: &mut ReviewFixture) {
    fixture.load();
    prepare_push(fixture);
    assert!(
        fixture.state.confirm.is_some(),
        "expected push confirmation"
    );
    confirm(fixture, true);
    fixture.receive();
    fixture.receive();
}

#[test]
fn push_preparation_keeps_review_responsive() {
    use std::time::Duration;

    let Some((mut fixture, _)) = repositories() else {
        return;
    };
    std::fs::write(fixture.directory.path().join("first.txt"), "first\n").unwrap();
    std::fs::write(fixture.directory.path().join("second.txt"), "second\n").unwrap();
    with_worker(|| {
        fixture.load();
        let (release, blocked) = crossbeam_channel::bounded(1);
        let (started, running) = crossbeam_channel::bounded(1);
        fixture.state.console.as_mut().unwrap().review.prepare_git =
            Some(Box::new(move |path, args| {
                if args == ["symbolic-ref", "--quiet", "HEAD"] {
                    started.send(()).unwrap();
                    blocked
                        .recv_timeout(Duration::from_secs(2))
                        .expect("p waited for Git");
                }
                git(path, args)
            }));

        fixture.press(KeyCode::Char('p'));
        running.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(fixture.state.confirm.is_none());
        assert_eq!(
            fixture
                .state
                .console
                .as_ref()
                .unwrap()
                .review
                .title_status(false),
            Some("Preparing…")
        );
        fixture.press(KeyCode::Down);
        assert_eq!(fixture.state.console.as_ref().unwrap().review.selected, 1);
        release.send(()).unwrap();
        fixture.receive();
        assert_eq!(
            fixture.state.confirm.as_ref().unwrap().title,
            "Push review-test"
        );
    });
}

#[test]
fn p_asks_before_pushing_and_names_the_target() {
    let Some((mut fixture, remote)) = repositories() else {
        return;
    };
    fixture.git(&["push", "-u", "origin", "review-test:upstream-test"]);
    fixture.seed("notes.txt", "one more commit\n");
    with_worker(|| {
        fixture.load();
        prepare_push(&mut fixture);
        let request = fixture.state.confirm.as_ref().expect("push confirmation");
        assert_eq!(request.title, "Push review-test");
        assert_eq!(
            request.body,
            [
                "1 commit to origin/upstream-test".to_string(),
                format!("{} · ahead: 1", remote.path().display())
            ]
        );
        assert_eq!(request.confirm_label, "Push");
        confirm(&mut fixture, false);
        assert!(fixture.state.review_write.is_none());
        assert_ne!(
            tip(remote.path(), "upstream-test"),
            Some(fixture.git(&["rev-parse", "HEAD"]))
        );
    });
}

#[test]
fn p_reports_that_an_up_to_date_branch_has_nothing_to_push() {
    let Some((mut fixture, _remote)) = repositories() else {
        return;
    };
    fixture.git(&["push", "-u", "origin", "review-test:upstream-test"]);
    with_worker(|| {
        fixture.load();
        prepare_push(&mut fixture);
        let review = &fixture.state.console.as_ref().unwrap().review;
        assert_eq!(
            review.title_status(false),
            Some("Nothing to push. review-test is up to date with origin/upstream-test.")
        );
        assert!(fixture.state.confirm.is_none());
        assert!(fixture.state.review_write.is_none());
    });
}

#[test]
fn up_to_date_tracking_ref_does_not_cover_other_push_urls() {
    let Some((mut fixture, remote)) = repositories() else {
        return;
    };
    fixture.git(&["push", "-u", "origin", "review-test"]);
    let other = tempfile::tempdir().unwrap();
    assert!(
        git(other.path(), &["init", "--bare", "-q"])
            .unwrap()
            .success
    );
    let other_url = other.path().to_str().unwrap();
    with_worker(|| {
        for urls in [
            vec![other_url],
            vec![other_url, remote.path().to_str().unwrap()],
        ] {
            fixture.git(&["config", "--replace-all", "remote.origin.pushurl", urls[0]]);
            for url in &urls[1..] {
                fixture.git(&["config", "--add", "remote.origin.pushurl", url]);
            }
            fixture.load();
            prepare_push(&mut fixture);
            let body = &fixture
                .state
                .confirm
                .as_ref()
                .expect("push confirmation")
                .body;
            assert!(
                body.iter()
                    .any(|line| line == &format!("{other_url} · ahead: unknown")),
                "{body:?}"
            );
            confirm(&mut fixture, false);
        }
    });
}

#[test]
fn a_tracking_ref_ahead_of_the_local_branch_still_requires_confirmation() {
    let Some((mut fixture, _remote)) = repositories() else {
        return;
    };
    let original = fixture.git(&["rev-parse", "HEAD"]);
    fixture.seed("notes.txt", "remote commit\n");
    fixture.git(&["push", "-u", "origin", "review-test"]);
    fixture.git(&["reset", "--hard", original.trim_end()]);
    with_worker(|| {
        fixture.load();
        prepare_push(&mut fixture);
        assert!(fixture.state.confirm.is_some());
    });
}

#[test]
fn confirming_pushes_the_branch() {
    let Some((mut fixture, remote)) = repositories() else {
        return;
    };
    fixture.git(&["push", "-u", "origin", "review-test:upstream-test"]);
    fixture.seed("notes.txt", "push this commit\n");
    fixture.git(&["config", "push.followTags", "true"]);
    fixture.git(&[
        "-c",
        "user.name=Orca Test",
        "-c",
        "user.email=orca@example.invalid",
        "tag",
        "-am",
        "fixture tag",
        "local-tag",
    ]);
    with_worker(|| push(&mut fixture));
    assert_eq!(
        tip(remote.path(), "upstream-test"),
        Some(fixture.git(&["rev-parse", "HEAD"]))
    );
    assert!(tip(remote.path(), "review-test").is_none());
    assert!(
        git(remote.path(), &["tag", "--list"])
            .unwrap()
            .stdout
            .is_empty()
    );
}

#[test]
fn a_branch_without_upstream_sets_it_on_push() {
    let Some((mut fixture, remote)) = repositories() else {
        return;
    };
    with_worker(|| {
        fixture.load();
        prepare_push(&mut fixture);
        assert_eq!(
            fixture
                .state
                .confirm
                .as_ref()
                .expect("push confirmation")
                .body,
            [
                "Sets the upstream to origin/review-test".to_owned(),
                format!("{} · ahead: unknown", remote.path().display()),
            ]
        );
        confirm(&mut fixture, true);
        fixture.receive();
    });
    assert_eq!(
        tip(remote.path(), "review-test"),
        Some(fixture.git(&["rev-parse", "HEAD"]))
    );
    assert_eq!(
        fixture.git(&["rev-parse", "--abbrev-ref", "@{upstream}"]),
        "origin/review-test\n"
    );
}

#[cfg(unix)]
#[test]
fn a_push_needing_credentials_fails_fast() {
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::os::unix::fs::PermissionsExt;
    use std::time::{Duration, Instant};

    let Some((mut fixture, _)) = repositories() else {
        return;
    };
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let trap = fixture.directory.path().join("askpass");
    std::fs::write(&trap, "#!/bin/sh\nsleep 30\n").unwrap();
    std::fs::set_permissions(&trap, std::fs::Permissions::from_mode(0o700)).unwrap();
    fixture.git(&["config", "core.askPass", trap.to_str().unwrap()]);
    fixture.git(&["config", "credential.helper", ""]);
    fixture.git(&[
        "remote",
        "set-url",
        "origin",
        &format!("http://{address}/repo.git"),
    ]);
    with_worker(|| {
        // A closed port exercises a connection failure even with askpass configured.
        drop(listener);
        let started = Instant::now();
        push(&mut fixture);
        assert!(started.elapsed() < Duration::from_secs(10));
        assert_eq!(
            notice(&fixture),
            "Could not reach the remote. Check your network connection and try again."
        );

        // A 401 is needed to reach Git's credential prompt with the same trap.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        fixture.git(&[
            "remote",
            "set-url",
            "origin",
            &format!("http://{address}/repo.git"),
        ]);
        listener.set_nonblocking(true).unwrap();
        let server = std::thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(10);
            while Instant::now() < deadline {
                if let Ok((mut stream, _)) = listener.accept() {
                    stream
                        .set_read_timeout(Some(Duration::from_secs(1)))
                        .unwrap();
                    let _ = stream.read(&mut [0; 2048]);
                    stream.write_all(b"HTTP/1.1 401 Unauthorized\r\nWWW-Authenticate: Basic realm=\"fixture\"\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").unwrap();
                    return;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            panic!("Git never reached the fixture");
        });
        let started = Instant::now();
        push(&mut fixture);
        assert!(started.elapsed() < Duration::from_secs(10));
        server.join().unwrap();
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
            "Push needs credentials. Run git push in a terminal once, then try again."
        );
    });
}

#[test]
fn a_rejected_push_shows_the_refusal() {
    let Some((mut fixture, remote)) = repositories() else {
        return;
    };
    fixture.git(&["push", "-u", "origin", "review-test"]);
    fixture.git(&["branch", "fork"]);
    fixture.seed("notes.txt", "on remote\n");
    fixture.git(&["push", "origin", "review-test"]);
    let remote_tip = tip(remote.path(), "review-test");
    fixture.git(&["checkout", "-q", "fork"]);
    fixture.seed("notes.txt", "different history\n");
    fixture.git(&["branch", "-m", "fork-test"]);
    fixture.git(&[
        "branch",
        "--set-upstream-to=origin/review-test",
        "fork-test",
    ]);
    with_worker(|| {
        push(&mut fixture);
        assert_eq!(
            notice(&fixture),
            "The remote has commits you don't have. Pull or rebase in a terminal, then push again."
        );
    });
    assert_eq!(tip(remote.path(), "review-test"), remote_tip);
}

#[test]
fn detached_head_cannot_push() {
    let Some((mut fixture, _)) = repositories() else {
        return;
    };
    fixture.git(&["checkout", "--detach", "-q"]);
    with_worker(|| {
        fixture.load();
        prepare_push(&mut fixture);
        assert!(fixture.state.confirm.is_none());
        assert!(fixture.screen().contains("Check out a branch to push."));
    });
}

#[test]
fn a_push_confirmation_expires_when_the_branch_advances() {
    let Some((mut fixture, remote)) = repositories() else {
        return;
    };
    fixture.git(&["push", "-u", "origin", "review-test"]);
    let original = tip(remote.path(), "review-test");
    fixture.seed("notes.txt", "approved commit\n");
    with_worker(|| {
        fixture.load();
        prepare_push(&mut fixture);
        assert_eq!(
            fixture.state.confirm.as_ref().unwrap().body[0],
            "1 commit to origin/review-test"
        );
        fixture.seed("notes.txt", "new commit after confirmation\n");
        confirm(&mut fixture, true);
        fixture.receive();
        assert_eq!(tip(remote.path(), "review-test"), original);
        assert!(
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
                .unwrap_err()
                .contains("The push target changed. Press p again.")
        );
    });
}

#[test]
fn a_push_confirmation_expires_when_checkout_upstream_or_urls_change() {
    for change in ["checkout", "upstream", "urls"] {
        let Some((mut fixture, remote)) = repositories() else {
            return;
        };
        let other = tempfile::tempdir().unwrap();
        assert!(
            git(other.path(), &["init", "--bare", "-q"])
                .unwrap()
                .success
        );
        fixture.git(&["remote", "add", "other", other.path().to_str().unwrap()]);
        fixture.git(&["branch", "other-branch"]);
        fixture.git(&["push", "origin", "HEAD:other-upstream"]);
        with_worker(|| {
            fixture.load();
            prepare_push(&mut fixture);
            match change {
                "checkout" => {
                    fixture.git(&["checkout", "-q", "other-branch"]);
                }
                "upstream" => {
                    fixture.git(&["branch", "--set-upstream-to=origin/other-upstream"]);
                }
                _ => {
                    fixture.git(&[
                        "remote",
                        "set-url",
                        "--push",
                        "origin",
                        other.path().to_str().unwrap(),
                    ]);
                }
            }
            confirm(&mut fixture, true);
            fixture.receive();
            assert_eq!(
                notice(&fixture),
                "The push target changed. Press p again.",
                "{change}"
            );
            assert!(tip(remote.path(), "review-test").is_none());
            assert!(tip(other.path(), "review-test").is_none());
        });
    }
}

fn notice(fixture: &ReviewFixture) -> &str {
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
        .unwrap_err()
}

#[test]
fn push_confirmation_lists_all_effective_urls_and_pruned_upstream_is_unknown() {
    let Some((mut fixture, remote)) = repositories() else {
        return;
    };
    fixture.git(&["push", "-u", "origin", "review-test"]);
    fixture.git(&["update-ref", "-d", "refs/remotes/origin/review-test"]);
    fixture.seed("notes.txt", "next\n");
    let other = tempfile::tempdir().unwrap();
    assert!(
        git(other.path(), &["init", "--bare", "-q"])
            .unwrap()
            .success
    );
    for url in [remote.path(), other.path()] {
        fixture.git(&[
            "remote",
            "set-url",
            "--add",
            "--push",
            "origin",
            url.to_str().unwrap(),
        ]);
    }
    with_worker(|| {
        fixture.load();
        prepare_push(&mut fixture);
        let body = &fixture
            .state
            .confirm
            .as_ref()
            .expect("push confirmation")
            .body;
        assert_eq!(body[0], "Ahead count unknown for origin/review-test");
        assert_eq!(
            &body[1..],
            [
                format!("{} · ahead: unknown", remote.path().display()),
                format!("{} · ahead: unknown", other.path().display())
            ]
        );
        confirm(&mut fixture, true);
        fixture.receive();
    });
    for repo in [remote.path(), other.path()] {
        assert_eq!(
            tip(repo, "review-test"),
            Some(fixture.git(&["rev-parse", "HEAD"]))
        );
    }
}

#[test]
fn a_first_push_with_multiple_remotes_requires_origin_or_an_upstream() {
    let Some((mut fixture, remote)) = repositories() else {
        return;
    };
    fixture.git(&["remote", "rename", "origin", "first"]);
    fixture.git(&["remote", "add", "second", remote.path().to_str().unwrap()]);
    with_worker(|| {
        fixture.load();
        prepare_push(&mut fixture);
        assert!(fixture.state.confirm.is_none());
        assert_eq!(notice(&fixture), "Set an upstream to push this branch.");
    });
}

#[test]
fn push_is_scoped_to_the_confirmed_ref_despite_mirror_and_submodule_config() {
    let Some((mut fixture, remote)) = repositories() else {
        return;
    };
    fixture.git(&["branch", "local-only"]);
    fixture.git(&["config", "remote.origin.mirror", "true"]);
    fixture.git(&["config", "push.recurseSubmodules", "only"]);
    with_worker(|| push(&mut fixture));
    assert!(tip(remote.path(), "local-only").is_none());
    assert_eq!(
        tip(remote.path(), "review-test"),
        Some(fixture.git(&["rev-parse", "HEAD"]))
    );
}

#[cfg(unix)]
#[test]
fn push_hook_output_omits_url_credentials_in_notice_and_frame() {
    use std::os::unix::fs::PermissionsExt;

    let Some((mut fixture, remote)) = repositories() else {
        return;
    };
    let hooks = fixture.directory.path().join(".git/review-hooks");
    std::fs::create_dir(&hooks).unwrap();
    let hook = hooks.join("pre-push");
    let marker = ["fixture", "marker"].join("-");
    let script =
        format!("#!/bin/sh\necho 'https://demo:{marker}@example.invalid/repo' >&2\nexit 1\n");
    std::fs::write(&hook, script).unwrap();
    std::fs::set_permissions(hook, std::fs::Permissions::from_mode(0o700)).unwrap();
    fixture.git(&["config", "core.hooksPath", ".git/review-hooks"]);
    with_worker(|| push(&mut fixture));
    assert!(tip(remote.path(), "review-test").is_none());
    let notice_has_marker = notice(&fixture).contains(&marker);
    let frame_has_marker = fixture.screen().contains(&marker);
    assert!(
        !notice_has_marker && !frame_has_marker,
        "notice leak: {notice_has_marker}, frame leak: {frame_has_marker}"
    );
}

#[cfg(unix)]
#[test]
fn escape_cancels_a_push_waiting_for_a_credential_helper() {
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::time::{Duration, Instant};

    let Some((mut fixture, _)) = repositories() else {
        return;
    };
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/repo.git", listener.local_addr().unwrap());
    fixture.git(&["remote", "set-url", "origin", &url]);
    fixture.git(&["config", "--add", "credential.helper", ""]);
    fixture.git(&[
        "config",
        "--add",
        "credential.helper",
        "!f() { echo $$ > helper.pid; sleep 4; }; f",
    ]);
    listener.set_nonblocking(true).unwrap();
    let server = std::thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(8);
        let mut stream = loop {
            if let Ok((stream, _)) = listener.accept() {
                break stream;
            }
            assert!(Instant::now() < deadline, "Git never connected");
            std::thread::sleep(Duration::from_millis(10));
        };
        stream
            .set_read_timeout(Some(Duration::from_secs(1)))
            .unwrap();
        let _ = stream.read(&mut [0; 2048]);
        stream.write_all(b"HTTP/1.1 401 Unauthorized\r\nWWW-Authenticate: Basic realm=\"fixture\"\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").unwrap();
    });
    with_worker(|| {
        fixture.load();
        prepare_push(&mut fixture);
        confirm(&mut fixture, true);
        server.join().unwrap();
        let pid_file = fixture.directory.path().join("helper.pid");
        let deadline = Instant::now() + Duration::from_secs(3);
        let pid = loop {
            if let Ok(pid) = std::fs::read_to_string(&pid_file)
                && !pid.trim().is_empty()
            {
                break pid;
            }
            assert!(Instant::now() < deadline, "credential helper never started");
            std::thread::sleep(Duration::from_millis(10));
        };
        let console = fixture.state.console.as_mut().unwrap();
        console.details_tab = DetailsTab::Review;
        console.focus = ConsoleFocus::Details;
        let started = Instant::now();
        let handled = escape(&mut fixture.state);
        fixture.receive();
        assert!(handled, "Review should consume Esc while pushing");
        assert_eq!(notice(&fixture), "Push cancelled.");
        assert!(started.elapsed() < Duration::from_secs(2));
        let status = std::process::Command::new("ps")
            .args(["-o", "stat=", "-p", pid.trim()])
            .output()
            .unwrap();
        let state = String::from_utf8_lossy(&status.stdout);
        assert!(
            state.trim().is_empty() || state.trim_start().starts_with('Z'),
            "helper still running: {state}"
        );
    });
}

#[cfg(unix)]
#[test]
fn escape_reports_the_updated_destination_and_refreshes_review() {
    use std::os::unix::fs::PermissionsExt;
    use std::time::{Duration, Instant};

    let Some((mut fixture, first)) = repositories() else {
        return;
    };
    fixture.git(&["push", "-u", "origin", "review-test"]);
    fixture.seed("notes.txt", "push this commit\n");
    let head = fixture.git(&["rev-parse", "HEAD"]);
    let second = tempfile::tempdir().unwrap();
    for args in [
        &["init", "--bare", "-q"][..],
        &["config", "core.hooksPath", "hooks"],
    ] {
        assert!(git(second.path(), args).unwrap().success);
    }
    let hook = second.path().join("hooks/pre-receive");
    std::fs::write(&hook, "#!/bin/sh\ntouch push-blocked\nsleep 10\n").unwrap();
    std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o700)).unwrap();
    let first_url = format!(
        "file://review-user@first.example.invalid{}",
        first.path().display()
    );
    for url in [&first_url, second.path().to_str().unwrap()] {
        fixture.git(&["remote", "set-url", "--add", "--push", "origin", url]);
    }

    with_worker(|| {
        fixture.load();
        prepare_push(&mut fixture);
        assert_eq!(
            fixture.state.confirm.as_ref().unwrap().body[0],
            "Ahead count unknown for origin/review-test"
        );
        confirm(&mut fixture, true);
        let marker = second.path().join("push-blocked");
        let deadline = Instant::now() + Duration::from_secs(5);
        while !marker.is_file() {
            assert!(
                Instant::now() < deadline,
                "second destination never reached its hook"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        let console = fixture.state.console.as_mut().unwrap();
        console.details_tab = DetailsTab::Review;
        console.focus = ConsoleFocus::Details;
        assert!(escape(&mut fixture.state));
        fixture.receive();
        assert_eq!(
            notice(&fixture),
            "Push cancelled. first.example.invalid may already have the new commit."
        );
        assert_eq!(tip(first.path(), "review-test"), Some(head));
        assert!(tip(second.path(), "review-test").is_none());

        fixture.receive();
        let ReviewState::Ready(snapshot) = &fixture.state.console.as_ref().unwrap().review.state
        else {
            panic!("expected a refreshed Review snapshot");
        };
        assert!(!snapshot.push.as_ref().unwrap().up_to_date);
    });
}

#[test]
fn a_tag_with_the_same_name_does_not_change_the_confirmed_branch() {
    let Some((mut fixture, remote)) = repositories() else {
        return;
    };
    fixture.git(&["-c", "tag.gpgsign=false", "tag", "review-test"]);
    with_worker(|| push(&mut fixture));
    assert_eq!(
        tip(remote.path(), "review-test"),
        Some(fixture.git(&["rev-parse", "refs/heads/review-test"]))
    );
}
