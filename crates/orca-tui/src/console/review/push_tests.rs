use super::actions_tests::ReviewFixture;
use super::*;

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

fn push(fixture: &mut ReviewFixture) {
    fixture.load();
    fixture.press(KeyCode::Char('p'));
    assert!(
        fixture.state.confirm.is_some(),
        "expected push confirmation"
    );
    confirm(fixture, true);
    fixture.receive();
    fixture.receive();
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
        fixture.press(KeyCode::Char('p'));
        let request = fixture.state.confirm.as_ref().expect("push confirmation");
        assert_eq!(request.title, "Push review-test");
        assert_eq!(request.body, ["1 commit to origin/upstream-test"]);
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
        fixture.press(KeyCode::Char('p'));
        assert_eq!(
            fixture
                .state
                .confirm
                .as_ref()
                .expect("push confirmation")
                .body,
            ["Sets the upstream to origin/review-test"]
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
        assert!(fixture.screen().contains("connect"));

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
                .contains("non-fast-forward")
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
        fixture.press(KeyCode::Char('p'));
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
        fixture.press(KeyCode::Char('p'));
        assert_eq!(
            fixture.state.confirm.as_ref().unwrap().body,
            ["1 commit to origin/review-test"]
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
                .contains("Review and confirm the push again")
        );
    });
}
