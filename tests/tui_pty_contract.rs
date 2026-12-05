#![cfg(unix)]

use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use base64::Engine as _;

const PROMPT: &str = "typed TUI PTY submit";
const ASSISTANT_SENTINEL: &str = "Mock runtime completed the headless harness contract.";

#[test]
fn tui_defaults_to_full_access_and_preserves_the_mode_when_resuming() {
    let home = tempfile::tempdir().expect("temporary ORCA_HOME");
    let cwd = tempfile::tempdir().expect("temporary workspace");
    let outside = tempfile::tempdir().expect("outside workspace");
    orca_core::config::folder_trust::set_trust_with_config_dir(
        cwd.path(),
        home.path(),
        orca_core::config::folder_trust::TrustLevel::Trusted,
    )
    .expect("trust workspace");

    for resume in [false, true] {
        let marker = outside.path().join(if resume {
            "resumed-default.txt"
        } else {
            "default.txt"
        });
        let mut command = Command::new(env!("CARGO_BIN_EXE_orca"));
        command
            .env_remove("ORCA_SHELL")
            .env_remove("ORCA_MODE")
            .args(["--provider", "mock", "--cwd"])
            .arg(cwd.path());
        if resume {
            command.arg("--continue");
        }
        let completed = if resume {
            "RESUMED_HOST_ACCESS_COMPLETED"
        } else {
            "DEFAULT_HOST_ACCESS_COMPLETED"
        };
        // Encode the sentinel so only the new tool result contains it, never
        // the prompt or the earlier completion replayed from saved history.
        let encoded: String = completed
            .bytes()
            .map(|byte| format!("\\{byte:03o}"))
            .collect();
        command.arg(format!(
            "bash echo DEFAULT_HOST_ACCESS > \"{}\" && printf '{encoded}'",
            marker.display()
        ));
        let mut process =
            PtyProcess::spawn_command(command, home.path()).expect("spawn default TUI");
        let mut output = Vec::new();
        if !resume {
            accept_new_workspace(&mut process, &mut output);
        }
        assert_screen_shows_wrapped_token(
            &process,
            &mut output,
            completed,
            "default TUI did not execute the new tool without approval",
        );
        assert_screen_shows(
            &process,
            &mut output,
            "full-auto",
            "default TUI did not show Full Access",
        );
        assert_eq!(
            std::fs::read_to_string(marker).unwrap().trim(),
            "DEFAULT_HOST_ACCESS"
        );
        arm_idle_exit(&mut process, &mut output);
        let status = process.wait_for_exit(Duration::from_secs(5));
        process.close_io_and_join();
        assert_eq!(status.code(), Some(130), "TUI exited with {status}");
    }
}

#[test]
fn tui_resume_preserves_saved_suggest_despite_the_full_access_default() {
    let home = tempfile::tempdir().expect("temporary ORCA_HOME");
    let cwd = tempfile::tempdir().expect("temporary workspace");
    std::fs::write(home.path().join("config.toml"), "mode = \"suggest\"\n").unwrap();
    record_suggest_with_model_settings(home.path(), cwd.path());
    std::fs::remove_file(home.path().join("config.toml")).unwrap();
    let mut command = Command::new(env!("CARGO_BIN_EXE_orca"));
    command
        .env_remove("ORCA_MODE")
        .args(["--continue", "--provider", "mock", "--cwd"])
        .arg(cwd.path())
        .arg("resume the saved suggest settings");
    let mut process = PtyProcess::spawn_command(command, home.path()).expect("resume suggest TUI");
    let mut output = Vec::new();
    accept_new_workspace(&mut process, &mut output);
    receive_until(
        &process,
        &mut output,
        ASSISTANT_SENTINEL,
        Duration::from_secs(10),
        "resumed TUI did not complete",
    );
    assert_screen_shows(
        &process,
        &mut output,
        "⇧Tab suggest",
        "TUI reset the saved mode to its default",
    );
    arm_idle_exit(&mut process, &mut output);
    let status = process.wait_for_exit(Duration::from_secs(5));
    process.close_io_and_join();
    assert_eq!(status.code(), Some(130), "TUI exited with {status}");
}

#[test]
fn tui_yolo_resumes_with_full_auto_without_a_mode_confirmation() {
    let home = tempfile::tempdir().expect("temporary ORCA_HOME");
    let cwd = tempfile::tempdir().expect("temporary workspace");
    let outside = tempfile::tempdir().expect("outside workspace");
    std::fs::write(home.path().join("config.toml"), "mode = \"suggest\"\n")
        .expect("suggest config");
    orca_core::config::folder_trust::set_trust_with_config_dir(
        cwd.path(),
        home.path(),
        orca_core::config::folder_trust::TrustLevel::Trusted,
    )
    .expect("trust workspace");
    record_suggest_with_model_settings(home.path(), cwd.path());
    let marker = outside.path().join("tui-yolo.txt");
    let mut command = Command::new(env!("CARGO_BIN_EXE_orca"));
    command
        .env_remove("ORCA_SHELL")
        .args(["--yolo", "--continue", "--provider", "mock", "--cwd"])
        .arg(cwd.path())
        .arg(format!(
            "bash echo TUI_HOST_ACCESS > \"{}\"",
            marker.display()
        ));
    let mut process = PtyProcess::spawn_command(command, home.path()).expect("spawn yolo TUI");
    let mut output = Vec::new();
    accept_new_workspace(&mut process, &mut output);
    receive_until(
        &process,
        &mut output,
        "Mock completed after tool execution.",
        Duration::from_secs(10),
        "yolo TUI did not finish its tool without an approval",
    );
    assert_screen_shows(
        &process,
        &mut output,
        "full-auto",
        "yolo TUI did not show full-auto",
    );
    assert_eq!(
        std::fs::read_to_string(marker).unwrap().trim(),
        "TUI_HOST_ACCESS"
    );
    arm_idle_exit(&mut process, &mut output);
    let status = process.wait_for_exit(Duration::from_secs(5));
    process.close_io_and_join();
    assert_eq!(status.code(), Some(130), "TUI exited with {status}");
}

#[test]
fn exec_yolo_overrides_saved_runtime_settings_on_resume() {
    let home = tempfile::tempdir().expect("temporary ORCA_HOME");
    let cwd = tempfile::tempdir().expect("temporary workspace");
    let outside = tempfile::tempdir().expect("outside workspace");
    std::fs::write(home.path().join("config.toml"), "mode = \"suggest\"\n").unwrap();
    record_suggest_with_model_settings(home.path(), cwd.path());
    let marker = outside.path().join("exec-yolo-settings.txt");
    let output = Command::new(env!("CARGO_BIN_EXE_orca"))
        .env_remove("ORCA_SHELL")
        .env("ORCA_HOME", home.path())
        .args([
            "exec",
            "resume",
            "--last",
            "--yolo",
            "--output-format",
            "jsonl",
        ])
        .args(["--provider", "mock", "--cwd"])
        .arg(cwd.path())
        .arg(format!(
            "bash echo SETTINGS_HOST_ACCESS > \"{}\"",
            marker.display()
        ))
        .output()
        .expect("resume exec with saved settings");
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let events: Vec<serde_json::Value> = String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let started = events
        .iter()
        .find(|event| event["type"] == "session.started")
        .unwrap();
    assert_eq!(started["payload"]["approval_mode"], "full-auto");
    assert_eq!(
        std::fs::read_to_string(marker).unwrap().trim(),
        "SETTINGS_HOST_ACCESS"
    );
}

fn record_suggest_with_model_settings(home: &std::path::Path, cwd: &std::path::Path) {
    let mut command = Command::new(env!("CARGO_BIN_EXE_orca"));
    command
        .env_remove("ORCA_MODE")
        .args(["--provider", "mock", "--cwd"])
        .arg(cwd)
        .arg("remember settings task");
    let mut source = PtyProcess::spawn_command(command, home).expect("spawn source suggest TUI");
    let mut output = Vec::new();
    accept_new_workspace(&mut source, &mut output);
    receive_until(
        &source,
        &mut output,
        ASSISTANT_SENTINEL,
        Duration::from_secs(10),
        "source task did not finish",
    );
    source
        .write(b"/model deepseek-flash\r")
        .expect("change model");
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if std::fs::read_to_string(home.join("config.toml"))
            .is_ok_and(|config| config.contains("model = \"deepseek-flash\""))
        {
            break;
        }
        assert!(Instant::now() < deadline, "model settings did not commit");
        std::thread::sleep(Duration::from_millis(25));
    }
    arm_idle_exit(&mut source, &mut output);
    let status = source.wait_for_exit(Duration::from_secs(5));
    source.close_io_and_join();
    assert_eq!(status.code(), Some(130), "source TUI exited with {status}");
}

#[test]
fn tui_submit_renders_and_restores_the_terminal() {
    let home = tempfile::tempdir().expect("temporary ORCA_HOME");
    let cwd = tempfile::tempdir().expect("temporary workspace");
    let mut process = PtyProcess::spawn(home.path(), cwd.path()).expect("spawn TUI in PTY");

    let mut output = Vec::new();
    accept_new_workspace(&mut process, &mut output);
    receive_until(
        &process,
        &mut output,
        ASSISTANT_SENTINEL,
        Duration::from_secs(10),
        "TUI did not render the typed assistant terminal",
    );

    arm_idle_exit(&mut process, &mut output);

    let status = process.wait_for_exit(Duration::from_secs(5));
    process.close_io_and_join();
    process.drain_output(&mut output);

    assert_eq!(status.code(), Some(130), "TUI exited with {status}");
    assert!(
        output
            .windows(b"\x1b[?1049h".len())
            .any(|window| window == b"\x1b[?1049h"),
        "TUI did not enter the alternate screen"
    );
    assert!(
        output
            .windows(b"\x1b[?1049l".len())
            .any(|window| window == b"\x1b[?1049l"),
        "TUI did not restore the primary screen"
    );
}

/// A provider-reported usage must reach the cumulative surface totals, so the
/// status bar shows tokens and `/cost` reports the turn's spend. The context
/// meter already came from the same provider response; the usage totals are
/// the ones that used to stay at zero.
#[test]
fn tui_usage_surface_reports_usage_and_cost_after_a_priced_turn() {
    let home = tempfile::tempdir().expect("temporary ORCA_HOME");
    let cwd = tempfile::tempdir().expect("temporary workspace");
    let mut process = PtyProcess::spawn_with_prompt(home.path(), cwd.path(), "mock_usage")
        .expect("spawn usage TUI in PTY");
    let mut output = Vec::new();
    accept_new_workspace(&mut process, &mut output);
    receive_until(
        &process,
        &mut output,
        "Mock runtime completed with usage accounting.",
        Duration::from_secs(10),
        "TUI did not complete the priced turn",
    );

    // Mock usage is 120 input (10 cached) and 30 output tokens; the cache
    // count is already part of input, so the status cell shows 150. The cost
    // depends on DeepSeek's peak/off-peak clock, so only the token cell is
    // pinned here.
    assert_screen_has_text(
        &process,
        &mut output,
        "· 150 ·",
        "the status bar did not show the turn's tokens",
    );

    process.write(b"/cost\r").expect("open session usage");
    assert_screen_shows(
        &process,
        &mut output,
        "120 input · 30 output · 10 cached",
        "the usage surface did not report cumulative tokens",
    );
    let screen = reconstruct_screen(&output);
    let cost_line = screen
        .lines()
        .find(|line| line.trim_start().starts_with('$'))
        .expect("the usage surface did not report a cost");
    let cost = cost_line
        .split_whitespace()
        .next()
        .unwrap()
        .trim_start_matches('$');
    assert!(
        cost.parse::<f64>().unwrap() > 0.0,
        "the priced turn reported zero: {cost_line}"
    );

    process.write(b"\t").expect("switch to status");
    assert_screen_shows(&process, &mut output, "Endpoint", "Tab did not open status");

    arm_idle_exit(&mut process, &mut output);
    let status = process.wait_for_exit(Duration::from_secs(5));
    process.close_io_and_join();
    assert_eq!(status.code(), Some(130), "TUI exited with {status}");
}

#[test]
fn tui_permission_round_trips_through_the_runtime_surface() {
    if !matches!(
        orca_tools::sandbox::enforcement_state(),
        orca_core::capability::EnforcementState::Enforced
    ) {
        // This contract verifies a successful approval followed by a real
        // sandboxed process. Hosts that cannot install their OS backend must
        // reject execution, so the success-path integration is inapplicable.
        return;
    }
    let home = tempfile::tempdir().expect("temporary ORCA_HOME");
    let cwd = tempfile::tempdir().expect("temporary workspace");
    std::fs::write(home.path().join("config.toml"), "mode = \"suggest\"\n")
        .expect("configure explicit suggest mode");
    const PERMISSION_SENTINEL: &str = "PTY_PERMISSION_RESUMED";
    let prompt = format!(
        "request_permissions_then_bash {} :: printf '\\120\\124\\131\\137\\120\\105\\122\\115\\111\\123\\123\\111\\117\\116\\137\\122\\105\\123\\125\\115\\105\\104'",
        cwd.path().display()
    );
    assert!(
        !prompt.contains(PERMISSION_SENTINEL),
        "the post-permission sentinel must not be present in the rendered prompt"
    );
    let mut process = PtyProcess::spawn_with_prompt(home.path(), cwd.path(), &prompt)
        .expect("spawn permission TUI in PTY");

    let mut output = Vec::new();
    accept_new_workspace(&mut process, &mut output);
    receive_until(
        &process,
        &mut output,
        "Capability Boundary",
        Duration::from_secs(10),
        "TUI did not render the runtime-owned permission",
    );
    process.write(b"1").expect("allow permission once");
    receive_until(
        &process,
        &mut output,
        "requested shell",
        Duration::from_secs(10),
        "TUI did not advance to the runtime-owned tool approval",
    );
    process.write(b"1").expect("approve bash once");
    assert_screen_shows_wrapped_token(
        &process,
        &mut output,
        PERMISSION_SENTINEL,
        "TUI did not resume after the typed capability response",
    );
    assert_screen_shows(
        &process,
        &mut output,
        "Mock completed after tool execution.",
        "TUI did not complete after the approved tool execution",
    );

    arm_idle_exit(&mut process, &mut output);
    let status = process.wait_for_exit(Duration::from_secs(5));
    process.close_io_and_join();
    assert_eq!(status.code(), Some(130), "TUI exited with {status}");
}

/// A person who denies the approval a turn waits on reads Orca's notice and
/// nothing that looks like a crash. The runtime ends that turn as failed for
/// want of an approval, which used to put "Task failed without diagnostic
/// details" under the notice. The next prompt then runs as usual.
#[test]
fn tui_denied_approval_ends_the_turn_with_the_notice_and_no_failure_line() {
    const NOTICE: &str = "Denied. Tell Orca what to do instead.";
    let home = tempfile::tempdir().expect("temporary ORCA_HOME");
    let cwd = tempfile::tempdir().expect("temporary workspace");
    std::fs::write(home.path().join("config.toml"), "mode = \"suggest\"\n")
        .expect("configure explicit suggest mode");
    let mut process = PtyProcess::spawn_with_prompt(home.path(), cwd.path(), "bash pwd")
        .expect("spawn denied-approval TUI in PTY");

    let mut output = Vec::new();
    accept_new_workspace(&mut process, &mut output);
    receive_until(
        &process,
        &mut output,
        "requested shell",
        Duration::from_secs(20),
        "TUI did not ask to approve bash",
    );
    process.write(b"4").expect("deny bash");
    assert_screen_has_text(
        &process,
        &mut output,
        NOTICE,
        "TUI did not answer the denial with its notice",
    );
    // Typed the way a person types it: the prompt shows in the composer
    // before it is sent.
    process
        .write(PROMPT.as_bytes())
        .expect("type the next prompt");
    assert_screen_has_text(
        &process,
        &mut output,
        PROMPT,
        "the composer did not take the next prompt after the denial",
    );
    process.write(b"\r").expect("send the next prompt");
    assert_screen_shows(
        &process,
        &mut output,
        ASSISTANT_SENTINEL,
        "the prompt after the denial did not run",
    );

    let screen = reconstruct_screen(&output);
    assert_eq!(screen.matches(NOTICE).count(), 1, "screen=\n{screen}");
    assert!(
        !screen.contains("Task failed without diagnostic details"),
        "screen=\n{screen}"
    );
    assert!(
        !contains_rendered_text(&output, "runtime.missing_diagnostic"),
        "a failure line was drawn at some point; screen=\n{screen}"
    );

    arm_idle_exit(&mut process, &mut output);
    let status = process.wait_for_exit(Duration::from_secs(5));
    process.close_io_and_join();
    assert_eq!(status.code(), Some(130), "TUI exited with {status}");
}

#[test]
fn tui_cancel_returns_to_idle_through_the_runtime_surface() {
    let home = tempfile::tempdir().expect("temporary ORCA_HOME");
    let cwd = tempfile::tempdir().expect("temporary workspace");
    let mut process =
        PtyProcess::spawn_with_prompt(home.path(), cwd.path(), "mock_stream_delay_ms 10000")
            .expect("spawn cancellable TUI in PTY");

    let mut output = Vec::new();
    accept_new_workspace(&mut process, &mut output);
    receive_until(
        &process,
        &mut output,
        "Running 0s",
        Duration::from_secs(20),
        "TUI did not render the active turn before cancellation",
    );
    cancel_running_turn_and_exit(&mut process, &mut output);

    let status = process.wait_for_exit(Duration::from_secs(5));
    process.close_io_and_join();
    process.drain_output(&mut output);
    assert_eq!(status.code(), Some(130), "TUI exited with {status}");
    assert!(
        !String::from_utf8_lossy(&output).contains("Mock slow stream completed."),
        "cancelled PTY turn must not display a post-terminal completion; output={}",
        String::from_utf8_lossy(&output)
    );
}

/// A message sent the moment the command-line prompt's turn has started
/// joins the queue behind it, in view. It used to go down the controller's
/// line behind that whole turn, where nothing showed it, as if it were lost.
#[test]
fn a_message_sent_as_the_command_line_prompt_starts_is_queued_behind_it() {
    let home = tempfile::tempdir().expect("temporary ORCA_HOME");
    let cwd = tempfile::tempdir().expect("temporary workspace");
    let released = cwd.path().join("released");
    let mut process = PtyProcess::spawn_with_prompt(
        home.path(),
        cwd.path(),
        &format!("mock_stream_release_marker {}", released.display()),
    )
    .expect("spawn TUI in PTY");
    let mut output = Vec::new();
    accept_new_workspace(&mut process, &mut output);
    receive_until(
        &process,
        &mut output,
        "Running 0s",
        Duration::from_secs(20),
        "the prompt's turn did not start",
    );
    process.write(b"sent at once\r").expect("send a message");

    receive_until(
        &process,
        &mut output,
        "Queued 1",
        Duration::from_secs(10),
        "the message was not queued while the prompt's turn ran",
    );
    assert!(
        reconstruct_screen(&output).contains("sent at once"),
        "the queue does not list the message; reconstructed screen=\n{}",
        reconstruct_screen(&output)
    );

    cancel_running_turn_and_exit(&mut process, &mut output);
    let status = process.wait_for_exit(Duration::from_secs(5));
    process.close_io_and_join();
    assert_eq!(status.code(), Some(130), "TUI exited with {status}");
}

/// A queued message the runtime has sent leaves the queue strip: it is the
/// turn under way, which the conversation shows as the user's message, and
/// the strip lists only what still waits. It used to stay at the top of the
/// strip, marked as running, as if it had not been sent.
#[test]
fn a_queued_message_leaves_the_strip_once_it_is_sent() {
    let home = tempfile::tempdir().expect("temporary ORCA_HOME");
    let cwd = tempfile::tempdir().expect("temporary workspace");
    let first_released = cwd.path().join("first-released");
    let second_released = cwd.path().join("second-released");
    let mut process = PtyProcess::spawn_with_prompt(
        home.path(),
        cwd.path(),
        &format!("mock_stream_release_marker {}", first_released.display()),
    )
    .expect("spawn TUI in PTY");
    let mut output = Vec::new();
    accept_new_workspace(&mut process, &mut output);
    receive_until(
        &process,
        &mut output,
        "Running 0s",
        Duration::from_secs(20),
        "the first turn did not start",
    );
    process
        .write(format!("mock_stream_release_marker {}\r", second_released.display()).as_bytes())
        .expect("queue a message");
    process.write(b"third waits\r").expect("queue another");
    receive_until(
        &process,
        &mut output,
        "Queued 2",
        Duration::from_secs(10),
        "the two messages were not queued",
    );

    std::fs::write(&first_released, "").expect("end the first turn");
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let screen = reconstruct_screen(&output);
        let lines = screen.lines().collect::<Vec<_>>();
        // A PTY read can end between the changed queue header and the row
        // below it. Wait for the complete expected screen, rather than
        // asserting against a half-painted frame with the previous row.
        if let Some(header) = lines.iter().position(|line| line.contains("Queued 1"))
            && lines
                .get(header + 1)
                .is_some_and(|line| line.contains("third waits"))
        {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "the strip did not let go of the message sent; reconstructed screen=\n{screen}"
        );
        if let Some(chunk) = process.receive_output(Duration::from_millis(50)) {
            output.extend_from_slice(&chunk);
        }
    }

    cancel_running_turn_and_exit(&mut process, &mut output);
    let status = process.wait_for_exit(Duration::from_secs(5));
    process.close_io_and_join();
    assert_eq!(status.code(), Some(130), "TUI exited with {status}");
}

#[test]
fn tui_tasks_workspace_stops_one_subagent_without_terminal_spam() {
    for from_conversation in [false, true] {
        stop_one_subagent_without_terminal_spam(from_conversation);
    }
}

fn stop_one_subagent_without_terminal_spam(from_conversation: bool) {
    let home = tempfile::tempdir().expect("temporary ORCA_HOME");
    let cwd = tempfile::tempdir().expect("temporary workspace");
    std::fs::write(home.path().join("config.toml"), "mode = \"full-auto\"\n")
        .expect("configure full-auto mode");
    let release_marker = cwd.path().join("release-subagent");
    let mut process = PtyProcess::spawn_with_prompt(
        home.path(),
        cwd.path(),
        &format!(
            "subagent mock_stream_release_marker {}",
            release_marker.display()
        ),
    )
    .expect("spawn subagent TUI in PTY");
    let mut output = Vec::new();
    accept_new_workspace(&mut process, &mut output);
    assert_screen_shows(
        &process,
        &mut output,
        "Agents 1 active",
        "parent did not expose the running child",
    );

    let mut cancellation_frames = Vec::new();
    if from_conversation {
        let dock = wait_for_screen(
            &process,
            &mut output,
            |frame| frame.contains(" · running") && frame.contains("thinking, turn 1"),
            "the child needs a bound conversation in the dock",
        );
        let row = dock
            .lines()
            .position(|line| line.contains(" · running"))
            .unwrap()
            + 1;
        process
            .write(format!("\x1b[<0;6;{row}M\x1b[<0;6;{row}m").as_bytes())
            .unwrap();
        assert_screen_has_text(
            &process,
            &mut output,
            "Main is running · Esc return",
            "child was not focused",
        );
        process.write(b"/stop\r").expect("stop the focused child");
        cancellation_frames.push(wait_for_screen(
            &process,
            &mut output,
            |frame| frame.contains("This agent has finished. Its conversation is read-only."),
            "the focused child did not stop",
        ));
    } else {
        process.write(b"/agents\r").expect("open Tasks workspace");
        assert_screen_shows(
            &process,
            &mut output,
            "Tasks Workspace",
            "TUI did not open the unified Tasks workspace",
        );
        assert_screen_shows(
            &process,
            &mut output,
            "mock_stream_release_marker",
            "Tasks workspace did not expose the child",
        );
        process.write(b"s").expect("stop selected subagent");
        assert_screen_shows(
            &process,
            &mut output,
            "stopped by user",
            "Tasks workspace did not converge to the actor-owned stop activity",
        );
    }

    process.write(&[0x1b]).expect("close Tasks workspace");
    std::thread::sleep(Duration::from_millis(400));
    process.drain_output(&mut output);
    assert!(
        process
            .try_wait()
            .expect("poll TUI after task stop")
            .is_none(),
        "stopping a child must keep the parent TUI alive"
    );
    // The child never finishes on its own: its release marker is never
    // written. Main's reply after the stopped call shows that the stop did
    // not end main's turn: the turn went on to its reply.
    assert_screen_shows(
        &process,
        &mut output,
        "Mock completed after tool execution.",
        "stopping one subagent ended the parent's turn instead of letting it go on",
    );
    if from_conversation {
        let saved: Vec<_> = std::fs::read_dir(home.path().join("task-sessions"))
            .unwrap()
            .flatten()
            .filter_map(|entry| std::fs::read_to_string(entry.path().join("tasks.json")).ok())
            .collect();
        assert_eq!(
            saved
                .iter()
                .map(|file| file
                    .matches("the person using Orca stopped this subagent from its conversation;")
                    .count())
                .sum::<usize>(),
            1,
            "{saved:?}"
        );
    }
    let rendered = String::from_utf8_lossy(&output);
    assert!(
        rendered.matches("Stopping ").count() <= 3,
        "subagent stop notice was rendered in a loop; output={rendered}"
    );

    arm_idle_exit(&mut process, &mut output);
    let status = process.wait_for_exit(Duration::from_secs(5));
    process.close_io_and_join();
    assert_eq!(status.code(), Some(130), "TUI exited with {status}");
    if from_conversation {
        let mut process =
            PtyProcess::spawn_resumed_without_prompt(home.path(), cwd.path(), "latest").unwrap();
        let mut output = Vec::new();
        assert_screen_has_text(
            &process,
            &mut output,
            "Resumed saved conversation.",
            "main did not resume",
        );
        process.write(b"/agents\r").unwrap();
        wait_for_screen(
            &process,
            &mut output,
            |frame| frame.contains("Tasks Workspace") && frame.contains("stopped by user"),
            "stopped agent did not appear after resume",
        );
        process.write(b"\r").unwrap();
        cancellation_frames.push(wait_for_screen(
            &process,
            &mut output,
            |frame| frame.contains("This agent has finished. Its conversation is read-only."),
            "stopped agent did not open after resume",
        ));
        process.write(&[0x1b]).unwrap();
        arm_idle_exit(&mut process, &mut output);
        assert_eq!(
            process.wait_for_exit(Duration::from_secs(5)).code(),
            Some(130)
        );
        process.close_io_and_join();

        for frame in &cancellation_frames {
            assert!(
                frame.contains("Task cancelled")
                    && frame.contains("The current task was cancelled before completion.")
                    && !frame.contains("Submit the request again to retry."),
                "finished and resumed frames: {cancellation_frames:#?}"
            );
        }
    }
}

#[test]
fn tui_esc_closes_agents_before_returning_from_the_running_child() {
    let home = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    std::fs::write(home.path().join("config.toml"), "mode = \"full-auto\"\n").unwrap();
    let sibling_marker = cwd.path().join("release-async");
    let initial_marker = cwd.path().join("release-sync-first-turn");
    let final_marker = cwd.path().join("release-sync-last-tool");
    std::fs::write(cwd.path().join("witness.txt"), "hello").unwrap();
    let prompt = format!(
        "subagent async_then_sync mock_stream_release_marker {}\nmock_second_child mock_stream_release_marker {}",
        sibling_marker.display(),
        initial_marker.display(),
    );
    let mut process = PtyProcess::spawn_with_prompt(home.path(), cwd.path(), &prompt).unwrap();
    let mut output = Vec::new();
    accept_new_workspace(&mut process, &mut output);
    let dock = wait_for_screen(
        &process,
        &mut output,
        |frame| {
            frame.contains("Agents 2 active")
                && frame.contains(" sync child · running")
                && frame.matches("thinking, turn 1").count() == 2
        },
        "both children must be running in the dock",
    );
    let row = dock
        .lines()
        .position(|line| line.contains(" sync child · running"))
        .unwrap()
        + 1;
    process
        .write(format!("\x1b[<0;6;{row}M\x1b[<0;6;{row}m").as_bytes())
        .unwrap();
    let child_text = |frame: &str| {
        user_lines_showing(frame, "mock_stream_release_marker") == 1
            && user_lines_showing(frame, "subagent async_then_sync") == 0
    };
    let child = wait_for_screen(
        &process,
        &mut output,
        |frame| {
            child_text(frame)
                && frame.contains("Main is running · Esc return")
                && frame.contains("Running ")
                && frame.contains("› sync child · running")
        },
        "did not visit the sync child's own conversation",
    );
    assert!(!child.contains("Esc interrupt"), "{child}");
    assert!(child.contains(" · /stop"), "{child}");
    let follow_up = format!(
        "mock_stream_tool_release_marker {}\r",
        serde_json::json!({
            "marker": final_marker,
            "firstToolPrompt": "read witness.txt",
            "toolPrompt": "read witness.txt"
        })
    );
    process.write(follow_up.as_bytes()).unwrap();
    assert_screen_has_text(&process, &mut output, "Queued 1", "sync follow-up queued");
    std::fs::write(initial_marker, b"release").unwrap();
    let child = wait_for_screen(
        &process,
        &mut output,
        |frame| {
            frame.contains("Main is running · Esc return")
                && frame
                    .lines()
                    .any(|row| row.contains("✓ read") && row.contains("witness.txt"))
                && frame
                    .lines()
                    .zip(frame.lines().skip(1))
                    .any(|(row, detail)| {
                        row.contains("› sync child · running")
                            && detail.contains("thinking, turn 3")
                    })
        },
        "sync child did not publish progress after reading the file",
    );
    let elapsed = |frame: &str| {
        frame.lines().find_map(|line| {
            let (_, running) = line.split_once("Running ")?;
            let (elapsed, _) = running.split_once(" · ")?;
            Some(elapsed.to_owned())
        })
    };
    let before_enter = output.len();
    let before_elapsed = elapsed(&child).expect("visible child timer");
    process.write(b"\r").expect("reopen the marked child");
    wait_for_screen(
        &process,
        &mut output,
        |frame| {
            frame.contains("Main is running · Esc return")
                && elapsed(frame).is_some_and(|elapsed| elapsed != before_elapsed)
        },
        "the visible child timer did not advance after Enter",
    );
    // A main activity row would stay visible across more than 64 bytes of
    // updates, even when the PTY reader batches several draws together.
    for end in (before_enter..output.len())
        .step_by(64)
        .chain(std::iter::once(output.len()))
    {
        let frame = reconstruct_screen(&output[..end]);
        assert!(
            !frame.contains("Esc interrupt"),
            "Enter showed main:\n{frame}"
        );
    }
    process.write(b"/agents\r").unwrap();
    let sibling_selected = |frame: &str| {
        frame.lines().any(|line| {
            line.starts_with('│') && line.contains('›') && line.contains("async child · running")
        })
    };
    let panel = wait_for_screen(
        &process,
        &mut output,
        |frame| {
            frame.contains("Tasks Workspace")
                && frame.contains("s stop")
                && frame.contains("Focus ")
                && frame.contains("async child · running")
                && frame.contains(" sync child · running")
        },
        "child did not open the agents panel",
    );
    if !sibling_selected(&panel) {
        let rows: Vec<_> = panel
            .lines()
            .filter(|line| line.starts_with('│') && line.contains("child · running"))
            .collect();
        let async_index = rows
            .iter()
            .position(|row| row.contains("async child"))
            .unwrap();
        let selected = rows.iter().position(|row| row.contains('›')).unwrap();
        process
            .write(if async_index < selected {
                b"\x1b[A"
            } else {
                b"\x1b[B"
            })
            .unwrap();
        wait_for_screen(
            &process,
            &mut output,
            sibling_selected,
            "sibling was not selected",
        );
    }
    process.write(b"s").unwrap();
    wait_for_screen(
        &process,
        &mut output,
        |frame| {
            frame.contains("Tasks Workspace")
                && frame.contains("async child · stopped")
                && frame.contains(" sync child · running")
        },
        "s did not stop only the sibling",
    );
    process.write(b"\x1b").unwrap();
    let child = wait_for_screen(
        &process,
        &mut output,
        |frame| {
            !frame.contains("Tasks Workspace")
                && child_text(frame)
                && frame.contains("Main is running · Esc return")
                && frame.contains("Stopping \"async child\".")
        },
        "first Esc must reveal the child and its stop notice",
    );
    assert_eq!(
        child.matches("Stopping \"async child\".").count(),
        1,
        "{child}"
    );
    process.write(b"\x1b").unwrap();
    let main = wait_for_screen(
        &process,
        &mut output,
        |frame| {
            !frame.contains("Esc return")
                && user_lines_showing(frame, "subagent async_then_sync") == 1
                && frame.contains("Running ")
                && frame.contains("Esc interrupt")
                && frame.contains("Agents 1 active")
        },
        "second Esc must restore running main",
    );
    assert!(
        !main.contains("Task cancelled") && !main.contains("Agent cancelled"),
        "{main}"
    );
    std::fs::write(final_marker, b"release").unwrap();
    arm_idle_exit(&mut process, &mut output);
    let status = process.wait_for_exit(Duration::from_secs(5));
    process.close_io_and_join();
    assert_eq!(status.code(), Some(130));
}

#[test]
fn tui_docks_an_agent_that_a_queued_message_starts() {
    let home = tempfile::tempdir().expect("temporary ORCA_HOME");
    let cwd = tempfile::tempdir().expect("temporary workspace");
    std::fs::write(home.path().join("config.toml"), "mode = \"full-auto\"\n")
        .expect("configure full-auto mode");
    let release_marker = cwd.path().join("release-queued-subagent");
    let mut process =
        PtyProcess::spawn_with_prompt(home.path(), cwd.path(), "mock_stream_delay_ms 1500")
            .expect("spawn TUI in PTY");
    let mut output = Vec::new();
    accept_new_workspace(&mut process, &mut output);
    assert_screen_shows(
        &process,
        &mut output,
        "Mock slow stream started.",
        "the first turn did not start",
    );
    process
        .write(
            format!(
                "subagent mock_stream_release_marker {}\r",
                release_marker.display()
            )
            .as_bytes(),
        )
        .expect("queue a message that starts an agent");
    assert_screen_shows(
        &process,
        &mut output,
        "Agents 1 active",
        "the agent a queued message started never reached the dock",
    );

    std::fs::write(&release_marker, b"release").expect("release the agent");
    arm_idle_exit(&mut process, &mut output);
    let status = process.wait_for_exit(Duration::from_secs(10));
    process.close_io_and_join();
    assert_eq!(status.code(), Some(130), "TUI exited with {status}");
}

#[test]
fn tui_shows_a_background_agents_progress_while_the_parent_turn_waits_on_it() {
    let home = tempfile::tempdir().expect("temporary ORCA_HOME");
    let cwd = tempfile::tempdir().expect("temporary workspace");
    std::fs::write(home.path().join("config.toml"), "mode = \"full-auto\"\n")
        .expect("configure full-auto mode");
    let release_marker = cwd.path().join("release-background-agent");
    let mut process = PtyProcess::spawn_with_prompt(
        home.path(),
        cwd.path(),
        &format!(
            "subagent async mock_stream_release_marker {}",
            release_marker.display()
        ),
    )
    .expect("spawn background-agent TUI in PTY");
    let mut output = Vec::new();
    accept_new_workspace(&mut process, &mut output);
    assert_screen_shows(
        &process,
        &mut output,
        "Agents 1 active",
        "parent did not expose the running background agent",
    );
    // The agent is parked on its marker and the parent turn waits for it, so
    // its progress can only arrive through the relay poll of a running turn,
    // which used to be starved until the turn ended.
    assert_screen_shows(
        &process,
        &mut output,
        "thinking,",
        "the background agent's progress did not reach the screen while the parent turn ran",
    );

    std::fs::write(&release_marker, b"release").expect("release background agent");
    assert_screen_shows(
        &process,
        &mut output,
        "Agent completed",
        "the background agent's completion did not reach the screen",
    );

    arm_idle_exit(&mut process, &mut output);
    let status = process.wait_for_exit(Duration::from_secs(5));
    process.close_io_and_join();
    assert_eq!(status.code(), Some(130), "TUI exited with {status}");
}

#[test]
fn tui_return_from_an_agent_keeps_the_running_main() {
    return_from_marker_held_agent(ReturnScenario::Running);
}

#[test]
fn tui_an_agents_queued_messages_are_listed_above_its_composer() {
    return_from_marker_held_agent(ReturnScenario::AgentQueue);
}

#[test]
fn tui_a_stopped_agents_unsent_messages_come_back_to_the_composer() {
    return_from_marker_held_agent(ReturnScenario::StopAgentWithQueue);
}

#[test]
fn tui_return_from_an_agent_restores_the_queued_turns_open_text() {
    return_from_marker_held_agent(ReturnScenario::Queued);
}

#[test]
fn tui_return_from_an_agent_restores_mains_pending_approval() {
    return_from_marker_held_agent(ReturnScenario::Approval);
}

#[test]
fn tui_return_from_an_agent_restores_the_queued_approval() {
    return_from_marker_held_agent(ReturnScenario::QueuedApproval);
}

#[test]
fn tui_return_from_an_agent_orders_queued_text_and_tool() {
    return_from_marker_held_agent(ReturnScenario::QueuedTool { visit: true });
}

#[test]
fn tui_live_main_orders_queued_text_and_tool() {
    return_from_marker_held_agent(ReturnScenario::QueuedTool { visit: false });
}

#[test]
fn tui_ctrl_c_from_a_finished_agent_interrupts_mains_queued_turn() {
    return_from_marker_held_agent(ReturnScenario::Interrupt);
}

#[test]
fn tui_quit_with_a_running_agent_and_main_by_sigterm() {
    return_from_marker_held_agent(ReturnScenario::QuitBySignal);
}

#[test]
fn tui_quit_with_a_running_agent_and_main_by_keyboard() {
    return_from_marker_held_agent(ReturnScenario::QuitByKeyboard);
}

enum ReturnScenario {
    QuitBySignal,
    QuitByKeyboard,
    Running,
    AgentQueue,
    StopAgentWithQueue,
    Queued,
    Interrupt,
    Approval,
    QueuedApproval,
    QueuedTool { visit: bool },
}

fn click_held_agent(process: &mut PtyProcess, frame: &str) {
    let row = frame
        .lines()
        .position(|line| line.contains("mock_stream_release_marker") && !line.contains("subagent"))
        .unwrap()
        + 1;
    process
        .write(format!("\x1b[<0;6;{row}M\x1b[<0;6;{row}m").as_bytes())
        .unwrap();
}

fn return_from_marker_held_agent(scenario: ReturnScenario) {
    let interrupt = matches!(scenario, ReturnScenario::Interrupt);
    let queue_next_turn = !matches!(
        scenario,
        ReturnScenario::Running
            | ReturnScenario::AgentQueue
            | ReturnScenario::StopAgentWithQueue
            | ReturnScenario::Approval
            | ReturnScenario::QuitBySignal
            | ReturnScenario::QuitByKeyboard
    );
    let approval = matches!(scenario, ReturnScenario::Approval);
    let queued_approval = matches!(scenario, ReturnScenario::QueuedApproval);
    let queued_tool = matches!(scenario, ReturnScenario::QueuedTool { .. });
    let visit = !matches!(scenario, ReturnScenario::QueuedTool { visit: false });
    let home = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let marker = cwd.path().join("release");
    let mode = if approval || queued_approval {
        "suggest"
    } else {
        "full-auto"
    };
    std::fs::write(
        home.path().join("config.toml"),
        format!("mode = \"{mode}\"\n"),
    )
    .unwrap();
    let mut prompt = format!(
        "subagent async mock_stream_release_marker {}",
        marker.display()
    );
    let ask = cwd.path().join("ask");
    if approval || queued_approval || queued_tool {
        std::fs::write(cwd.path().join("witness.txt"), "before").unwrap();
    }
    if approval {
        prompt = format!(
            "mock_stream_tool_release_marker {}",
            serde_json::json!({"marker":ask, "toolPrompt":"edit witness.txt :: before => after", "firstToolPrompt":prompt})
        );
    }
    let mut process = PtyProcess::spawn_with_prompt(home.path(), cwd.path(), &prompt).unwrap();
    let mut output = Vec::new();
    accept_new_workspace(&mut process, &mut output);
    if approval || queued_approval {
        assert_screen_has_text(
            &process,
            &mut output,
            "Approve · subagent",
            "main did not ask to start the agent",
        );
        process.write(b"1").unwrap();
    }
    if !approval {
        assert_screen_has_text(
            &process,
            &mut output,
            "Delegating to 1 agent",
            "missing live delegation",
        );
    }
    assert_screen_has_text(&process, &mut output, "thinking,", "child has not started");
    if queue_next_turn {
        let prompt = if queued_approval {
            format!(
                "mock_stream_tool_release_marker {}\r",
                serde_json::json!({"marker":ask,"toolPrompt":"edit witness.txt :: before => after"})
            )
        } else if queued_tool {
            format!(
                "mock_stream_tool_release_marker {}\r",
                serde_json::json!({"marker":ask,"toolPrompt":"read witness.txt", "retainText":true})
            )
        } else if interrupt {
            "mock_stream_delay_ms 30000\r".to_owned()
        } else {
            "mock_stream_delay_ms 4000\r".to_owned()
        };
        process.write(prompt.as_bytes()).unwrap();
        assert_screen_shows(&process, &mut output, "Queued", "main prompt not queued");
    }
    if visit {
        click_held_agent(&mut process, &reconstruct_screen(&output));
        assert_screen_has_text(
            &process,
            &mut output,
            "Main is running · Esc return",
            "did not enter the live child",
        );
    }
    if matches!(scenario, ReturnScenario::StopAgentWithQueue) {
        let first = "first unsent agent message";
        let second = "second unsent agent message";
        let draft = "newer unsent draft";
        for (count, text) in [(1, first), (2, second)] {
            process.write(format!("{text}\r").as_bytes()).unwrap();
            assert_screen_has_text(
                &process,
                &mut output,
                &format!("Queued {count}"),
                "message did not queue",
            );
        }
        process.write(draft.as_bytes()).unwrap();
        assert_screen_has_text(
            &process,
            &mut output,
            draft,
            "newer draft was not displayed",
        );
        // Return to main, then open its Agents panel through the dock while
        // leaving the shared composer alone.
        process.write(b"\x1b").unwrap();
        let main = wait_for_screen(
            &process,
            &mut output,
            |frame| {
                let rows: Vec<_> = frame.lines().collect();
                rows.windows(8).any(|rows| {
                    rows[0].contains("Esc interrupt")
                        && rows[1].contains("Agents 1 active")
                        && rows[2].contains("Main [default]")
                        && rows[3].contains("mock_stream_release_marker")
                        && rows[5].starts_with('─')
                        && rows[6].contains(draft)
                        && rows[7].starts_with('─')
                }) && !frame.contains("Esc return")
                    && !frame.contains("Queued 2")
            },
            "Esc did not return to main with the draft",
        );
        let row = main.lines().count()
            - main
                .lines()
                .rev()
                .position(|line| line.contains("Agents 1 active"))
                .unwrap();
        process
            .write(format!("\x1b[<0;6;{row}M\x1b[<0;6;{row}m").as_bytes())
            .unwrap();
        wait_for_screen(
            &process,
            &mut output,
            |frame| frame.contains("Tasks Workspace") && frame.contains("s stop"),
            "agents panel did not open",
        );
        process.write(b"s").unwrap();
        wait_for_screen(
            &process,
            &mut output,
            |frame| frame.contains("Tasks Workspace") && frame.contains("history stopped by user"),
            "Tasks Workspace did not show the stopped agent",
        );
        process.write(b"\x1b").unwrap();
        wait_for_screen(
            &process,
            &mut output,
            |frame| !frame.contains("Tasks Workspace"),
            "agents panel did not close",
        );
        assert_screen_has_text(
            &process,
            &mut output,
            "Agent stopped: mock_stream_release_marker",
            "closing Tasks Workspace did not reveal the stop in the transcript",
        );
        let notice = format!(
            "Messages queued for mock_stream_release_marker {} came back to the composer.",
            marker.display()
        );
        let frame = wait_for_screen(
            &process,
            &mut output,
            |frame| {
                let rows: Vec<_> = frame.lines().map(str::trim).collect();
                rows.windows(5).any(|rows| {
                    rows[0].contains(draft)
                        && rows[1].is_empty()
                        && rows[2].contains(first)
                        && rows[3].is_empty()
                        && rows[4].contains(second)
                }) && frame.contains("Messages queued for")
            },
            "the draft and returned queue were not shown in order",
        );
        let transcript = frame.split_whitespace().collect::<Vec<_>>().join(" ");
        assert_eq!(
            transcript.matches("Messages queued for").count(),
            1,
            "{frame}"
        );
        assert!(transcript.contains(&notice), "{frame}");
        assert_eq!(user_lines_showing(&frame, first), 0, "{frame}");
        assert_eq!(user_lines_showing(&frame, second), 0, "{frame}");
        process.write(&[0x15]).unwrap();
        arm_idle_exit(&mut process, &mut output);
        let status = process.wait_for_exit(Duration::from_secs(5));
        process.close_io_and_join();
        assert_eq!(status.code(), Some(130));
        return;
    }
    if matches!(scenario, ReturnScenario::AgentQueue) {
        let queued_release = cwd.path().join("queued-release");
        let first = "mock_stage3 second";
        let second = "mock_stage3 latest child message";
        for (count, text) in [
            (1, format!("{first} {}", queued_release.display())),
            (2, second.to_owned()),
        ] {
            process.write(format!("{text}\r").as_bytes()).unwrap();
            assert_screen_has_text(
                &process,
                &mut output,
                &format!("Queued {count}"),
                "agent prompt not queued on screen",
            );
        }
        let both_rows = |frame: &str| {
            let first_row = frame.find(&format!("↳ {first}"));
            let second_row = frame.find(&format!("↳ {second}"));
            matches!((first_row, second_row), (Some(first), Some(second)) if first < second)
        };
        wait_for_screen(
            &process,
            &mut output,
            both_rows,
            "both queued rows were not listed in order",
        );
        process.write(b"\x1b").unwrap();
        let main = wait_for_screen(
            &process,
            &mut output,
            |frame| {
                frame.contains("Esc interrupt")
                    && !frame.contains("Esc return")
                    && user_lines_showing(frame, "subagent async") == 1
                    && !frame.contains("↳ mock_stage3")
            },
            "Esc did not return to main",
        );
        assert!(!main.contains(first) && !main.contains(second), "{main}");
        click_held_agent(&mut process, &main);
        wait_for_screen(
            &process,
            &mut output,
            |frame| frame.contains("Esc return") && both_rows(frame),
            "reopened child did not hydrate both queued rows",
        );

        std::fs::write(&marker, b"").unwrap();
        wait_for_screen(
            &process,
            &mut output,
            |frame| {
                frame.contains("Queued 1")
                    && frame.contains(&format!("↳ {second}"))
                    && !frame.contains(&format!("↳ {first}"))
                    && user_lines_showing(frame, first) == 1
            },
            "the running message stayed in the queue preview",
        );
        std::fs::write(&queued_release, b"").unwrap();
        wait_for_screen(
            &process,
            &mut output,
            |frame| {
                !frame.contains("↳ mock_stage3")
                    && user_lines_showing(frame, first) == 1
                    && user_lines_showing(frame, second) == 1
            },
            "the actor did not drain both messages exactly once",
        );
        assert_screen_has_text(
            &process,
            &mut output,
            "This agent has finished. Its conversation is read-only.",
            "the child did not settle after draining",
        );
        let finished = reconstruct_screen(&output);
        assert_eq!(user_lines_showing(&finished, first), 1, "{finished}");
        assert_eq!(user_lines_showing(&finished, second), 1, "{finished}");
        assert!(!finished.contains("↳ mock_stage3"), "{finished}");
        process.write(b"\x1b").unwrap();
        // Wait for Escape to return to main before sending Ctrl+C. A legacy
        // terminal can read back-to-back Escape and Ctrl+C as one modified key.
        wait_for_screen(
            &process,
            &mut output,
            |frame| {
                user_lines_showing(frame, "subagent async") == 1 && !frame.contains("Esc return")
            },
            "Esc did not return to main after the agent finished",
        );
        arm_idle_exit(&mut process, &mut output);
        let status = process.wait_for_exit(Duration::from_secs(5));
        process.close_io_and_join();
        assert_eq!(status.code(), Some(130));
        return;
    }
    if matches!(
        scenario,
        ReturnScenario::QuitBySignal | ReturnScenario::QuitByKeyboard
    ) {
        assert!(!marker.exists());
        let (started, trigger, code) = if matches!(scenario, ReturnScenario::QuitByKeyboard) {
            process.write(b"\x03").unwrap();
            let deadline = Instant::now() + Duration::from_secs(10);
            loop {
                let frame = reconstruct_screen(&output);
                if !frame.contains("Main is running") && !frame.contains("Esc interrupt") {
                    break;
                }
                assert!(Instant::now() < deadline, "turns did not settle: {frame}");
                if let Some(chunk) = process.receive_output(Duration::from_millis(100)) {
                    output.extend_from_slice(&chunk);
                }
            }
            process.write(b"\x03").unwrap();
            assert_screen_has_text(
                &process,
                &mut output,
                "Press Ctrl+C again to quit",
                "keyboard quit was not armed",
            );
            let started = Instant::now();
            process.write(b"\x03").unwrap();
            (started, "keyboard (last Ctrl+C)", 130)
        } else {
            let started = Instant::now();
            process.sigterm();
            (started, "SIGTERM", 143)
        };
        let status = process.wait_for_exit(Duration::from_secs(10));
        eprintln!(
            "running agent and main: {trigger} to exit {:.3} s",
            started.elapsed().as_secs_f64()
        );
        assert_eq!(status.code(), Some(code));
        process.close_io_and_join();
        return;
    }
    if queue_next_turn {
        std::fs::write(&marker, b"").unwrap();
    }
    if queued_approval {
        assert_screen_has_text(
            &process,
            &mut output,
            "This agent has finished. Its conversation is read-only.",
            "the agent did not settle before the queued approval",
        );
        process.write(b"/side\r").unwrap();
        assert_screen_has_text(
            &process,
            &mut output,
            "side conversations are unavailable while a child is focused",
            "controller did not answer in the finished agent's view",
        );
    }
    if approval || queued_approval {
        std::fs::write(&ask, b"").unwrap();
        assert_screen_has_text(
            &process,
            &mut output,
            "Main needs your approval",
            "main did not ask during the visit",
        );
        process.write(b"\x1b").unwrap();
        assert_screen_has_text(
            &process,
            &mut output,
            "Approve · edit",
            "Esc did not restore main's request",
        );
        process.write(b"4").unwrap();
        assert_screen_has_text(
            &process,
            &mut output,
            "Denied. Tell Orca what to do instead.",
            "returned approval did not take the answer",
        );
        std::fs::write(&marker, b"").unwrap();
        arm_idle_exit(&mut process, &mut output);
        let status = process.wait_for_exit(Duration::from_secs(5));
        process.close_io_and_join();
        assert_eq!(status.code(), Some(130));
        assert_eq!(
            std::fs::read_to_string(cwd.path().join("witness.txt")).unwrap(),
            "before"
        );
        return;
    }
    if queued_tool {
        let prefix = "Mock slow tool stream started.";
        if visit {
            let deadline = Instant::now() + Duration::from_secs(10);
            while !session_contains(
                &home.path().join("sessions"),
                &format!(r#""text":"{prefix}\n""#),
            ) {
                assert!(Instant::now() < deadline, "queued tool turn did not stream");
                std::thread::sleep(Duration::from_millis(25));
            }
            std::fs::write(&ask, b"").unwrap();
            while !session_contains(
                &home.path().join("sessions"),
                r#""name":"read_file","terminal":{"kind":"Success""#,
            ) {
                assert!(
                    Instant::now() < deadline,
                    "queued tool did not finish during visit"
                );
                std::thread::sleep(Duration::from_millis(25));
            }
            process.write(b"\x1b").unwrap();
        }
        assert_screen_has_text(
            &process,
            &mut output,
            prefix,
            "missing open text before tool",
        );
        std::fs::write(&ask, b"").unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if let Some(chunk) = process.receive_output(Duration::from_millis(100)) {
                output.extend_from_slice(&chunk);
            }
            let frame = reconstruct_screen(&output);
            if let Some((_, after)) = frame.split_once(prefix)
                && let Some((tool_rows, _)) =
                    after.split_once("Mock completed after tool execution.")
                && tool_rows
                    .lines()
                    .any(|row| row.contains("✓ read") && row.contains("witness.txt"))
            {
                assert_eq!(frame.matches(prefix).count(), 1, "{frame}");
                break;
            }
            assert!(
                Instant::now() < deadline,
                "queued text/tool/tail not in order:\n{frame}"
            );
        }
        arm_idle_exit(&mut process, &mut output);
        let status = process.wait_for_exit(Duration::from_secs(5));
        process.close_io_and_join();
        assert_eq!(status.code(), Some(130));
        return;
    }
    if queue_next_turn {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !session_contains(
            &home.path().join("sessions"),
            r#""text":"Mock slow stream started.""#,
        ) {
            assert!(
                Instant::now() < deadline,
                "queued main turn did not stream while visiting"
            );
            std::thread::sleep(Duration::from_millis(25));
        }
    }
    if interrupt {
        assert_screen_has_text(
            &process,
            &mut output,
            "Main is running · Esc return",
            "queued main is not running behind the finished child",
        );
        process.drain_output(&mut output);
        let queued_record = std::fs::read_dir(home.path().join("operations"))
            .unwrap()
            .flatten()
            .map(|entry| entry.path())
            .find(|path| {
                path.extension().is_some_and(|ext| ext == "jsonl")
                    && std::fs::read_to_string(path).is_ok_and(|record| {
                        record.contains(r#""type":"turn_started""#)
                            && !record.contains(r#""type":"operation_terminal""#)
                    })
            })
            .expect("the queued turn is the remaining open operation");
        process.write(b"\x03").unwrap();
        let deadline = Instant::now() + Duration::from_secs(8);
        loop {
            if let Some(chunk) = process.receive_output(Duration::from_millis(100)) {
                output.extend_from_slice(&chunk);
            }
            let frame = reconstruct_screen(&output);
            assert!(!frame.contains("Press Ctrl+C again"), "{frame}");
            if std::fs::read_to_string(&queued_record)
                .unwrap()
                .contains(r#""terminal":{"cancelled""#)
                && !frame.contains("Main is running")
            {
                break;
            }
            assert!(Instant::now() < deadline, "{frame}");
            std::thread::sleep(Duration::from_millis(25));
        }
        process.write(b"\x1b").unwrap();
        assert_screen_has_text(
            &process,
            &mut output,
            "Task cancelled",
            "Esc did not rebuild the interrupted main turn",
        );
        let frame = reconstruct_screen(&output);
        assert!(
            !frame.contains("Esc interrupt") && !frame.contains("Mock slow stream completed."),
            "{frame}"
        );
        arm_idle_exit(&mut process, &mut output);
        let status = process.wait_for_exit(Duration::from_secs(5));
        process.close_io_and_join();
        assert_eq!(status.code(), Some(130));
        return;
    }
    process.write(b"\x1b").unwrap();
    assert_screen_has_text(
        &process,
        &mut output,
        "Mock completed after tool execution.",
        "did not return to main",
    );
    if queue_next_turn {
        assert_screen_has_text(
            &process,
            &mut output,
            "Mock slow stream started.",
            "main's open text did not return",
        );
    }
    assert_screen_has_text(
        &process,
        &mut output,
        "Esc interrupt",
        "main's running row did not return",
    );
    let frame = reconstruct_screen(&output);
    assert!(
        !frame.contains("Inherited conversation context."),
        "{frame}"
    );
    assert!(
        frame.lines().any(|line| line.contains("Running")
            && line.contains("Esc interrupt")
            && !line.contains("Main is running")),
        "{frame}"
    );
    if queue_next_turn {
        assert!(
            frame.contains("Mock slow stream started.")
                && frame.contains("Esc interrupt")
                && !frame.contains("Mock slow stream completed."),
            "{frame}"
        );
        assert_screen_has_text(
            &process,
            &mut output,
            "Mock slow stream started.Mock slow stream completed.",
            "the restored reply did not continue",
        );
        let frame = reconstruct_screen(&output);
        assert_eq!(
            frame
                .matches("Mock slow stream started.Mock slow stream completed.")
                .count(),
            1,
            "{frame}"
        );
        assert_eq!(
            frame.matches("Mock slow stream started.").count(),
            1,
            "{frame}"
        );
    } else {
        assert!(frame.contains("Agents 1 active"), "{frame}");
        assert_eq!(frame.matches("Delegating to 1 agent").count(), 1, "{frame}");
        std::fs::write(&marker, b"").unwrap();
    }
    arm_idle_exit(&mut process, &mut output);
    let status = process.wait_for_exit(Duration::from_secs(5));
    process.close_io_and_join();
    assert_eq!(status.code(), Some(130));
}

fn session_contains(path: &std::path::Path, needle: &str) -> bool {
    std::fs::read_dir(path).unwrap().flatten().any(|entry| {
        let path = entry.path();
        if path.is_dir() {
            session_contains(&path, needle)
        } else {
            path.extension().is_some_and(|ext| ext == "jsonl")
                && std::fs::read_to_string(path).unwrap().contains(needle)
        }
    })
}

#[test]
fn tui_click_on_a_running_background_agent_opens_its_transcript() {
    let home = tempfile::tempdir().expect("temporary ORCA_HOME");
    let cwd = tempfile::tempdir().expect("temporary workspace");
    std::fs::write(home.path().join("config.toml"), "mode = \"full-auto\"\n")
        .expect("configure full-auto mode");
    let release_marker = cwd.path().join("release-clicked-agent");
    let mut process = PtyProcess::spawn_with_prompt(
        home.path(),
        cwd.path(),
        &format!(
            "subagent async mock_stream_release_marker {}",
            release_marker.display()
        ),
    )
    .expect("spawn background-agent TUI in PTY");
    let mut output = Vec::new();
    accept_new_workspace(&mut process, &mut output);
    assert_screen_shows(
        &process,
        &mut output,
        "Agents 1 active",
        "parent did not expose the running background agent",
    );

    // The agent's row in the dock under the transcript; the transcript's
    // own echo of the prompt carries the "subagent" prefix.
    let screen = reconstruct_screen(&output);
    let row = screen
        .lines()
        .position(|line| line.contains("mock_stream_release_marker") && !line.contains("subagent"))
        .map(|index| index + 1)
        .unwrap_or_else(|| panic!("the dock does not list the agent; screen=\n{screen}"));
    process
        .write(format!("\x1b[<0;6;{row}M\x1b[<0;6;{row}m").as_bytes())
        .expect("click the running agent");
    // The parent turn keeps waiting on the agent, and the click is answered
    // anyway. The agent runs on a thread of this process, and its row names
    // that thread once the thread has started: a click after that takes the
    // view to the agent's live conversation. A click that lands first opens
    // the agent's panel, which says a checkpoint is still to come until the
    // row names the thread and then shows the agent's live activity.
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if screen_contains(&output, "Esc return")
            || (screen_contains(&output, "Agent Transcript")
                && screen_contains(&output, "Live activity"))
        {
            break;
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        assert!(
            !remaining.is_zero(),
            "clicking the running agent did not show its live work while the parent turn ran; \
             reconstructed screen=\n{}",
            reconstruct_screen(&output)
        );
        if let Some(chunk) = process.receive_output(remaining.min(Duration::from_millis(250))) {
            output.extend_from_slice(&chunk);
        }
    }

    std::fs::write(&release_marker, b"release").expect("release background agent");
    arm_idle_exit(&mut process, &mut output);
    let status = process.wait_for_exit(Duration::from_secs(5));
    process.close_io_and_join();
    assert_eq!(status.code(), Some(130), "TUI exited with {status}");
}

#[test]
fn tui_escape_cancels_a_running_subagent_and_keeps_the_parent_usable() {
    let home = tempfile::tempdir().expect("temporary ORCA_HOME");
    let cwd = tempfile::tempdir().expect("temporary workspace");
    std::fs::write(home.path().join("config.toml"), "mode = \"full-auto\"\n")
        .expect("configure full-auto mode");
    let mut process = PtyProcess::spawn_with_prompt(
        home.path(),
        cwd.path(),
        "subagent mock_stream_delay_ms 30000",
    )
    .expect("spawn foreground-subagent TUI in PTY");
    let mut output = Vec::new();
    accept_new_workspace(&mut process, &mut output);
    assert_screen_shows(
        &process,
        &mut output,
        "Agents 1 active",
        "TUI did not expose the running foreground child",
    );

    let cancel_start = output.len();
    process
        .write(&[0x1b])
        .expect("cancel running turn with Esc");
    std::thread::sleep(Duration::from_millis(750));
    process.drain_output(&mut output);
    assert!(
        process.try_wait().expect("poll TUI after Esc").is_none(),
        "Esc cancellation must not terminate the parent TUI"
    );
    assert!(
        output.len().saturating_sub(cancel_start) < 512 * 1024,
        "Esc cancellation produced an unbounded redraw loop"
    );
    assert!(
        !String::from_utf8_lossy(&output[cancel_start..]).contains("Mock slow stream completed."),
        "cancelled subagent emitted a post-terminal completion"
    );
    // Under load the cancel can take longer than the pause above; a follow-up
    // typed before it lands is queued, and an interrupt pauses the queue by
    // design. Type the follow-up once the parent is visibly idle again.
    let deadline = Instant::now() + Duration::from_secs(10);
    while screen_contains(&output, "Esc interrupt") {
        assert!(
            Instant::now() < deadline,
            "Esc did not return the parent to idle; reconstructed screen=\n{}",
            reconstruct_screen(&output)
        );
        if let Some(chunk) = process.receive_output(Duration::from_millis(250)) {
            output.extend_from_slice(&chunk);
        }
    }

    let follow_up_start = output.len();
    process
        .write(b"parent remains usable\r")
        .expect("submit follow-up after Esc");
    receive_until_after(
        &process,
        &mut output,
        ASSISTANT_SENTINEL,
        follow_up_start,
        Duration::from_secs(10),
        "parent TUI did not accept a new turn after subagent cancellation",
    );

    arm_idle_exit(&mut process, &mut output);
    let status = process.wait_for_exit(Duration::from_secs(5));
    process.close_io_and_join();
    assert_eq!(status.code(), Some(130), "TUI exited with {status}");
}

#[test]
fn tui_bracketed_image_path_paste_materializes_an_atomic_attachment() {
    let home = tempfile::tempdir().expect("temporary ORCA_HOME");
    let cwd = tempfile::tempdir().expect("temporary workspace");
    let image_path = cwd.path().join("pty pasted image.png");
    let png = base64::engine::general_purpose::STANDARD
        .decode("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=")
        .expect("decode PNG fixture");
    std::fs::write(&image_path, png).expect("write PNG fixture");
    let mut process = PtyProcess::spawn_with_model_and_prompt(
        home.path(),
        cwd.path(),
        orca_core::model::VISION_MODEL,
        "mock_stream_delay_ms 10000",
    )
    .expect("spawn vision TUI in PTY");
    let mut output = Vec::new();
    accept_new_workspace(&mut process, &mut output);
    receive_until(
        &process,
        &mut output,
        "Running 0s",
        Duration::from_secs(20),
        "TUI did not render the active turn before image paste",
    );

    process
        .write(format!("\x1b[200~{}\x1b[201~", image_path.display()).as_bytes())
        .expect("paste image path");
    receive_until(
        &process,
        &mut output,
        "[Image #1]",
        Duration::from_secs(10),
        "TUI did not materialize the pasted image attachment",
    );

    process.write(&[0x15]).expect("clear composer with Ctrl+U");
    cancel_running_turn_and_exit(&mut process, &mut output);
    let status = process.wait_for_exit(Duration::from_secs(5));
    process.close_io_and_join();
    assert_eq!(status.code(), Some(130), "TUI exited with {status}");
}

#[test]
fn tui_a_finished_agent_opens_its_conversation_now_and_after_a_resume() {
    let home = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    std::fs::write(home.path().join("config.toml"), "mode = \"full-auto\"\n").unwrap();
    let check_order = |frame: &str| {
        let launch = "Delegating to 1 agent";
        let end = "Agent completed: mock_usage";
        let reply = "Mock completed after tool execution.";
        for row in [launch, end, reply] {
            assert_eq!(frame.matches(row).count(), 1, "{frame}");
        }
        assert!(
            frame.find(launch) < frame.find(end) && frame.find(end) < frame.find(reply),
            "{frame}"
        );
    };
    for resumed in [false, true] {
        let mut output = Vec::new();
        let mut process = if resumed {
            let process =
                PtyProcess::spawn_resumed_without_prompt(home.path(), cwd.path(), "latest")
                    .unwrap();
            assert_screen_has_text(
                &process,
                &mut output,
                "Resumed saved conversation.",
                "main did not resume",
            );
            process
        } else {
            let mut process =
                PtyProcess::spawn_with_prompt(home.path(), cwd.path(), "subagent sync mock_usage")
                    .unwrap();
            accept_new_workspace(&mut process, &mut output);
            let frame = wait_for_screen(
                &process,
                &mut output,
                |frame| {
                    frame.contains("Agent completed:")
                        && frame.contains("Mock completed after tool execution.")
                        && !frame.contains("Esc interrupt")
                },
                "main did not finish the delegation",
            );
            check_order(&frame);
            process
        };
        process.write(b"/agents\r").unwrap();
        wait_for_screen(
            &process,
            &mut output,
            |frame| frame.contains("Tasks Workspace") && frame.contains("mock_usage"),
            "agent row not ready",
        );
        process.write(b"\r").unwrap();
        let frame = wait_for_screen(
            &process,
            &mut output,
            |frame| {
                frame.contains("This agent has finished. Its conversation is read-only.")
                    && frame.contains("Main is idle · Esc return")
            },
            "ended agent did not open",
        );
        if resumed {
            assert!(
                !frame.contains("You are a delegated child agent"),
                "{frame}"
            );
            assert_eq!(
                frame
                    .lines()
                    .filter_map(|line| line.trim_start().strip_prefix('›'))
                    .map(str::trim)
                    .find(|text| !text.is_empty()),
                Some("mock_usage"),
                "{frame}"
            );
        }
        assert!(
            frame.contains("Mock runtime completed with usage accounting."),
            "{frame}"
        );
        assert!(frame.contains("Main is idle · Esc return"), "{frame}");
        assert!(
            !frame.contains("Showing its last checkpoint") && !frame.contains("Esc interrupt"),
            "{frame}"
        );
        process.write(b"keep this draft\r").unwrap();
        let frame = wait_for_screen(
            &process,
            &mut output,
            |frame| {
                frame.contains(
                    "this agent has finished: return to the main conversation to send a message",
                )
            },
            "finished message not handed back",
        );
        assert!(frame.contains("keep this draft"), "{frame}");
        assert!(!frame.contains("Input was not accepted"), "{frame}");
        assert!(
            !frame.contains("Correct the input and submit it again."),
            "{frame}"
        );
        process.write(&[0x1b]).unwrap();
        let returned = wait_for_screen(
            &process,
            &mut output,
            |frame| {
                frame.contains("Delegating to 1 agent")
                    && !frame.contains("Its conversation is read-only.")
            },
            "Esc did not return to main",
        );
        process.write(&[0x15]).unwrap();
        arm_idle_exit(&mut process, &mut output);
        assert_eq!(
            process.wait_for_exit(Duration::from_secs(5)).code(),
            Some(130)
        );
        process.close_io_and_join();
        check_order(&returned);
    }
}

#[test]
fn tui_resume_shows_what_the_agents_did() {
    let home = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    std::fs::write(home.path().join("config.toml"), "mode = \"full-auto\"\n").unwrap();
    let prompt = "subagent batch async mock_stream_delay_ms 500";
    let mut process = PtyProcess::spawn_with_prompt(home.path(), cwd.path(), prompt).unwrap();
    let mut output = Vec::new();
    accept_new_workspace(&mut process, &mut output);
    let ended = "Agent completed: mock_stream_delay_ms 500";
    let deadline = Instant::now() + Duration::from_secs(15);
    while reconstruct_screen(&output).matches(ended).count() < 2 {
        assert!(Instant::now() < deadline, "{}", reconstruct_screen(&output));
        if let Some(chunk) = process.receive_output(Duration::from_millis(100)) {
            output.extend_from_slice(&chunk);
        }
    }
    arm_idle_exit(&mut process, &mut output);
    assert_eq!(
        process.wait_for_exit(Duration::from_secs(5)).code(),
        Some(130)
    );
    process.close_io_and_join();
    let mut resumed =
        PtyProcess::spawn_resumed_without_prompt(home.path(), cwd.path(), "latest").unwrap();
    let mut output = Vec::new();
    assert_screen_has_text(
        &resumed,
        &mut output,
        "Resumed saved conversation.",
        "main was not resumed",
    );
    let check_restored = |frame: String| {
        let (history, later) = frame
            .split_once("Resumed saved conversation.")
            .expect("resume label");
        for line in ["Delegating to 1 agent", ended] {
            assert_eq!(history.matches(line).count(), 2, "{frame}");
            assert!(!later.contains(line), "{frame}");
        }
    };
    check_restored(reconstruct_screen(&output));
    resumed.write(b"mock_history_echo\r").unwrap();
    assert_screen_has_text(
        &resumed,
        &mut output,
        "Mock history users:",
        "post-resume turn did not answer",
    );
    check_restored(reconstruct_screen(&output));
    arm_idle_exit(&mut resumed, &mut output);
    assert_eq!(
        resumed.wait_for_exit(Duration::from_secs(5)).code(),
        Some(130)
    );
    resumed.close_io_and_join();
}

#[test]
fn tui_restart_recovers_history_from_the_runtime_snapshot() {
    let home = tempfile::tempdir().expect("temporary ORCA_HOME");
    let cwd = tempfile::tempdir().expect("temporary workspace");
    let mut source = PtyProcess::spawn_with_prompt(home.path(), cwd.path(), "pty restart seed")
        .expect("spawn source TUI in PTY");
    let mut source_output = Vec::new();
    accept_new_workspace(&mut source, &mut source_output);
    receive_until(
        &source,
        &mut source_output,
        ASSISTANT_SENTINEL,
        Duration::from_secs(10),
        "source TUI did not complete",
    );
    arm_idle_exit(&mut source, &mut source_output);
    let status = source.wait_for_exit(Duration::from_secs(5));
    source.close_io_and_join();
    assert_eq!(status.code(), Some(130), "source TUI exited with {status}");

    let mut resumed =
        PtyProcess::spawn_resumed(home.path(), cwd.path(), "latest", "mock_history_echo")
            .expect("spawn resumed TUI in PTY");
    let mut resumed_output = Vec::new();
    receive_until(
        &resumed,
        &mut resumed_output,
        "Mock history users: pty restart seed | mock_history_echo",
        Duration::from_secs(10),
        "resumed TUI did not hydrate history from the typed snapshot",
    );
    arm_idle_exit(&mut resumed, &mut resumed_output);
    let status = resumed.wait_for_exit(Duration::from_secs(5));
    resumed.close_io_and_join();
    assert_eq!(status.code(), Some(130), "resumed TUI exited with {status}");
}

#[test]
fn tui_side_close_restores_running_main_and_stream_once() {
    let home = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let mut process =
        PtyProcess::spawn_with_prompt(home.path(), cwd.path(), "side close seed").unwrap();
    let mut output = Vec::new();
    accept_new_workspace(&mut process, &mut output);
    assert_screen_has_text(&process, &mut output, ASSISTANT_SENTINEL, "main seed");
    process.write(b"/side\r").unwrap();
    assert_screen_has_text(&process, &mut output, "Ctrl+/ back", "open side");
    process.write(b"\x1b[47;5u").unwrap();
    assert_screen_has_text(&process, &mut output, "Side · Ctrl+/", "back on main");
    let first = cwd.path().join("first");
    let second = cwd.path().join("second");
    std::fs::write(cwd.path().join("witness.txt"), "hello").unwrap();
    process
        .write(format!("mock_stream_release_marker {}\r", first.display()).as_bytes())
        .unwrap();
    assert_screen_has_text(
        &process,
        &mut output,
        "Esc interrupt",
        "first main turn running",
    );
    process.write(format!("mock_stream_tool_release_marker {}\r",serde_json::json!({"marker":second,"toolPrompt":"read witness.txt","retainText":true})).as_bytes()).unwrap();
    assert_screen_has_text(&process, &mut output, "Queued 1", "second turn queued");
    std::fs::write(first, "").unwrap();
    let prefix = "Mock slow tool stream started.";
    assert_screen_has_text(&process, &mut output, prefix, "queued turn streaming");
    process.write(b"\x1b[47;5u").unwrap();
    assert_screen_has_text(
        &process,
        &mut output,
        "Ctrl+/ back",
        "side visible while main runs",
    );
    let inherited = "Inherited conversation context.";
    let side = wait_for_screen(
        &process,
        &mut output,
        |screen| screen.contains(inherited) && screen.contains("Ctrl+/ back"),
        "side inherited history",
    );
    assert_eq!(side.matches(inherited).count(), 1);
    let assert_main = |frame: &str| {
        assert!(!frame.contains(inherited), "{frame}");
        let (_, after_prompt) = frame
            .rsplit_once("mock_stream_tool_release_marker")
            .expect("queued prompt visible");
        let (before_reply, _) = after_prompt.split_once(prefix).expect("reply after prompt");
        let (_, between) = before_reply.rsplit_once('}').expect("end of queued input");
        assert!(
            between.chars().all(|ch| ch.is_whitespace() || ch == '●'),
            "{frame}"
        );
        assert_eq!(frame.matches(prefix).count(), 1, "{frame}");
    };
    process.write(b"\x1b[47;5u").unwrap();
    let returned = wait_for_screen(
        &process,
        &mut output,
        |screen| {
            screen.contains("Side · Ctrl+/")
                && screen.contains(prefix)
                && screen.contains("Esc interrupt")
        },
        "toggle back to streaming main",
    );
    assert_main(&returned);
    process.write(b"\x1b[47;5u").unwrap();
    wait_for_screen(
        &process,
        &mut output,
        |screen| screen.contains("Ctrl+/ back") && screen.contains(inherited),
        "side restored before closing",
    );
    process.write(&[0x03]).unwrap();
    let frame = wait_for_screen(
        &process,
        &mut output,
        |screen| {
            screen.contains("Running ")
                && screen.contains("Esc interrupt")
                && !screen.contains("Ctrl+/ back")
        },
        "side close did not restore running main",
    );
    assert_main(&frame);
    std::fs::write(second, "").unwrap();
    assert_screen_has_text(
        &process,
        &mut output,
        "Mock completed after tool execution.",
        "main finished",
    );
    arm_idle_exit(&mut process, &mut output);
    let status = process.wait_for_exit(Duration::from_secs(5));
    process.close_io_and_join();
    assert_eq!(status.code(), Some(130));
}

#[test]
fn tui_side_conversation_is_separate_disposable_and_returns_to_parent() {
    let home = tempfile::tempdir().expect("temporary ORCA_HOME");
    let cwd = tempfile::tempdir().expect("temporary workspace");
    let mut process = PtyProcess::spawn_with_prompt(home.path(), cwd.path(), "main pty seed")
        .expect("spawn parent TUI in PTY");
    let mut output = Vec::new();
    accept_new_workspace(&mut process, &mut output);
    receive_until(
        &process,
        &mut output,
        ASSISTANT_SENTINEL,
        Duration::from_secs(10),
        "parent TUI did not complete before Side opened",
    );

    // The slash command opens the empty Side composer. The shortcut resolver is
    // covered separately; this synthetic PTY does not emulate Kitty negotiation.
    process
        .write(b"/side\r")
        .expect("open Side with slash command");
    receive_until(
        &process,
        &mut output,
        "Ctrl+/ back",
        Duration::from_secs(5),
        "TUI did not open Side",
    );
    assert_screen_has_text(
        &process,
        &mut output,
        "Inherited conversation context.",
        "Side lost its inherited history label",
    );
    process
        .write(b"mock_history_echo\r")
        .expect("submit Side question");
    receive_until(
        &process,
        &mut output,
        "Mock history users: main pty seed | mock_history_echo",
        Duration::from_secs(10),
        "Side did not inherit the parent cutover context",
    );

    // Toggling back must restore the parent projection. A parent history echo
    // must not contain the Side-only prompt.
    process
        .write(b"\x1b[47;5u")
        .expect("return to parent with Ctrl+/");
    let parent_toggle_start = output.len();
    receive_until_after(
        &process,
        &mut output,
        "Side · Ctrl+/",
        parent_toggle_start,
        Duration::from_secs(5),
        "TUI did not restore the parent while retaining Side",
    );
    let parent_echo_start = output.len();
    process
        .write(b"mock_history_echo\r")
        .expect("submit parent history check");
    receive_until_after(
        &process,
        &mut output,
        "Mock history users: main pty seed | mock_history_echo",
        parent_echo_start,
        Duration::from_secs(10),
        "parent did not resume after Side toggle",
    );
    assert!(
        !String::from_utf8_lossy(&output[parent_echo_start..])
            .contains("main pty seed | mock_history_echo | mock_history_echo"),
        "Side prompt leaked into the parent transcript"
    );

    // Return to Side and close it. Ctrl+C owns Side cleanup and must not
    // interrupt or close the parent.
    let side_toggle_start = output.len();
    process.write(b"\x1b[47;5u").expect("return to Side");
    receive_until_after(
        &process,
        &mut output,
        "Ctrl+/ back",
        side_toggle_start,
        Duration::from_secs(5),
        "TUI did not reactivate Side",
    );
    process.write(&[0x03]).expect("close Side with Ctrl+C");
    std::thread::sleep(Duration::from_millis(250));
    process.drain_output(&mut output);
    let parent_after_close_start = output.len();
    process
        .write(b"mock_history_echo\r")
        .expect("submit after closing Side");
    receive_until_after(
        &process,
        &mut output,
        "Mock history users: main pty seed | mock_history_echo | mock_history_echo",
        parent_after_close_start,
        Duration::from_secs(10),
        "closing Side did not restore the parent",
    );
    assert!(
        !String::from_utf8_lossy(&output[parent_after_close_start..])
            .contains("main pty seed | mock_history_echo | mock_history_echo | mock_history_echo"),
        "Side prompt leaked into the parent after close"
    );

    arm_idle_exit(&mut process, &mut output);
    let status = process.wait_for_exit(Duration::from_secs(5));
    process.close_io_and_join();
    assert_eq!(status.code(), Some(130), "TUI exited with {status}");

    let session_files = count_history_files(&home.path().join("sessions"));
    assert_eq!(session_files, 1, "Side must not create a durable session");
}

// Regression: switching panes must not blank the transcript. The existing
// coverage always submits a fresh prompt after each toggle, which forces a
// re-render and hides whether the toggle itself left the pane empty. This test
// toggles and then inspects the screen WITHOUT submitting anything.
#[test]
fn tui_side_toggle_keeps_transcripts_visible_without_resubmitting() {
    let home = tempfile::tempdir().expect("temporary ORCA_HOME");
    let cwd = tempfile::tempdir().expect("temporary workspace");
    let mut process = PtyProcess::spawn_with_prompt(home.path(), cwd.path(), "main pty seed")
        .expect("spawn parent TUI in PTY");
    let mut output = Vec::new();
    accept_new_workspace(&mut process, &mut output);
    receive_until(
        &process,
        &mut output,
        ASSISTANT_SENTINEL,
        Duration::from_secs(10),
        "parent TUI did not complete before Side opened",
    );

    // Open Side and echo the inherited history so the Side transcript carries a
    // marker distinct from the parent.
    process
        .write(b"/side\r")
        .expect("open Side with slash command");
    receive_until(
        &process,
        &mut output,
        "Ctrl+/ back",
        Duration::from_secs(5),
        "TUI did not open Side",
    );
    process
        .write(b"mock_history_echo\r")
        .expect("submit Side question");
    receive_until(
        &process,
        &mut output,
        "Mock history users: main pty seed | mock_history_echo",
        Duration::from_secs(10),
        "Side did not inherit the parent cutover context",
    );

    // Toggle back to the parent. Do NOT submit anything. The parent transcript
    // (its seed prompt) must remain on the reconstructed screen after the switch.
    process
        .write(b"\x1b[47;5u")
        .expect("return to parent with Ctrl+/");
    // The mode chip shows only on the parent's status line.
    assert_screen_shows(
        &process,
        &mut output,
        "⇧Tab full-auto Side · Ctrl+/",
        "TUI did not restore the parent status line",
    );
    assert_screen_shows(
        &process,
        &mut output,
        "›  main pty seed",
        "parent transcript went blank after toggling back without resubmitting",
    );

    // Toggle to Side again. Its inherited echo must remain on the reconstructed
    // screen after the switch, again without submitting.
    process.write(b"\x1b[47;5u").expect("return to Side");
    assert_screen_shows(
        &process,
        &mut output,
        "Ctrl+/ back",
        "TUI did not reactivate the Side status line",
    );
    assert_screen_shows(
        &process,
        &mut output,
        "Mock history users: main pty seed | mock_history_echo",
        "side transcript went blank after toggling back without resubmitting",
    );

    process.write(&[0x03]).expect("close Side with Ctrl+C");
    arm_idle_exit(&mut process, &mut output);
    let status = process.wait_for_exit(Duration::from_secs(5));
    process.close_io_and_join();
    assert_eq!(status.code(), Some(130), "TUI exited with {status}");
}

// Reconstructs the on-screen terminal grid from the full PTY byte stream and
// asserts `expected` is visible. Incremental renderers only emit cells that
// change between frames, so a switch that leaves the top rows untouched will
// not re-print them — checking only the post-switch delta would miss content
// that is genuinely on screen. Rebuilding the grid reflects what the user sees.
#[test]
fn tui_recap_keeps_its_strip_and_collapses_in_the_conversation() {
    let (mut process, mut output, _home, _cwd) = surface_terminal(Some("recap pty seed"));
    process.write(b"/recap\r").unwrap();
    wait_for_screen(
        &process,
        &mut output,
        |screen| screen.contains("ℹ Recap") && screen.contains("↳ Recap"),
        "recap transcript and activity strip",
    );
    process.write(&[15]).unwrap();
    assert_screen_shows(
        &process,
        &mut output,
        "click or ctrl+o to expand",
        "collapsed recap transcript",
    );
    let screen = reconstruct_screen(&output);
    assert!(
        screen.contains("↳ Recap") && !screen.contains("╭ Recap"),
        "{screen}"
    );
}

#[test]
fn a_prompt_given_on_the_command_line_waits_for_the_workspace_review() {
    let home = tempfile::tempdir().expect("temporary ORCA_HOME");
    let cwd = tempfile::tempdir().expect("temporary workspace");
    let mut process = PtyProcess::spawn(home.path(), cwd.path()).expect("spawn TUI in PTY");

    let mut output = Vec::new();
    receive_until(
        &process,
        &mut output,
        "review this workspace security boundary",
        Duration::from_secs(20),
        "a prompt on the command line skipped the review of a new workspace",
    );
    // A prompt sent at launch would have been answered by now.
    let deadline = Instant::now() + Duration::from_millis(500);
    while Instant::now() < deadline {
        process.drain_output(&mut output);
        assert!(
            !contains_rendered_text(&output, ASSISTANT_SENTINEL),
            "the prompt ran before the workspace was accepted"
        );
        std::thread::sleep(Duration::from_millis(25));
    }

    process.write(b"\r").expect("trust the workspace");
    receive_until(
        &process,
        &mut output,
        ASSISTANT_SENTINEL,
        Duration::from_secs(10),
        "the prompt did not run once the workspace was accepted",
    );
    arm_idle_exit(&mut process, &mut output);
    let status = process.wait_for_exit(Duration::from_secs(5));
    process.close_io_and_join();
    assert_eq!(status.code(), Some(130), "TUI exited with {status}");
}

#[test]
fn leaving_the_workspace_review_never_runs_the_command_line_prompt() {
    let home = tempfile::tempdir().expect("temporary ORCA_HOME");
    let cwd = tempfile::tempdir().expect("temporary workspace");
    let mut process = PtyProcess::spawn(home.path(), cwd.path()).expect("spawn TUI in PTY");

    let mut output = Vec::new();
    receive_until(
        &process,
        &mut output,
        "review this workspace security boundary",
        Duration::from_secs(20),
        "a prompt on the command line skipped the review of a new workspace",
    );
    process.write(b"e").expect("leave the review");
    let status = process.wait_for_exit(Duration::from_secs(5));
    process.close_io_and_join();
    process.drain_output(&mut output);

    assert_eq!(status.code(), Some(0), "TUI exited with {status}");
    assert!(
        !contains_rendered_text(&output, ASSISTANT_SENTINEL),
        "the prompt ran although the user left the review"
    );
}

#[test]
fn a_conversation_resumed_on_the_command_line_waits_for_the_workspace_review() {
    let home = tempfile::tempdir().expect("temporary ORCA_HOME");
    let _recorded_in = record_a_conversation(home.path(), "pty resume seed");
    let cwd = tempfile::tempdir().expect("temporary workspace");
    let mut process =
        PtyProcess::spawn_resumed(home.path(), cwd.path(), "latest", "mock_history_echo")
            .expect("spawn resumed TUI in PTY");

    let mut output = Vec::new();
    receive_until(
        &process,
        &mut output,
        "review this workspace security boundary",
        Duration::from_secs(20),
        "resuming a conversation skipped the review of a new workspace",
    );
    // A conversation resumed at launch would have loaded by now.
    let deadline = Instant::now() + Duration::from_millis(500);
    while Instant::now() < deadline {
        process.drain_output(&mut output);
        assert!(
            !contains_rendered_text(&output, "Resumed saved conversation"),
            "the conversation was resumed before the workspace was accepted"
        );
        std::thread::sleep(Duration::from_millis(25));
    }

    process.write(b"\r").expect("trust the workspace");
    receive_until(
        &process,
        &mut output,
        "Mock history users: pty resume seed | mock_history_echo",
        Duration::from_secs(10),
        "the resumed conversation did not get the prompt once the workspace was accepted",
    );
    arm_idle_exit(&mut process, &mut output);
    let status = process.wait_for_exit(Duration::from_secs(5));
    process.close_io_and_join();
    assert_eq!(status.code(), Some(130), "TUI exited with {status}");
}

#[test]
fn leaving_the_workspace_review_never_resumes_the_conversation() {
    let home = tempfile::tempdir().expect("temporary ORCA_HOME");
    let _recorded_in = record_a_conversation(home.path(), "pty resume seed");
    let fixture = tempfile::tempdir().expect("MCP fixture directory");
    let server = SlowMcpServer::configure(home.path(), fixture.path());
    let cwd = tempfile::tempdir().expect("temporary workspace");
    let mut process =
        PtyProcess::spawn_resumed(home.path(), cwd.path(), "latest", "mock_history_echo")
            .expect("spawn resumed TUI in PTY");

    let mut output = Vec::new();
    receive_until(
        &process,
        &mut output,
        "review this workspace security boundary",
        Duration::from_secs(20),
        "resuming a conversation skipped the review of a new workspace",
    );
    // The resumed conversation would have started its MCP server by now.
    let deadline = Instant::now() + Duration::from_millis(500);
    while Instant::now() < deadline {
        assert_eq!(
            server.started(),
            Vec::<String>::new(),
            "an MCP server started before the workspace was accepted"
        );
        std::thread::sleep(Duration::from_millis(25));
    }
    process.write(b"e").expect("leave the review");
    let status = process.wait_for_exit(Duration::from_secs(5));
    process.close_io_and_join();
    process.drain_output(&mut output);

    assert_eq!(status.code(), Some(0), "TUI exited with {status}");
    assert!(
        !contains_rendered_text(&output, "Mock history users"),
        "the prompt ran although the user left the review"
    );
    assert_eq!(
        server.started(),
        Vec::<String>::new(),
        "choosing Exit started an MCP server"
    );
}

#[test]
fn a_conversation_that_cannot_be_resumed_leaves_the_prompt_to_a_new_one() {
    let home = tempfile::tempdir().expect("temporary ORCA_HOME");
    let cwd = tempfile::tempdir().expect("temporary workspace");
    let mut process = PtyProcess::spawn_resumed(
        home.path(),
        cwd.path(),
        "00000000-0000-4000-8000-000000000000",
        "mock_history_echo",
    )
    .expect("spawn resumed TUI in PTY");

    let mut output = Vec::new();
    accept_new_workspace(&mut process, &mut output);
    receive_until(
        &process,
        &mut output,
        "Mock history users: mock_history_echo",
        Duration::from_secs(10),
        "the prompt did not go to a new conversation when the named one could not be resumed",
    );
    arm_idle_exit(&mut process, &mut output);
    let status = process.wait_for_exit(Duration::from_secs(5));
    process.close_io_and_join();
    assert_eq!(status.code(), Some(130), "TUI exited with {status}");
}

#[test]
fn a_message_typed_before_the_resumed_history_loads_runs_after_the_prompt() {
    let home = tempfile::tempdir().expect("temporary ORCA_HOME");
    let _recorded_in = record_a_conversation(home.path(), "pty resume seed");
    let cwd = tempfile::tempdir().expect("temporary workspace");
    let mut process =
        PtyProcess::spawn_resumed(home.path(), cwd.path(), "latest", "mock_history_echo")
            .expect("spawn resumed TUI in PTY");

    let mut output = Vec::new();
    receive_until(
        &process,
        &mut output,
        "review this workspace security boundary",
        Duration::from_secs(20),
        "resuming a conversation skipped the review of a new workspace",
    );
    // Accepting the workspace starts the resume, and the message is typed
    // with it, before the history can have loaded.
    process
        .write(b"\rheld message\r")
        .expect("accept the workspace and send a message");

    receive_until(
        &process,
        &mut output,
        "Mock history users: pty resume seed | mock_history_echo",
        Duration::from_secs(10),
        "the prompt did not run right after the resumed conversation",
    );
    // Both turns are over once the sentinel is on screen a second time (the
    // seed's answer is in the history), and the message is settled once its
    // line in the conversation is the only place that shows it: while its turn
    // runs, the queue strip shows it too.
    let deadline = Instant::now() + Duration::from_secs(10);
    let screen = loop {
        let screen = reconstruct_screen(&output);
        if screen.matches(ASSISTANT_SENTINEL).count() >= 2
            && screen.matches("held message").count() == 1
            && user_lines_showing(&screen, "held message") == 1
        {
            break screen;
        }
        assert!(
            Instant::now() < deadline,
            "the held message is not on screen once, after the answer to the prompt; reconstructed screen=\n{screen}"
        );
        if let Some(chunk) = process.receive_output(Duration::from_millis(250)) {
            output.extend_from_slice(&chunk);
        }
    };

    assert!(
        !screen.contains("pty resume seed | held message"),
        "the held message ran before the prompt; reconstructed screen=\n{screen}"
    );
    // It reads after the answer to the prompt, as a message sent during that
    // turn does, not above it.
    let answer = screen
        .find("Mock history users: pty resume seed | mock_history_echo")
        .expect("the answer to the prompt");
    let held = screen.find("held message").expect("the held message");
    assert!(
        answer < held,
        "the held message is above the answer to the prompt; reconstructed screen=\n{screen}"
    );

    arm_idle_exit(&mut process, &mut output);
    let status = process.wait_for_exit(Duration::from_secs(5));
    process.close_io_and_join();
    assert_eq!(status.code(), Some(130), "TUI exited with {status}");
}

#[test]
fn messages_typed_before_the_resumed_history_loads_run_in_the_order_they_were_typed() {
    let home = tempfile::tempdir().expect("temporary ORCA_HOME");
    let _recorded_in = record_a_conversation(home.path(), "pty resume seed");
    let cwd = tempfile::tempdir().expect("temporary workspace");
    let mut process =
        PtyProcess::spawn_resumed(home.path(), cwd.path(), "latest", "mock_history_echo")
            .expect("spawn resumed TUI in PTY");

    let mut output = Vec::new();
    receive_until(
        &process,
        &mut output,
        "review this workspace security boundary",
        Duration::from_secs(20),
        "resuming a conversation skipped the review of a new workspace",
    );
    // The second message asks the mock for the user messages it was given,
    // which is how the order they ran in shows.
    process
        .write(b"\rfirst held\rmock_history_echo\r")
        .expect("accept the workspace and send two messages");

    // The prompt on the command line comes first, as it asks the same; the
    // answer to the last message lists all of them.
    assert_screen_has_text(
        &process,
        &mut output,
        "Mock history users: pty resume seed | mock_history_echo | first held | mock_history_echo",
        "the messages did not run in the order they were typed, after the prompt",
    );
    arm_idle_exit(&mut process, &mut output);
    let status = process.wait_for_exit(Duration::from_secs(5));
    process.close_io_and_join();
    assert_eq!(status.code(), Some(130), "TUI exited with {status}");
}

#[test]
fn a_message_typed_before_a_resume_that_fails_follows_the_prompt_in_the_new_conversation() {
    let home = tempfile::tempdir().expect("temporary ORCA_HOME");
    let cwd = tempfile::tempdir().expect("temporary workspace");
    let mut process = PtyProcess::spawn_resumed(
        home.path(),
        cwd.path(),
        "00000000-0000-4000-8000-000000000000",
        "first prompt",
    )
    .expect("spawn resumed TUI in PTY");

    let mut output = Vec::new();
    receive_until(
        &process,
        &mut output,
        "review this workspace security boundary",
        Duration::from_secs(20),
        "resuming a conversation skipped the review of a new workspace",
    );
    // The message asks the mock for the user messages it was given, which is
    // how the order they ran in shows.
    process
        .write(b"\rmock_history_echo\r")
        .expect("accept the workspace and send a message");

    assert_screen_has_text(
        &process,
        &mut output,
        "Mock history users: first prompt | mock_history_echo",
        "the message did not follow the prompt in the new conversation",
    );
    arm_idle_exit(&mut process, &mut output);
    let status = process.wait_for_exit(Duration::from_secs(5));
    process.close_io_and_join();
    assert_eq!(status.code(), Some(130), "TUI exited with {status}");
}

#[test]
fn a_message_held_for_the_resumed_history_stays_in_view_and_in_order_while_the_prompt_runs() {
    const SLOW_PROMPT: &str = "mock_stream_delay_ms 3000";
    let home = tempfile::tempdir().expect("temporary ORCA_HOME");
    let _recorded_in = record_a_conversation(home.path(), "pty resume seed");
    let cwd = tempfile::tempdir().expect("temporary workspace");
    let mut process = PtyProcess::spawn_resumed(home.path(), cwd.path(), "latest", SLOW_PROMPT)
        .expect("spawn resumed TUI in PTY");

    let mut output = Vec::new();
    receive_until(
        &process,
        &mut output,
        "review this workspace security boundary",
        Duration::from_secs(20),
        "resuming a conversation skipped the review of a new workspace",
    );
    // `A` is typed before the history can have loaded.
    process
        .write(b"\rA held\r")
        .expect("accept the workspace and send a message");

    // The prompt's turn runs for three seconds, from its line on screen to the
    // end of its text. `A` has to be listed in the runtime's queue all the
    // while it runs, not once it has ended: it waits for that turn, in view.
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let screen = reconstruct_screen(&output);
        let ended = screen.contains("Mock slow stream completed.");
        if screen.contains("mock_stream_delay_ms 3000")
            && !ended
            && screen.contains("Queued 1")
            && screen.contains("A held")
        {
            assert_eq!(
                screen.matches("A held").count(),
                1,
                "A is on screen once; reconstructed screen=\n{screen}"
            );
            break;
        }
        assert!(
            !ended,
            "A was not queued while the prompt's turn ran; reconstructed screen=\n{screen}"
        );
        assert!(
            Instant::now() < deadline,
            "the prompt's turn did not start; reconstructed screen=\n{screen}"
        );
        if let Some(chunk) = process.receive_output(Duration::from_millis(50)) {
            output.extend_from_slice(&chunk);
        }
    }

    // `B` is typed during that turn, and a last message asks the mock for the
    // user messages it was given, which is how the order they ran in shows.
    process
        .write(b"B typed\r")
        .expect("send a message during the prompt's turn");
    process
        .write(b"mock_history_echo\r")
        .expect("send the echo during the prompt's turn");

    assert_screen_has_text(
        &process,
        &mut output,
        "Mock history users: pty resume seed | mock_stream_delay_ms 3000 | A held | B typed | mock_history_echo",
        "the messages did not run in the order they were typed, after the prompt",
    );
    arm_idle_exit(&mut process, &mut output);
    let status = process.wait_for_exit(Duration::from_secs(5));
    process.close_io_and_join();
    assert_eq!(status.code(), Some(130), "TUI exited with {status}");
}

#[test]
fn messages_held_behind_a_command_typed_before_the_history_still_follow_the_prompt() {
    const SLOW_PROMPT: &str = "mock_stream_delay_ms 1500";
    let home = tempfile::tempdir().expect("temporary ORCA_HOME");
    let _recorded_in = record_a_conversation(home.path(), "pty resume seed");
    let cwd = tempfile::tempdir().expect("temporary workspace");
    let mut process = PtyProcess::spawn_resumed(home.path(), cwd.path(), "latest", SLOW_PROMPT)
        .expect("spawn resumed TUI in PTY");

    let mut output = Vec::new();
    receive_until(
        &process,
        &mut output,
        "review this workspace security boundary",
        Duration::from_secs(20),
        "resuming a conversation skipped the review of a new workspace",
    );
    // `/compact` is typed before the history can have loaded: it is ahead of
    // the prompt in the controller's line, and the two messages after it.
    process
        .write(b"\r/compact\rA held\rmock_history_echo\r")
        .expect("accept the workspace and type a command and two messages");

    // The mock lists the user messages it was given: the prompt comes
    // before the messages typed before it started.
    assert_screen_has_text(
        &process,
        &mut output,
        "Mock history users: pty resume seed | mock_stream_delay_ms 1500 | A held | mock_history_echo",
        "the messages did not run after the prompt",
    );
    // The command did run, ahead of the prompt: this is not the prompt
    // running alone.
    assert_screen_shows(
        &process,
        &mut output,
        "Compacted conversation context manually",
        "the command typed before the history did not run",
    );
    arm_idle_exit(&mut process, &mut output);
    let status = process.wait_for_exit(Duration::from_secs(5));
    process.close_io_and_join();
    assert_eq!(status.code(), Some(130), "TUI exited with {status}");
}

#[test]
fn a_message_typed_before_a_conversation_that_cannot_be_resumed_is_not_held_for_good() {
    let home = tempfile::tempdir().expect("temporary ORCA_HOME");
    let cwd = tempfile::tempdir().expect("temporary workspace");
    // No prompt is given: the empty history that the failed resume sends is
    // all that tells the TUI that the message it holds may go.
    let mut process = PtyProcess::spawn_resumed_without_prompt(
        home.path(),
        cwd.path(),
        "00000000-0000-4000-8000-000000000000",
    )
    .expect("spawn resumed TUI in PTY");

    let mut output = Vec::new();
    receive_until(
        &process,
        &mut output,
        "review this workspace security boundary",
        Duration::from_secs(20),
        "resuming a conversation skipped the review of a new workspace",
    );
    process
        .write(b"\rmock_history_echo\r")
        .expect("accept the workspace and send a message");

    receive_until(
        &process,
        &mut output,
        "Mock history users: mock_history_echo",
        Duration::from_secs(10),
        "the message went to no conversation when the named one could not be resumed",
    );
    arm_idle_exit(&mut process, &mut output);
    let status = process.wait_for_exit(Duration::from_secs(5));
    process.close_io_and_join();
    assert_eq!(status.code(), Some(130), "TUI exited with {status}");
}

/// Records a conversation of one message, `prompt`, from a workspace of its
/// own that the run accepts first, and returns that workspace.
fn record_a_conversation(home: &std::path::Path, prompt: &str) -> tempfile::TempDir {
    let cwd = tempfile::tempdir().expect("temporary workspace");
    let mut process =
        PtyProcess::spawn_with_prompt(home, cwd.path(), prompt).expect("spawn TUI in PTY");
    let mut output = Vec::new();
    accept_new_workspace(&mut process, &mut output);
    receive_until(
        &process,
        &mut output,
        ASSISTANT_SENTINEL,
        Duration::from_secs(10),
        "the conversation to resume did not complete",
    );
    arm_idle_exit(&mut process, &mut output);
    let status = process.wait_for_exit(Duration::from_secs(5));
    process.close_io_and_join();
    assert_eq!(status.code(), Some(130), "TUI exited with {status}");
    cwd
}

#[test]
fn tui_quit_stops_an_mcp_server_that_is_still_starting() {
    let home = tempfile::tempdir().expect("temporary ORCA_HOME");
    let cwd = tempfile::tempdir().expect("temporary workspace");
    let fixture = tempfile::tempdir().expect("MCP fixture directory");
    let server = SlowMcpServer::configure(home.path(), fixture.path());
    let mut process =
        PtyProcess::spawn_without_prompt(home.path(), cwd.path()).expect("spawn TUI in PTY");

    let mut output = Vec::new();
    accept_new_workspace(&mut process, &mut output);
    let pid = server.wait_for_start();

    arm_idle_exit(&mut process, &mut output);
    let status = process.wait_for_exit(Duration::from_secs(5));
    process.close_io_and_join();
    assert_eq!(status.code(), Some(130), "TUI exited with {status}");
    assert_server_stops(&pid);
}

#[test]
fn tui_exit_from_first_run_setup_starts_no_mcp_server() {
    let home = tempfile::tempdir().expect("temporary ORCA_HOME");
    let cwd = tempfile::tempdir().expect("temporary workspace");
    let fixture = tempfile::tempdir().expect("MCP fixture directory");
    let server = SlowMcpServer::configure(home.path(), fixture.path());
    let mut process =
        PtyProcess::spawn_without_prompt(home.path(), cwd.path()).expect("spawn TUI in PTY");

    let mut output = Vec::new();
    receive_until(
        &process,
        &mut output,
        "review this workspace security boundary",
        Duration::from_secs(20),
        "TUI did not ask to review the new workspace",
    );
    // A server started with the TUI would have started by now.
    let deadline = Instant::now() + Duration::from_millis(500);
    while Instant::now() < deadline {
        assert_eq!(
            server.started(),
            Vec::<String>::new(),
            "an MCP server started before the workspace was accepted"
        );
        std::thread::sleep(Duration::from_millis(25));
    }
    process.write(b"e").expect("choose Exit");
    let status = process.wait_for_exit(Duration::from_secs(5));
    process.close_io_and_join();

    assert_eq!(status.code(), Some(0), "TUI exited with {status}");
    assert_eq!(
        server.started(),
        Vec::<String>::new(),
        "choosing Exit started an MCP server"
    );
}

/// Under a job-control shell SIGTSTP stops the TUI as it does any job: the
/// shell gets the terminal back, and `fg` brings the TUI back where it was.
/// The stop the TUI sent its process group was caught by the SIGTSTP
/// listener its terminal session installs, so it put the terminal back,
/// never stopped, and spun on its own SIGTSTPs.
#[test]
fn sigtstp_stops_the_tui_under_a_job_control_shell_and_fg_brings_it_back() {
    let home = tempfile::tempdir().expect("temporary ORCA_HOME");
    let cwd = tempfile::tempdir().expect("temporary workspace");
    let pid_file = cwd.path().join("orca.pid");
    let (mut process, mut output) = job_control_shell(home.path());
    process
        .write(
            format!(
                "sh -c 'printf %s \"$$\" > {}; exec {} --provider mock --cwd {}'\r",
                pid_file.display(),
                env!("CARGO_BIN_EXE_orca"),
                cwd.path().display()
            )
            .as_bytes(),
        )
        .expect("run orca as a job");
    accept_new_workspace(&mut process, &mut output);
    let deadline = Instant::now() + Duration::from_secs(10);
    let pid = loop {
        if let Some(pid) = std::fs::read_to_string(&pid_file)
            .ok()
            .and_then(|pid| pid.parse::<libc::pid_t>().ok())
        {
            break pid;
        }
        assert!(Instant::now() < deadline, "orca never wrote its pid");
        std::thread::sleep(Duration::from_millis(20));
    };
    let _orca = KillOnDrop(pid);
    receive_until(
        &process,
        &mut output,
        "Message Orca",
        Duration::from_secs(10),
        "the TUI did not open its composer",
    );

    process.drain_output(&mut output);
    let stopped_at = output.len();
    assert_eq!(unsafe { libc::kill(pid, libc::SIGTSTP) }, 0, "send SIGTSTP");
    wait_for_process_state(pid, |state| state.contains('T'), "stopped");
    receive_until(
        &process,
        &mut output,
        "Stopped",
        Duration::from_secs(10),
        "bash did not report the job stopped",
    );
    assert!(contains_rendered_text(&output[stopped_at..], "Stopped"));

    // Marked before `fg`: the TUI may redraw before the test sees it run.
    process.drain_output(&mut output);
    let continued_at = output.len();
    process.write(b"fg\r").expect("bring orca back");
    wait_for_process_state(pid, |state| !state.contains('T'), "continued");
    let deadline = Instant::now() + Duration::from_secs(10);
    while !contains_rendered_text(&output[continued_at..], "Message Orca") {
        assert!(
            Instant::now() < deadline,
            "the TUI did not come back; output={}",
            String::from_utf8_lossy(&output[continued_at..])
        );
        if let Some(chunk) = process.receive_output(Duration::from_millis(250)) {
            output.extend_from_slice(&chunk);
        }
    }

    process.write(&[0x03]).expect("arm the idle exit");
    receive_until(
        &process,
        &mut output,
        "Press Ctrl+C again to quit.",
        Duration::from_secs(10),
        "the TUI did not arm its idle exit",
    );
    process.write(&[0x03]).expect("quit the TUI");
    wait_for_process_state(pid, str::is_empty, "gone");
    process.write(b"exit\r").expect("leave bash");
    process.wait_for_exit(Duration::from_secs(10));
}

fn job_control_shell(home: &std::path::Path) -> (PtyProcess, Vec<u8>) {
    use std::os::unix::process::CommandExt;

    let mut bash = Command::new("bash");
    bash.args(["--norc", "--noprofile", "-i"])
        .env("PS1", "SHELL> ");
    // A session of its own, with the PTY as its terminal, as a terminal
    // window gives its shell: bash then runs each command as a job.
    unsafe {
        bash.pre_exec(|| {
            if libc::setsid() == -1 || libc::ioctl(0, libc::TIOCSCTTY as _, 0) == -1 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let process = PtyProcess::spawn_command(bash, home).expect("spawn bash in PTY");
    let mut output = Vec::new();
    receive_until(
        &process,
        &mut output,
        "SHELL>",
        Duration::from_secs(10),
        "bash did not prompt",
    );
    (process, output)
}

/// SIGKILLs a process a test started indirectly, should it still run when
/// the test ends.
struct KillOnDrop(libc::pid_t);

impl Drop for KillOnDrop {
    fn drop(&mut self) {
        unsafe { libc::kill(self.0, libc::SIGKILL) };
    }
}

/// Waits up to ten seconds for `pid`'s state, as `ps -o stat=` gives it
/// (empty once it is gone), to satisfy `expected`.
fn wait_for_process_state(pid: libc::pid_t, expected: impl Fn(&str) -> bool, what: &str) {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let state = Command::new("ps")
            .args(["-o", "stat=", "-p", &pid.to_string()])
            .output()
            .map(|output| String::from_utf8_lossy(&output.stdout).trim().to_string())
            .unwrap_or_default();
        if expected(&state) {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "orca was not {what} within 10s; its state is {state:?}"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn tui_sigterm_quits_like_exit_and_stops_mcp_servers() {
    let home = tempfile::tempdir().expect("temporary ORCA_HOME");
    let cwd = tempfile::tempdir().expect("temporary workspace");
    let fixture = tempfile::tempdir().expect("MCP fixture directory");
    let server = SlowMcpServer::configure(home.path(), fixture.path());
    let mut process =
        PtyProcess::spawn_without_prompt(home.path(), cwd.path()).expect("spawn TUI in PTY");

    let mut output = Vec::new();
    accept_new_workspace(&mut process, &mut output);
    let pid = server.wait_for_start();

    process.drain_output(&mut output);
    let signalled_at = output.len();
    process.signal(libc::SIGTERM);
    let status = process.wait_for_exit(Duration::from_secs(5));
    process.close_io_and_join();
    process.drain_output(&mut output);

    assert_eq!(status.code(), Some(143), "TUI exited with {status}");
    assert_server_stops(&pid);
    assert_restores_the_terminal(&output[signalled_at..]);
}

#[test]
fn tui_sighup_with_the_terminal_gone_still_stops_mcp_servers() {
    let home = tempfile::tempdir().expect("temporary ORCA_HOME");
    let cwd = tempfile::tempdir().expect("temporary workspace");
    let fixture = tempfile::tempdir().expect("MCP fixture directory");
    let server = SlowMcpServer::configure(home.path(), fixture.path());
    let mut process =
        PtyProcess::spawn_without_prompt(home.path(), cwd.path()).expect("spawn TUI in PTY");

    let mut output = Vec::new();
    accept_new_workspace(&mut process, &mut output);
    let pid = server.wait_for_start();

    // The terminal goes first, as when its window closes: the TUI's reads
    // end and its writes fail before the hangup arrives.
    process.hang_up();
    process.signal(libc::SIGHUP);
    let status = process.wait_for_exit(Duration::from_secs(5));

    assert_eq!(status.code(), Some(129), "TUI exited with {status}");
    assert_server_stops(&pid);
}

/// A signal sent to a process group can reach the TUI twice, a millisecond
/// or so apart: a wrapper script such as the npm launcher, in the same group,
/// passes on what it got, and a shell passes on its terminal's SIGHUP. The
/// copy is the same signal, and must not cut the quit short.
#[test]
fn tui_sigterm_delivered_twice_still_stops_mcp_servers() {
    let home = tempfile::tempdir().expect("temporary ORCA_HOME");
    let cwd = tempfile::tempdir().expect("temporary workspace");
    let fixture = tempfile::tempdir().expect("MCP fixture directory");
    let server = SlowMcpServer::configure(home.path(), fixture.path());
    let mut process =
        PtyProcess::spawn_without_prompt(home.path(), cwd.path()).expect("spawn TUI in PTY");

    let mut output = Vec::new();
    accept_new_workspace(&mut process, &mut output);
    let pid = server.wait_for_start();

    process.drain_output(&mut output);
    let signalled_at = output.len();
    process.signal(libc::SIGTERM);
    std::thread::sleep(Duration::from_millis(1));
    process.signal(libc::SIGTERM);
    let status = process.wait_for_exit(Duration::from_secs(5));
    process.close_io_and_join();
    process.drain_output(&mut output);

    assert_eq!(status.code(), Some(143), "TUI exited with {status}");
    assert!(
        !contains_rendered_text(&output[signalled_at..], "received a second"),
        "the copy cut the quit short; output={}",
        String::from_utf8_lossy(&output[signalled_at..])
    );
    assert_server_stops(&pid);
}

/// The same with the terminal gone, as when a window closes and the shell
/// passes its SIGHUP on.
#[test]
fn tui_sighup_delivered_twice_with_the_terminal_gone_still_stops_mcp_servers() {
    let home = tempfile::tempdir().expect("temporary ORCA_HOME");
    let cwd = tempfile::tempdir().expect("temporary workspace");
    let fixture = tempfile::tempdir().expect("MCP fixture directory");
    let server = SlowMcpServer::configure(home.path(), fixture.path());
    let mut process =
        PtyProcess::spawn_without_prompt(home.path(), cwd.path()).expect("spawn TUI in PTY");

    let mut output = Vec::new();
    accept_new_workspace(&mut process, &mut output);
    let pid = server.wait_for_start();

    process.hang_up();
    process.signal(libc::SIGHUP);
    std::thread::sleep(Duration::from_millis(1));
    process.signal(libc::SIGHUP);
    let status = process.wait_for_exit(Duration::from_secs(5));

    assert_eq!(status.code(), Some(129), "TUI exited with {status}");
    assert_server_stops(&pid);
}

/// A terminal can hang up with no SIGHUP to say so (it is not the TUI's
/// controlling terminal, as here), and when one comes, the TUI may see its
/// input end first. Either way it quits as on SIGHUP.
#[test]
fn tui_whose_terminal_hangs_up_quits_as_on_sighup() {
    let home = tempfile::tempdir().expect("temporary ORCA_HOME");
    let cwd = tempfile::tempdir().expect("temporary workspace");
    let fixture = tempfile::tempdir().expect("MCP fixture directory");
    let server = SlowMcpServer::configure(home.path(), fixture.path());
    let mut process =
        PtyProcess::spawn_without_prompt(home.path(), cwd.path()).expect("spawn TUI in PTY");

    let mut output = Vec::new();
    accept_new_workspace(&mut process, &mut output);
    let pid = server.wait_for_start();

    process.hang_up();
    let status = process.wait_for_exit(Duration::from_secs(5));

    assert_eq!(status.code(), Some(129), "TUI exited with {status}");
    assert_server_stops(&pid);
}

#[test]
fn tui_sigterm_during_a_turn_interrupts_it() {
    let home = tempfile::tempdir().expect("temporary ORCA_HOME");
    let cwd = tempfile::tempdir().expect("temporary workspace");
    let mut process =
        PtyProcess::spawn_with_prompt(home.path(), cwd.path(), "mock_stream_delay_ms 10000")
            .expect("spawn TUI in PTY");

    let mut output = Vec::new();
    accept_new_workspace(&mut process, &mut output);
    receive_until(
        &process,
        &mut output,
        "Running 0s",
        Duration::from_secs(20),
        "TUI did not render the active turn before the signal",
    );
    // The screen says so as soon as the message is sent: wait for the
    // runtime to run the turn too.
    let turn = wait_for_a_turn_record(home.path(), "\"type\":\"turn_started\"");
    process.drain_output(&mut output);
    let signalled_at = output.len();
    process.sigterm();
    let status = process.wait_for_exit(Duration::from_secs(5));
    process.close_io_and_join();
    process.drain_output(&mut output);

    assert_eq!(status.code(), Some(143), "TUI exited with {status}");
    let record = std::fs::read_to_string(&turn).expect("the turn's record");
    let terminal = record
        .lines()
        .find(|line| line.contains("\"type\":\"operation_terminal\""))
        .unwrap_or_else(|| panic!("the turn ended without a terminal record: {record}"));
    assert!(
        terminal.contains("\"terminal\":{\"cancelled\""),
        "the turn was not interrupted: {terminal}"
    );
    // The terminal is still there: the exit tells how to resume.
    assert!(
        contains_rendered_text(&output[signalled_at..], "orca --resume"),
        "no resume hint after the signal; output={}",
        String::from_utf8_lossy(&output[signalled_at..])
    );
}

/// Waits for the record of a turn under `home` to hold `needle`, and
/// returns its path.
fn wait_for_a_turn_record(home: &std::path::Path, needle: &str) -> std::path::PathBuf {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let found = std::fs::read_dir(home.join("operations"))
            .into_iter()
            .flatten()
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .find(|path| std::fs::read_to_string(path).is_ok_and(|record| record.contains(needle)));
        if let Some(path) = found {
            return path;
        }
        assert!(
            Instant::now() < deadline,
            "no turn record holds {needle} within 10 s"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn tui_sigterm_during_the_workspace_review_exits_cleanly() {
    let home = tempfile::tempdir().expect("temporary ORCA_HOME");
    let cwd = tempfile::tempdir().expect("temporary workspace");
    let fixture = tempfile::tempdir().expect("MCP fixture directory");
    let server = SlowMcpServer::configure(home.path(), fixture.path());
    let mut process =
        PtyProcess::spawn_without_prompt(home.path(), cwd.path()).expect("spawn TUI in PTY");

    let mut output = Vec::new();
    receive_until(
        &process,
        &mut output,
        "review this workspace security boundary",
        Duration::from_secs(20),
        "TUI did not ask to review the new workspace",
    );
    process.drain_output(&mut output);
    let signalled_at = output.len();
    process.signal(libc::SIGTERM);
    let status = process.wait_for_exit(Duration::from_secs(5));
    process.close_io_and_join();
    process.drain_output(&mut output);

    assert_eq!(status.code(), Some(143), "TUI exited with {status}");
    assert_restores_the_terminal(&output[signalled_at..]);
    assert_eq!(
        server.started(),
        Vec::<String>::new(),
        "a signal during the workspace review started an MCP server"
    );
}

/// Asserts that the MCP server `pid` is gone within a second of the TUI's
/// exit: still starting, it would have read nothing for 30 s.
fn assert_server_stops(pid: &str) {
    let deadline = Instant::now() + Duration::from_secs(1);
    while process_is_alive(pid) {
        assert!(
            Instant::now() < deadline,
            "the MCP server {pid} outlived the TUI"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Asserts that `output`, what the TUI wrote after a signal, puts the
/// terminal back as an ordinary exit does: bracketed paste off, among the
/// rest.
fn assert_restores_the_terminal(output: &[u8]) {
    const BRACKETED_PASTE_OFF: &[u8] = b"\x1b[?2004l";
    assert!(
        output
            .windows(BRACKETED_PASTE_OFF.len())
            .any(|window| window == BRACKETED_PASTE_OFF),
        "the TUI did not restore the terminal; output={}",
        String::from_utf8_lossy(output)
    );
}

/// A stdio MCP server, in the user config of an ORCA_HOME, that adds its
/// process id to a file as it starts, and reads nothing for 30 seconds:
/// until then it is starting. Dropping it kills the server's process group,
/// should a failed test have left it running.
struct SlowMcpServer {
    pids: std::path::PathBuf,
}

impl SlowMcpServer {
    fn configure(home: &std::path::Path, dir: &std::path::Path) -> Self {
        let script = dir.join("slow.sh");
        std::fs::write(
            &script,
            "printf '%s\\n' \"$$\" >> \"$1/pids\"\nsleep 30\nwhile IFS= read -r line; do :; done\n",
        )
        .expect("write the MCP server");
        std::fs::write(
            home.join("config.toml"),
            format!(
                "[[mcp_servers]]\nname = \"slow\"\ntransport = \"stdio\"\ncommand = \"/bin/sh\"\nargs = [{:?}, {:?}]\n",
                script.display().to_string(),
                dir.display().to_string(),
            ),
        )
        .expect("configure the MCP server");
        Self {
            pids: dir.join("pids"),
        }
    }

    fn started(&self) -> Vec<String> {
        std::fs::read_to_string(&self.pids)
            .unwrap_or_default()
            .lines()
            .map(str::to_string)
            .collect()
    }

    /// The process id of the server's first start, once it has started.
    fn wait_for_start(&self) -> String {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            if let Some(pid) = self.started().into_iter().next() {
                return pid;
            }
            assert!(Instant::now() < deadline, "the MCP server never started");
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

impl Drop for SlowMcpServer {
    fn drop(&mut self) {
        for pid in self.started() {
            let _ = Command::new("kill")
                .args(["-KILL", "--", &format!("-{pid}")])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
    }
}

fn process_is_alive(pid: &str) -> bool {
    Command::new("kill")
        .args(["-0", pid])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

fn assert_screen_shows(process: &PtyProcess, output: &mut Vec<u8>, expected: &str, failure: &str) {
    // PTY contracts run in parallel and the mock child may not publish its
    // first activity frame until other test binaries release the CPU. Wait for
    // the visible state boundary instead of treating scheduler latency as a
    // missing projection.
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if screen_contains(output, expected) {
            return;
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            panic!(
                "{failure}; reconstructed screen=\n{}",
                reconstruct_screen(output)
            );
        }
        if let Some(chunk) = process.receive_output(remaining.min(Duration::from_millis(250))) {
            output.extend_from_slice(&chunk);
        }
    }
}

fn wait_for_screen(
    process: &PtyProcess,
    output: &mut Vec<u8>,
    matches: impl Fn(&str) -> bool,
    failure: &str,
) -> String {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let screen = reconstruct_screen(output);
        if matches(&screen) {
            return screen;
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        assert!(
            !remaining.is_zero(),
            "{failure}; reconstructed screen=\n{screen}"
        );
        if let Some(chunk) = process.receive_output(remaining.min(Duration::from_millis(250))) {
            output.extend_from_slice(&chunk);
        }
    }
}

/// Like `assert_screen_shows`, but `expected` has to be on the screen as it
/// is, not in pieces somewhere in it: where text comes in an order is what is
/// checked.
fn assert_screen_has_text(
    process: &PtyProcess,
    output: &mut Vec<u8>,
    expected: &str,
    failure: &str,
) {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if reconstruct_screen(output).contains(expected) {
            return;
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            panic!(
                "{failure}; reconstructed screen=\n{}",
                reconstruct_screen(output)
            );
        }
        if let Some(chunk) = process.receive_output(remaining.min(Duration::from_millis(250))) {
            output.extend_from_slice(&chunk);
        }
    }
}

fn assert_screen_shows_wrapped_token(
    process: &PtyProcess,
    output: &mut Vec<u8>,
    expected: &str,
    failure: &str,
) {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let compact: String = reconstruct_screen(output)
            .chars()
            .filter(|character| !character.is_whitespace())
            .collect();
        if compact.contains(expected) {
            return;
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            panic!(
                "{failure}; reconstructed screen=\n{}",
                reconstruct_screen(output)
            );
        }
        if let Some(chunk) = process.receive_output(remaining.min(Duration::from_millis(250))) {
            output.extend_from_slice(&chunk);
        }
    }
}

/// How many of the lines of `screen` are a message the user sent that shows
/// `text`: the conversation marks those with `›`.
fn user_lines_showing(screen: &str, text: &str) -> usize {
    screen
        .lines()
        .filter(|line| line.trim_start().starts_with('›') && line.contains(text))
        .count()
}

fn screen_contains(output: &[u8], expected: &str) -> bool {
    let screen = reconstruct_screen(output);
    let mut cursor = 0;
    for token in expected.split_whitespace() {
        let Some(offset) = screen[cursor..].find(token) else {
            return false;
        };
        cursor += offset + token.len();
    }
    true
}

// Minimal ANSI interpreter: honours cursor positioning (CSI row;col H) and the
// erase-screen (CSI 2 J) sequence, dropping other CSI/OSC controls. Enough to
// materialize the visible grid our TUI paints.
fn reconstruct_screen(output: &[u8]) -> String {
    use std::collections::BTreeMap;
    let text = String::from_utf8_lossy(output);
    let mut grid: BTreeMap<(usize, usize), char> = BTreeMap::new();
    let (mut row, mut col) = (1usize, 1usize);
    let bytes: Vec<char> = text.chars().collect();
    let mut i = 0;
    while i < bytes.len() {
        let ch = bytes[i];
        if ch == '\u{1b}' {
            // OSC: ESC ] ... (BEL | ESC \)
            if bytes.get(i + 1) == Some(&']') {
                i += 2;
                while i < bytes.len() && bytes[i] != '\u{07}' && bytes[i] != '\u{1b}' {
                    i += 1;
                }
                if bytes.get(i) == Some(&'\u{1b}') {
                    i += 1;
                }
                i += 1;
                continue;
            }
            // CSI: ESC [ params final
            if bytes.get(i + 1) == Some(&'[') {
                let mut j = i + 2;
                let mut params = String::new();
                while j < bytes.len() && !bytes[j].is_ascii_alphabetic() {
                    params.push(bytes[j]);
                    j += 1;
                }
                let final_byte = bytes.get(j).copied().unwrap_or(' ');
                match final_byte {
                    'H' | 'f' => {
                        let mut parts = params.split(';');
                        row = parts
                            .next()
                            .and_then(|p| p.parse().ok())
                            .unwrap_or(1)
                            .max(1);
                        col = parts
                            .next()
                            .and_then(|p| p.parse().ok())
                            .unwrap_or(1)
                            .max(1);
                    }
                    'J' => {
                        if params == "2" {
                            grid.clear();
                        }
                    }
                    _ => {}
                }
                i = j + 1;
                continue;
            }
            i += 2;
            continue;
        }
        match ch {
            '\n' => {
                row += 1;
                col = 1;
            }
            '\r' => col = 1,
            _ => {
                grid.insert((row, col), ch);
                col += 1;
            }
        }
        i += 1;
    }
    let max_row = grid.keys().map(|(r, _)| *r).max().unwrap_or(0);
    let mut lines = Vec::new();
    for r in 1..=max_row {
        let cols: Vec<usize> = grid
            .range((r, 0)..(r + 1, 0))
            .map(|((_, c), _)| *c)
            .collect();
        let max_col = cols.iter().copied().max().unwrap_or(0);
        let line: String = (1..=max_col)
            .map(|c| grid.get(&(r, c)).copied().unwrap_or(' '))
            .collect();
        lines.push(line.trim_end().to_string());
    }
    lines.join("\n")
}

fn surface_terminal(
    prompt: Option<&str>,
) -> (PtyProcess, Vec<u8>, tempfile::TempDir, tempfile::TempDir) {
    let home = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let mut process = match prompt {
        Some(prompt) => PtyProcess::spawn_with_prompt(home.path(), cwd.path(), prompt),
        None => PtyProcess::spawn_without_prompt(home.path(), cwd.path()),
    }
    .unwrap();
    let mut output = Vec::new();
    accept_new_workspace(&mut process, &mut output);
    let ready = if prompt.is_some() {
        ASSISTANT_SENTINEL
    } else {
        "Message Orca"
    };
    assert_screen_shows(&process, &mut output, ready, "composer ready");
    (process, output, home, cwd)
}

fn resize_console_wide(process: &mut PtyProcess, output: &mut Vec<u8>) {
    process.resize(160, 40).unwrap();
    wait_for_screen(
        process,
        output,
        |screen| {
            screen
                .lines()
                .any(|line| line.starts_with('─') && line.chars().count() == 160)
        },
        "the composer separator fills the new width before any further input",
    );
}

#[test]
fn tui_console_overview_click_opens_a_running_agents_conversation() {
    let (mut process, mut output, _home, cwd) = surface_terminal(None);
    resize_console_wide(&mut process, &mut output);

    let marker = cwd.path().join("release-overview-agent");
    process
        .write(
            format!(
                "subagent async mock_stream_release_marker {}\r",
                marker.display()
            )
            .as_bytes(),
        )
        .unwrap();
    // The dock shows when the running task has started its own turn.
    assert_screen_has_text(&process, &mut output, "thinking,", "child has not started");
    process.write(b"\x14").unwrap();
    let is_running_agent_row = |line: &str| {
        let right = line.chars().skip(113).collect::<String>();
        right.contains("mock_stream_release_marker") && right.contains("· running")
    };
    let frame = wait_for_screen(
        &process,
        &mut output,
        |screen| {
            screen.contains("Subagents · 1")
                && screen.lines().any(is_running_agent_row)
                && screen.contains("· local")
        },
        "Overview did not show the running agent",
    );
    assert!(!frame.contains("Agents 1 active"), "{frame}");
    let row = frame.lines().position(is_running_agent_row).unwrap() + 1;
    process
        .write(format!("\x1b[<0;116;{row}M\x1b[<0;116;{row}m").as_bytes())
        .unwrap();
    assert_screen_has_text(
        &process,
        &mut output,
        "← Main · mock_stream_release_marker",
        "click did not open the running agent conversation",
    );
    process.write(b"\x1b[<0;38;2M\x1b[<0;38;2m").unwrap();
    wait_for_screen(
        &process,
        &mut output,
        |screen| !screen.contains("← Main ·") && screen.contains("Subagents · 1"),
        "clicking the header did not return to main",
    );
    process
        .write(format!("\x1b[<0;116;{row}M\x1b[<0;116;{row}m").as_bytes())
        .unwrap();
    assert_screen_has_text(
        &process,
        &mut output,
        "← Main · mock_stream_release_marker",
        "reopen the agent before main finishes",
    );
    std::fs::write(marker, b"release").unwrap();
    wait_for_screen(
        &process,
        &mut output,
        |screen| {
            screen.lines().any(|line| {
                line.contains("← Main · mock_stream_release_marker") && line.contains("· done")
            })
        },
        "the agent view did not settle after release",
    );
    process.write(b"\x14").unwrap();
    assert_screen_has_text(&process, &mut output, "Main is idle", "main did not settle");
    process.write(b"\x14").unwrap();
    assert_screen_has_text(&process, &mut output, "Threads", "reopen the console");
    process.write(b"\x1b[<0;10;3M\x1b[<0;10;3m").unwrap();
    wait_for_screen(
        &process,
        &mut output,
        |screen| {
            !screen.contains("← Main ·")
                && screen.contains("Started a new conversation.")
                && screen.contains("Idle")
        },
        "new thread from agent did not start a conversation and return to idle",
    );
    arm_idle_exit(&mut process, &mut output);
    assert_eq!(
        process.wait_for_exit(Duration::from_secs(5)).code(),
        Some(130)
    );
}

fn review_editor_terminal(
    editor: Option<&str>,
    script: Option<&str>,
) -> Option<(PtyProcess, Vec<u8>, tempfile::TempDir, tempfile::TempDir)> {
    use std::os::unix::process::CommandExt;

    let (mut command, cwd) = review_editor_command(editor, script)?;
    let home = tempfile::tempdir().unwrap();
    // SAFETY: give the test child a controlling PTY so terminal Ctrl+C raises SIGINT.
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() == -1 || libc::ioctl(0, libc::TIOCSCTTY as _, 0) == -1 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut process = PtyProcess::spawn_command(command, home.path()).unwrap();
    let mut output = Vec::new();
    open_editor_review(&mut process, &mut output);
    Some((process, output, home, cwd))
}

fn review_editor_command(
    editor: Option<&str>,
    script: Option<&str>,
) -> Option<(Command, tempfile::TempDir)> {
    use std::os::unix::fs::PermissionsExt;

    if !Command::new("git")
        .arg("--version")
        .output()
        .is_ok_and(|output| output.status.success())
    {
        return None;
    }
    let cwd = tempfile::tempdir().unwrap();
    let git = |args: &[&str]| {
        let output = Command::new("git")
            .current_dir(cwd.path())
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    };
    git(&["init", "-q"]);
    std::fs::write(cwd.path().join("notes.txt"), "old line\n").unwrap();
    git(&["add", "notes.txt"]);
    git(&[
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
    std::fs::write(cwd.path().join("notes.txt"), "new line\n").unwrap();
    let mut command = Command::new(env!("CARGO_BIN_EXE_orca"));
    command
        .args(["--provider", "mock", "--cwd"])
        .arg(cwd.path())
        .env_remove("VISUAL")
        .env_remove("EDITOR");
    if let Some(editor) = editor {
        let program = cwd.path().join(".git").join(editor);
        if let Some(script) = script {
            std::fs::write(&program, script).unwrap();
            std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        command.env("EDITOR", program);
    }
    Some((command, cwd))
}

fn open_editor_review(process: &mut PtyProcess, output: &mut Vec<u8>) {
    accept_new_workspace(process, output);
    assert_screen_shows(process, output, "Message Orca", "composer ready");
    resize_console_wide(process, output);
    process.write(b"\x14").unwrap();
    assert_screen_shows(process, output, "Overview", "open the console");
    process.write(b"\t\r").unwrap();
    assert_screen_shows(process, output, "notes.txt", "Review lists the file");
}

#[test]
fn tui_review_o_opens_the_editor_and_returns() {
    let script = "#!/bin/sh\necho 'EDITOR READY'\nIFS= read -r message\nprintf '%s' \"$message\" > .git/editor-marker\n";
    let Some((mut process, mut output, _home, cwd)) =
        review_editor_terminal(Some("edit"), Some(script))
    else {
        return;
    };
    process.write(b"o").unwrap();
    assert_screen_shows(
        &process,
        &mut output,
        "EDITOR READY",
        "editor owns the terminal",
    );
    process.write(b"input for editor\r").unwrap();
    assert_screen_shows(
        &process,
        &mut output,
        "← Overview · Review",
        "Review repainted after editor",
    );
    assert_eq!(
        std::fs::read_to_string(cwd.path().join(".git/editor-marker")).unwrap(),
        "input for editor"
    );
    process.write(b"\r").unwrap();
    assert_screen_shows(
        &process,
        &mut output,
        "new line",
        "Review accepts input again",
    );
}

#[test]
fn tui_review_returns_from_the_editor_after_a_focus_report() {
    let script = "#!/bin/sh\necho 'EDITOR READY'\nIFS= read -r message\n";
    let Some((mut process, mut output, _home, _cwd)) =
        review_editor_terminal(Some("edit"), Some(script))
    else {
        return;
    };
    process.write(b"o\x1b[I").unwrap();
    assert_screen_shows(
        &process,
        &mut output,
        "EDITOR READY",
        "editor owns the terminal",
    );
    process.write(b"\r").unwrap();
    assert_screen_shows(
        &process,
        &mut output,
        "← Overview · Review",
        "Review repainted after editor",
    );
    process.write(b"\r").unwrap();
    assert_screen_shows(
        &process,
        &mut output,
        "new line",
        "Review accepts input after the Ghostty focus report",
    );
}

#[test]
fn ctrl_c_in_the_review_editor_returns_to_orca() {
    let script = "#!/bin/sh\necho 'EDITOR READY'\nexec cat\n";
    let Some((mut process, mut output, _home, _cwd)) =
        review_editor_terminal(Some("edit"), Some(script))
    else {
        return;
    };
    process.write(b"o").unwrap();
    assert_screen_shows(
        &process,
        &mut output,
        "EDITOR READY",
        "editor owns the terminal",
    );
    process.write(b"\x03").unwrap();
    assert_screen_shows(
        &process,
        &mut output,
        "Could not start edit:",
        "Orca returns from the interrupted editor",
    );
    process.write(b"\r").unwrap();
    assert_screen_shows(
        &process,
        &mut output,
        "new line",
        "Orca still accepts input",
    );
}

#[test]
fn ctrl_z_leaves_the_review_editor_usable_and_restores_orca_job_control() {
    assert_review_editor_ctrl_z(false);
}

#[test]
fn ctrl_z_leaves_a_wrapped_review_editor_usable() {
    assert_review_editor_ctrl_z(true);
}

fn assert_review_editor_ctrl_z(wrapped: bool) {
    let editor = "#!/bin/sh\nprintf '%s' \"$$\" > .git/editor.pid\necho 'EDITOR READY'\nIFS= read -r message\nprintf '%s' \"$message\" > .git/editor-marker\n";
    let wrapper = "#!/bin/sh\ntrap ':' TSTP\n/bin/sh .git/editor-child\nexit $?\n";
    let Some((_command, cwd)) =
        review_editor_command(Some("edit"), Some(if wrapped { wrapper } else { editor }))
    else {
        return;
    };
    if wrapped {
        std::fs::write(cwd.path().join(".git/editor-child"), editor).unwrap();
    }
    let home = tempfile::tempdir().unwrap();
    let (mut process, mut output) = job_control_shell(home.path());
    let pid_file = cwd.path().join(".git/orca.pid");
    process.write(format!(
        "sh -c 'printf %s \"$$\" > {}; unset VISUAL; export EDITOR={}; exec {} --provider mock --cwd {}'\r",
        pid_file.display(), cwd.path().join(".git/edit").display(), env!("CARGO_BIN_EXE_orca"), cwd.path().display()
    ).as_bytes()).unwrap();
    open_editor_review(&mut process, &mut output);
    let orca = std::fs::read_to_string(pid_file)
        .unwrap()
        .parse::<libc::pid_t>()
        .unwrap();
    let _orca = KillOnDrop(orca);
    process.write(b"o").unwrap();
    assert_screen_shows(
        &process,
        &mut output,
        "EDITOR READY",
        "editor owns the terminal",
    );
    let editor = std::fs::read_to_string(cwd.path().join(".git/editor.pid"))
        .unwrap()
        .parse::<libc::pid_t>()
        .unwrap();
    let _editor = KillOnDrop(editor);
    process.drain_output(&mut output);
    let editor_started_at = output.len();
    process.write(b"\x1a").unwrap();
    // The terminal sends the stop before processing this line of editor input.
    process.write(b"input after Ctrl+Z\r").unwrap();
    let mut after_editor = Vec::new();
    receive_until(
        &process,
        &mut after_editor,
        "← Overview · Review",
        Duration::from_secs(10),
        "the editor did not return after Ctrl+Z",
    );
    output.extend_from_slice(&after_editor);
    assert!(!contains_rendered_text(
        &output[editor_started_at..],
        "SHELL>"
    ));
    assert_eq!(
        std::fs::read_to_string(cwd.path().join(".git/editor-marker")).unwrap(),
        "input after Ctrl+Z"
    );
    assert_eq!(unsafe { libc::kill(orca, libc::SIGTSTP) }, 0);
    wait_for_process_state(orca, |state| state.contains('T'), "stopped");
    process.write(b"fg\r").unwrap();
    wait_for_process_state(orca, |state| !state.contains('T'), "continued");
    process.write(b"\x03").unwrap();
    receive_until(
        &process,
        &mut output,
        "Press Ctrl+C again to quit.",
        Duration::from_secs(10),
        "arm the idle exit",
    );
    process.write(b"\x03").unwrap();
    wait_for_process_state(orca, str::is_empty, "gone");
    process.write(b"exit\r").unwrap();
    process.wait_for_exit(Duration::from_secs(10));
}

#[test]
fn o_runs_the_editor_with_the_line_for_known_editors() {
    let script = "#!/bin/sh\nprintf '%s\\n' \"$@\" > .git/editor-args.tmp && mv .git/editor-args.tmp .git/editor-args\n";
    let Some((mut process, mut output, _home, cwd)) =
        review_editor_terminal(Some("vim"), Some(script))
    else {
        return;
    };
    process.write(b"\r").unwrap();
    assert_screen_shows(&process, &mut output, "new line", "open the selected hunk");
    process.write(b"o").unwrap();
    wait_for_screen(
        &process,
        &mut output,
        |_| cwd.path().join(".git/editor-args").exists(),
        "editor records the arguments",
    );
    let args = std::fs::read_to_string(cwd.path().join(".git/editor-args")).unwrap();
    let args = args.lines().collect::<Vec<_>>();
    let [line, path] = args.as_slice() else {
        panic!("unexpected arguments: {args:?}")
    };
    assert_eq!(*line, "+1");
    assert_eq!(
        std::fs::canonicalize(path).unwrap(),
        cwd.path().canonicalize().unwrap().join("notes.txt")
    );
}

#[test]
fn a_missing_editor_leaves_the_console_intact() {
    let Some((mut process, mut output, _home, _cwd)) =
        review_editor_terminal(Some("missing-editor"), None)
    else {
        return;
    };
    process.write(b"o").unwrap();
    assert_screen_shows(
        &process,
        &mut output,
        "Could not start missing-editor:",
        "Review shows the editor launch error",
    );
    process.write(b"\r").unwrap();
    assert_screen_shows(
        &process,
        &mut output,
        "new line",
        "Review still accepts input",
    );
}

#[test]
fn o_without_an_editor_shows_the_notice() {
    let Some((mut process, mut output, _home, _cwd)) = review_editor_terminal(None, None) else {
        return;
    };
    process.write(b"o").unwrap();
    assert_screen_shows(
        &process,
        &mut output,
        "Set $EDITOR to open files from Review.",
        "Review explains how to configure an editor",
    );
}

#[test]
fn tui_console_ctrl_t_opens_and_closes() {
    let (mut process, mut output, _home, _cwd) = surface_terminal(None);
    resize_console_wide(&mut process, &mut output);
    process.write(b"\x14").unwrap();
    assert_screen_has_text(&process, &mut output, "Threads", "Ctrl+T opens the console");
    assert_screen_has_text(&process, &mut output, "Overview", "right column");
    process.write(b"\x14").unwrap();
    wait_for_screen(
        &process,
        &mut output,
        |screen| !screen.contains("Threads") && screen.contains("Message Orca"),
        "Ctrl+T returns to the conversation",
    );
    arm_idle_exit(&mut process, &mut output);
    assert_eq!(
        process.wait_for_exit(Duration::from_secs(5)).code(),
        Some(130)
    );
}

#[test]
fn tui_console_ctrl_o_expands_mcp_and_back() {
    let (mut process, mut output, _home, _cwd) = surface_terminal(None);
    resize_console_wide(&mut process, &mut output);
    process.write(b"/mcp\r").unwrap();
    assert_screen_shows(&process, &mut output, "Ctrl+O to expand", "MCP panel");
    process.write(b"\x0f").unwrap();
    assert_screen_has_text(
        &process,
        &mut output,
        "Threads",
        "Ctrl+O expands MCP into the console",
    );
    assert_screen_shows(
        &process,
        &mut output,
        "Ctrl+O to shrink",
        "MCP console page",
    );
    process.write(b"\x0f").unwrap();
    wait_for_screen(
        &process,
        &mut output,
        |screen| !screen.contains("Threads") && screen.contains("Ctrl+O to expand"),
        "Ctrl+O returns MCP to the panel",
    );
    process.write(b"\x1b").unwrap();
    assert_screen_shows(&process, &mut output, "Message Orca", "composer restored");
    arm_idle_exit(&mut process, &mut output);
    assert_eq!(
        process.wait_for_exit(Duration::from_secs(5)).code(),
        Some(130)
    );
}

#[test]
fn tui_console_falls_back_below_100_columns_and_returns() {
    let (mut process, mut output, _home, _cwd) = surface_terminal(None);
    resize_console_wide(&mut process, &mut output);
    process.write(b"\x14").unwrap();
    assert_screen_has_text(&process, &mut output, "Threads", "wide console");
    process.resize(90, 30).unwrap();
    wait_for_screen(
        &process,
        &mut output,
        |screen| !screen.contains("Threads") && screen.contains("Message Orca"),
        "narrow conversation fallback",
    );
    process.resize(120, 34).unwrap();
    assert_screen_has_text(
        &process,
        &mut output,
        "Threads",
        "console returns as the terminal grows",
    );
    arm_idle_exit(&mut process, &mut output);
    assert_eq!(
        process.wait_for_exit(Duration::from_secs(5)).code(),
        Some(130)
    );
}

#[test]
fn tui_console_ctrl_s_search_opens_the_exact_match_and_restores_threads() {
    let (mut process, mut output, home, cwd) = surface_terminal(None);
    resize_console_wide(&mut process, &mut output);
    let master = process.writer.as_ref().unwrap();
    let mut settings = std::mem::MaybeUninit::<libc::termios>::uninit();
    assert_eq!(
        unsafe { libc::tcgetattr(master.as_raw_fd(), settings.as_mut_ptr()) },
        0
    );
    assert_eq!(
        unsafe { settings.assume_init() }.c_iflag & libc::IXON,
        0,
        "Ctrl+S must reach Orca"
    );

    let catalog = home.path().join("sessions");
    std::fs::create_dir_all(&catalog).unwrap();
    let workspace = cwd.path().canonicalize().unwrap();
    let mut expected = String::new();
    for title in ["Login checkpoint", "Release checklist", "Parser follow-up"] {
        let meta = orca_runtime::history::create_meta(&workspace, "mock", None, title);
        let id = meta.session_id.clone();
        let mut record = serde_json::to_value(meta).unwrap();
        record["type"] = serde_json::json!("session.meta");
        std::fs::write(catalog.join(format!("{id}.jsonl")), format!("{record}\n")).unwrap();
        if title == "Login checkpoint" {
            expected = id;
        }
    }
    process.write(b"\x14").unwrap();
    assert_screen_has_text(&process, &mut output, "Threads", "console opened");
    process.write(b"\x13").unwrap();
    assert_screen_has_text(
        &process,
        &mut output,
        "Search conversations",
        "Ctrl+S focuses Threads search",
    );
    process.write(b"login").unwrap();
    wait_for_screen(
        &process,
        &mut output,
        |screen| {
            screen.contains("1 matches")
                && !screen.contains("Searching…")
                && screen.contains("Login checkpoint")
                && !screen.contains("Release checklist")
        },
        "the login query filters the Threads list",
    );
    process.write(b"\r").unwrap();
    wait_for_screen(
        &process,
        &mut output,
        |screen| {
            screen.contains("Resumed saved conversation.")
                && screen.contains("+ New thread")
                && screen.contains("Search threads")
                && screen.contains("Release checklist")
                && !screen.contains("⌕ login")
        },
        "opening restores the full Threads list and clears the query",
    );
    process.write(b"/status\r").unwrap();
    assert_screen_shows(
        &process,
        &mut output,
        &expected,
        "the login conversation ID was resumed",
    );
    process.write(b"\x1b").unwrap();
    wait_for_screen(
        &process,
        &mut output,
        |screen| !screen.contains("Usage & status"),
        "status surface closed",
    );
    arm_idle_exit(&mut process, &mut output);
    assert_eq!(
        process.wait_for_exit(Duration::from_secs(5)).code(),
        Some(130)
    );
}

#[test]
fn tui_console_preview_then_enter_resumes_that_session() {
    let (mut process, mut output, home, cwd) = surface_terminal(None);
    resize_console_wide(&mut process, &mut output);
    let catalog = home.path().join("sessions");
    std::fs::create_dir_all(&catalog).unwrap();
    let mut selected = None;
    let workspace = cwd.path().canonicalize().unwrap();
    for title in ["Parser checkpoint", "Release checklist"] {
        let meta = orca_runtime::history::create_meta(&workspace, "mock", None, title);
        let id = meta.session_id.clone();
        let mut record = serde_json::to_value(meta).unwrap();
        record["type"] = serde_json::json!("session.meta");
        std::fs::write(catalog.join(format!("{id}.jsonl")), format!("{record}\n")).unwrap();
        if title == "Parser checkpoint" {
            selected = Some(id);
        }
    }
    process.write(b"\x14").unwrap();
    assert_screen_has_text(&process, &mut output, "Threads", "console opened");
    process.write(b"/resume parser\r").unwrap();
    wait_for_screen(
        &process,
        &mut output,
        |screen| {
            screen.contains("1 matches")
                && !screen.contains("Searching…")
                && screen.contains("Parser checkpoint")
        },
        "the search selects the matching conversation",
    );
    process.write(b"\x1b[B").unwrap();
    assert_screen_shows(
        &process,
        &mut output,
        "Preview · Enter to switch",
        "the selected conversation preview loads",
    );
    process.write(b"\r").unwrap();
    assert_screen_shows(
        &process,
        &mut output,
        "Resumed saved conversation.",
        "Enter switches to the previewed conversation",
    );
    process.write(b"/status\r").unwrap();
    assert_screen_shows(
        &process,
        &mut output,
        &selected.unwrap(),
        "the matching conversation ID was resumed",
    );
    process.write(b"\x1b").unwrap();
    wait_for_screen(
        &process,
        &mut output,
        |screen| !screen.contains("Usage & status"),
        "status surface closed",
    );
    arm_idle_exit(&mut process, &mut output);
    assert_eq!(
        process.wait_for_exit(Duration::from_secs(5)).code(),
        Some(130)
    );
}

#[test]
fn tui_console_rejects_a_preview_that_exceeds_the_decoded_budget() {
    use orca_core::conversation::Message;
    use orca_runtime::history::{SessionWriter, compress_session, create_meta};

    let (mut process, mut output, home, cwd) = surface_terminal(None);
    let previous_home = orca_core::home::current_test_orca_home();
    orca_core::home::install_test_orca_home(Some(home.path().to_path_buf()));
    let workspace = cwd.path().canonicalize().unwrap();
    let meta = create_meta(&workspace, "mock", None, "Compressed history");
    let session_id = meta.session_id.clone();
    let mut writer = SessionWriter::start_from_meta(meta).unwrap();
    writer.enter_turn(orca_core::thread_identity::TurnId::new());
    let message = Message::User {
        content: "x".repeat(2 * 1024 * 1024),
        images: vec![],
        pinned: false,
    };
    for _ in 0..33 {
        writer.append_message(&message).unwrap();
    }
    drop(writer);
    let compressed = compress_session(&session_id).unwrap();
    orca_core::home::install_test_orca_home(previous_home);
    assert!(compressed.metadata().unwrap().len() < 1024 * 1024);

    process.write(b"\x14").unwrap();
    assert_screen_has_text(&process, &mut output, "Threads", "console opened");
    process.write(b"/resume compressed\r").unwrap();
    wait_for_screen(
        &process,
        &mut output,
        |screen| screen.contains("1 matches") && !screen.contains("Searching…"),
        "the compressed conversation search finishes",
    );
    process.write(b"\x1b[B").unwrap();
    assert_screen_has_text(
        &process,
        &mut output,
        "This conversation is too large to preview.",
        "preview stops at its decoded history budget",
    );
    arm_idle_exit(&mut process, &mut output);
    assert_eq!(
        process.wait_for_exit(Duration::from_secs(5)).code(),
        Some(130)
    );
}

#[test]
fn tui_resume_surface_searches_and_esc_restores_the_draft() {
    let (mut process, mut output, home, cwd) = surface_terminal(None);
    let catalog = home.path().join("sessions");
    std::fs::create_dir_all(&catalog).unwrap();
    for title in ["Parser checkpoint", "Release checklist"] {
        let meta = orca_runtime::history::create_meta(cwd.path(), "deepseek", None, title);
        let path = catalog.join(format!("{}.jsonl", meta.session_id));
        let mut record = serde_json::to_value(meta).unwrap();
        record["type"] = serde_json::json!("session.meta");
        std::fs::write(path, format!("{record}\n")).unwrap();
    }
    process.write(b"/resume\r").unwrap();
    assert_screen_shows(
        &process,
        &mut output,
        "Release checklist",
        "initial saved conversations",
    );
    process.write(b"Parser").unwrap();
    wait_for_screen(
        &process,
        &mut output,
        |screen| {
            screen.contains("⌕ Parser")
                && screen.contains("Parser checkpoint")
                && !screen.contains("Release checklist")
        },
        "search filters saved conversations",
    );
    process.write(&[0x1b]).unwrap();
    assert_screen_shows(
        &process,
        &mut output,
        "Release checklist",
        "first Esc clears search",
    );
    process.write(&[0x1b]).unwrap();
    wait_for_screen(
        &process,
        &mut output,
        |screen| {
            !screen.contains("Search saved conversations")
                && screen.contains("Message Orca")
                && !screen.contains("⌕ Parser")
        },
        "second Esc returns to the empty draft",
    );
    process.write(b"continue writing").unwrap();
    assert_screen_shows(
        &process,
        &mut output,
        "continue writing",
        "composer accepts text after Esc",
    );
}

#[test]
fn tui_mode_command_runs_mode_not_model() {
    let (mut process, mut output, _home, _cwd) = surface_terminal(None);
    process.write(b"/mode\r").unwrap();
    let before = wait_for_screen(
        &process,
        &mut output,
        |screen| {
            screen
                .lines()
                .any(|line| line.trim_start().starts_with("› mode"))
        },
        "approval mode has focus",
    );
    let mode = if before.contains("● auto-edit") {
        "suggest"
    } else if before.contains("● full-auto") {
        "auto-edit"
    } else if before.contains("● plan") {
        "full-auto"
    } else {
        "plan"
    };
    process.write(b"\x1b[D").unwrap();
    if mode == "full-auto" {
        // Avoid testing a second confirmation flow in the command routing test.
        process.write(b"\x1b[D").unwrap();
    }
    let mode = if mode == "full-auto" {
        "auto-edit"
    } else {
        mode
    };
    assert_screen_shows(
        &process,
        &mut output,
        &format!("● {mode}"),
        "the approval choice changes",
    );
    process.write(b"\r").unwrap();
    wait_for_screen(
        &process,
        &mut output,
        |screen| !screen.contains("Model & mode") && screen.contains(&format!("⇧Tab {mode}")),
        "Enter applies the approval mode",
    );
}

#[test]
fn tui_mcp_surface_adds_a_server_to_the_user_config() {
    let (mut process, mut output, home, _cwd) = surface_terminal(None);
    process.write(b"/mcp\r").unwrap();
    assert_screen_shows(&process, &mut output, "Add a server", "MCP add row");
    process.write(b"\r").unwrap();
    assert_screen_shows(
        &process,
        &mut output,
        "Tab to move between fields",
        "MCP add form",
    );
    process
        .write(b"docs_fixture\t\t/bin/echo\tfixture\r")
        .unwrap();
    wait_for_screen(
        &process,
        &mut output,
        |screen| {
            screen.contains("docs_fixture")
                && screen.contains("Takes effect in new sessions.")
                && screen.contains("Search MCP")
        },
        "MCP save notice and updated server list",
    );
    let config = std::fs::read_to_string(home.path().join("config.toml")).unwrap();
    let config: toml::Value = toml::from_str(&config).unwrap();
    let server = &config["mcp_servers"][0];
    assert_eq!(server["name"].as_str(), Some("docs_fixture"));
    assert_eq!(server["command"].as_str(), Some("/bin/echo"));
    assert_eq!(server["args"][0].as_str(), Some("fixture"));
}

#[test]
fn tui_rewind_empty_state_is_a_sentence() {
    let (mut process, mut output, _home, _cwd) = surface_terminal(None);
    process.write(b"/rewind\r").unwrap();
    assert_screen_shows(
        &process,
        &mut output,
        "No checkpoints yet. They appear after Orca edits files.",
        "rewind empty state",
    );
    for forbidden in ["Runtime error", "runtime.failed"] {
        assert!(!contains_rendered_text(&output, forbidden));
    }
}

#[test]
fn tui_help_surface_finds_a_command() {
    let (mut process, mut output, _home, _cwd) = surface_terminal(None);
    process.write(&[11]).unwrap();
    assert_screen_shows(&process, &mut output, "Search shortcuts", "Help keys tab");
    process.write(b"\t").unwrap();
    assert_screen_shows(
        &process,
        &mut output,
        "Search commands",
        "Help commands tab",
    );
    process.write(b"rewind").unwrap();
    wait_for_screen(
        &process,
        &mut output,
        |screen| screen.contains("⌕ rewind") && screen.contains("› /rewind"),
        "Help command search",
    );
}

#[test]
fn tui_rewind_opens_the_checkpoint_picker_and_esc_closes_it() {
    let home = tempfile::tempdir().expect("temporary ORCA_HOME");
    let cwd = tempfile::tempdir().expect("temporary workspace");
    let mut process = PtyProcess::spawn_with_prompt(home.path(), cwd.path(), "rewind pty seed")
        .expect("spawn TUI in PTY");
    let mut output = Vec::new();
    accept_new_workspace(&mut process, &mut output);
    receive_until(
        &process,
        &mut output,
        ASSISTANT_SENTINEL,
        Duration::from_secs(10),
        "TUI did not complete the seed turn before /rewind",
    );

    process
        .write(b"/resume\r")
        .expect("open the sessions surface");
    assert_screen_shows(&process, &mut output, "Sessions", "sessions surface title");
    process.write(&[0x1b]).expect("close the sessions surface");
    let deadline = Instant::now() + Duration::from_secs(5);
    while screen_contains(&output, "Search saved conversations") {
        assert!(
            Instant::now() < deadline,
            "Esc did not close the sessions surface"
        );
        if let Some(chunk) = process.receive_output(Duration::from_millis(250)) {
            output.extend_from_slice(&chunk);
        }
    }

    // `/rewind` lists the conversation's checkpoints in the rewind surface.
    process.write(b"/rewind\r").expect("open the rewind picker");
    receive_until(
        &process,
        &mut output,
        "Enter to choose a restore action",
        Duration::from_secs(5),
        "TUI did not open the /rewind picker",
    );
    assert_screen_shows(&process, &mut output, "Rewind", "rewind surface title");

    // Esc closes it without rewinding: the composer takes the next prompt.
    // A lone ESC byte is only delivered as `Esc` if nothing follows it
    // immediately, so wait for the dialog's keys to leave the screen before
    // typing into the composer again.
    process.write(&[0x1b]).expect("close the rewind picker");
    let deadline = Instant::now() + Duration::from_secs(5);
    while screen_contains(&output, "Enter to choose a restore action") {
        assert!(
            Instant::now() < deadline,
            "Esc did not close the /rewind picker; reconstructed screen=\n{}",
            reconstruct_screen(&output)
        );
        if let Some(chunk) = process.receive_output(Duration::from_millis(250)) {
            output.extend_from_slice(&chunk);
        }
    }
    process.drain_output(&mut output);
    let closed = output.len();
    process
        .write(b"mock_history_echo\r")
        .expect("submit after closing the picker");
    receive_until_after(
        &process,
        &mut output,
        "Mock history users: rewind pty seed | mock_history_echo",
        closed,
        Duration::from_secs(10),
        "the /rewind picker did not close on Esc",
    );

    arm_idle_exit(&mut process, &mut output);
    let status = process.wait_for_exit(Duration::from_secs(5));
    process.close_io_and_join();
    assert_eq!(status.code(), Some(130), "TUI exited with {status}");
}

#[test]
fn tui_schedule_lists_and_cancels_an_alarm() {
    let (mut process, mut output, _home, _cwd) = surface_terminal(None);
    set_schedule_fixture_alarm(&mut process, &mut output);
    resize_console_wide(&mut process, &mut output);

    process.write(b"/schedule\r").unwrap();
    wait_for_screen(
        &process,
        &mut output,
        |screen| {
            screen.contains("Search alarms") && screen.contains("a1 ·") && screen.contains("◷")
        },
        "Schedule panel lists a1 with the dock above it",
    );
    process.write(b"\x0f").unwrap();
    wait_for_screen(
        &process,
        &mut output,
        |screen| {
            screen.contains("Threads")
                && screen.contains("a1 ·")
                && screen.contains("Check the build")
                && !screen.contains("◷")
        },
        "Schedule page shows the alarm and its note with the dock hidden",
    );
    process.write(b"\x0f").unwrap();
    wait_for_screen(
        &process,
        &mut output,
        |screen| !screen.contains("Threads") && screen.contains("a1 ·") && screen.contains("◷"),
        "Ctrl+O restores the panel and dock",
    );

    process.write(b"\x04").unwrap();
    assert_screen_has_text(
        &process,
        &mut output,
        "Cancel alarm a1?",
        "alarm confirmation",
    );
    process.write(b"\r").unwrap();
    wait_for_screen(
        &process,
        &mut output,
        |screen| {
            screen.contains("Nothing is scheduled.")
                && !screen.contains("a1 ·")
                && !screen.contains("◷")
        },
        "confirming the cancellation removes the alarm from the list and the dock",
    );
    process.write(b"\x1b").unwrap();
    arm_idle_exit(&mut process, &mut output);
    assert_eq!(
        process.wait_for_exit(Duration::from_secs(5)).code(),
        Some(130)
    );
}

#[test]
fn tui_schedule_lists_a_saved_alarm_after_launch_resume() {
    let (mut process, mut output, home, cwd) = surface_terminal(None);
    set_schedule_fixture_alarm(&mut process, &mut output);
    arm_idle_exit(&mut process, &mut output);
    assert_eq!(
        process.wait_for_exit(Duration::from_secs(5)).code(),
        Some(130)
    );
    process.close_io_and_join();

    let mut command = Command::new(env!("CARGO_BIN_EXE_orca"));
    command
        .args(["--provider", "mock", "--cwd"])
        .arg(cwd.path())
        .arg("--continue");
    let mut resumed = PtyProcess::spawn_command(command, home.path()).unwrap();
    let mut output = Vec::new();
    assert_screen_has_text(
        &resumed,
        &mut output,
        "◷",
        "the saved alarm returns to the dock",
    );
    resumed.write(b"/schedule\r").unwrap();
    wait_for_screen(
        &resumed,
        &mut output,
        |screen| {
            screen.contains("Search alarms")
                && screen.contains("a1 ·")
                && screen.contains("Check the build")
        },
        "Schedule lists the saved alarm after resume",
    );
    resumed.write(b"\x1b").unwrap();
    arm_idle_exit(&mut resumed, &mut output);
    assert_eq!(
        resumed.wait_for_exit(Duration::from_secs(5)).code(),
        Some(130)
    );
}

fn set_schedule_fixture_alarm(process: &mut PtyProcess, output: &mut Vec<u8>) {
    process
        .write(
            b"external alarm {\"action\":\"set\",\"in_minutes\":10,\"note\":\"Check the build\"}\r",
        )
        .unwrap();
    wait_for_screen(
        process,
        output,
        |screen| {
            screen
                .lines()
                .any(|line| line.contains("◷") && line.contains("Check the build"))
                && screen.contains("Message Orca")
        },
        "the scripted alarm call adds a dock row and the turn ends",
    );
}

fn complete_setup(home: &std::path::Path, cwd: &std::path::Path) {
    let mut process = PtyProcess::spawn_without_prompt(home, cwd).unwrap();
    let mut output = Vec::new();
    accept_new_workspace(&mut process, &mut output);
    arm_idle_exit(&mut process, &mut output);
    assert_eq!(
        process.wait_for_exit(Duration::from_secs(5)).code(),
        Some(130)
    );
    process.close_io_and_join();
}

fn launch_resume_picker(home: &std::path::Path, cwd: &std::path::Path) -> PtyProcess {
    let mut command = Command::new(env!("CARGO_BIN_EXE_orca"));
    command
        .args(["--provider", "mock", "--cwd"])
        .arg(cwd)
        .arg("--resume");
    PtyProcess::spawn_command(command, home).unwrap()
}

#[test]
fn tui_launch_resume_empty_catalog_leaves_the_welcome_composer_ready() {
    let home = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    complete_setup(home.path(), cwd.path());
    let mut process = launch_resume_picker(home.path(), cwd.path());
    let mut output = Vec::new();
    assert_screen_shows(
        &process,
        &mut output,
        "Message Orca",
        "empty catalog welcome composer",
    );
    process.write(b"welcome composer prompt\r").unwrap();
    assert_screen_shows(
        &process,
        &mut output,
        ASSISTANT_SENTINEL,
        "welcome composer accepted a prompt",
    );
    arm_idle_exit(&mut process, &mut output);
    assert_eq!(
        process.wait_for_exit(Duration::from_secs(5)).code(),
        Some(130)
    );
    process.close_io_and_join();
}

#[test]
fn tui_launch_resume_finds_the_current_project_and_resumes_the_confirmed_id() {
    let home = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    complete_setup(home.path(), cwd.path());
    let workspace = cwd.path();
    let catalog = home.path().join("sessions");
    std::fs::create_dir_all(&catalog).unwrap();
    let mut selected = String::new();
    for index in 0..21 {
        let (path, title) = if index == 0 {
            (workspace, "Chosen project session")
        } else {
            (
                std::path::Path::new("/other-project"),
                "Other project session",
            )
        };
        let meta = orca_runtime::history::create_meta(path, "deepseek", None, title);
        let id = meta.session_id.clone();
        let mut record = serde_json::to_value(meta).unwrap();
        record["type"] = serde_json::json!("session.meta");
        let path = catalog.join(format!("session-{index:02}-{id}.jsonl"));
        std::fs::write(&path, format!("{record}\n")).unwrap();
        let file = File::options().write(true).open(path).unwrap();
        file.set_modified(
            std::time::SystemTime::now() - Duration::from_secs((22 - index) as u64 * 60),
        )
        .unwrap();
        if index == 0 {
            selected = id;
        }
    }
    let mut process = launch_resume_picker(home.path(), cwd.path());
    let mut output = Vec::new();
    assert_screen_shows(
        &process,
        &mut output,
        "Chosen project session",
        "current project session below the first catalog page",
    );
    process.write(b"\r").unwrap();
    assert_screen_shows(
        &process,
        &mut output,
        "Resumed saved conversation.",
        "resume completed",
    );
    process.write(b"/status\r").unwrap();
    assert_screen_shows(
        &process,
        &mut output,
        &selected,
        "the confirmed session ID was resumed",
    );
    process.write(&[0x1b]).unwrap();
    wait_for_screen(
        &process,
        &mut output,
        |screen| !screen.contains("Usage & status"),
        "status surface did not close",
    );
    arm_idle_exit(&mut process, &mut output);
    assert_eq!(
        process.wait_for_exit(Duration::from_secs(5)).code(),
        Some(130)
    );
    process.close_io_and_join();
}

#[test]
fn tui_saved_mcp_server_changes_only_the_next_conversations_offered_tools() {
    let home = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let mut process = PtyProcess::spawn_without_prompt(home.path(), cwd.path()).unwrap();
    let mut output = Vec::new();
    accept_new_workspace(&mut process, &mut output);
    let history = home.path().join("sessions");
    let offered = |process: &mut PtyProcess, output: &mut Vec<u8>| {
        let start = output.len();
        process.write(b"mock_offered_tools\r").unwrap();
        receive_until_after(
            process,
            output,
            "Mock offered tools:",
            start,
            Duration::from_secs(10),
            "provider did not report the offered tools",
        );
    };
    offered(&mut process, &mut output);
    assert!(!session_contains(&history, "mcp__docs__search"));

    let server = home.path().join("docs.sh");
    std::fs::write(&server, r#"while IFS= read -r line; do
  id=${line#*'"id":'}
  id=${id%%,*}
  case "$line" in
    *'"method":"initialize"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":"2024-11-05","capabilities":{},"serverInfo":{"name":"docs","version":"1"}}}\n' "$id" ;;
    *'"method":"tools/list"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"tools":[{"name":"search","inputSchema":{"type":"object"}}]}}\n' "$id" ;;
  esac
done
"#).unwrap();
    std::fs::write(
        home.path().join("config.toml"),
        format!(
            "[[mcp_servers]]\nname = 'docs'\ndisabled = true\ncommand = '/bin/sh'\nargs = [{:?}]\n",
            server.to_string_lossy()
        ),
    )
    .unwrap();
    process.write(b"/mcp\r").unwrap();
    assert_screen_shows(&process, &mut output, "docs", "saved docs server");
    process.write(&[5]).unwrap();
    assert_screen_shows(
        &process,
        &mut output,
        "Takes effect in new sessions.",
        "MCP save notice",
    );
    process.write(&[0x1b]).unwrap();
    wait_for_screen(
        &process,
        &mut output,
        |screen| !screen.contains("Takes effect in new sessions."),
        "MCP surface did not close",
    );
    offered(&mut process, &mut output);
    assert!(!session_contains(&history, "mcp__docs__search"));

    process.write(b"/new\r").unwrap();
    wait_for_screen(
        &process,
        &mut output,
        |screen| {
            screen.contains("Started a new conversation.")
                && screen.contains("Message Orca")
                && !screen.contains("mock_offered_tools")
        },
        "new conversation started and composer ready",
    );
    process.write(b"/mcp\r").unwrap();
    assert_screen_shows(
        &process,
        &mut output,
        "connected",
        "new conversation's docs connection",
    );
    process.write(&[0x1b]).unwrap();
    wait_for_screen(
        &process,
        &mut output,
        |screen| !screen.contains("Add a server"),
        "MCP surface did not close",
    );
    offered(&mut process, &mut output);
    let deadline = Instant::now() + Duration::from_secs(10);
    while !session_contains(&history, "mcp__docs__search") {
        assert!(
            Instant::now() < deadline,
            "docs search was missing from the next conversation's request"
        );
        std::thread::sleep(Duration::from_millis(25));
    }
    arm_idle_exit(&mut process, &mut output);
    assert_eq!(
        process.wait_for_exit(Duration::from_secs(5)).code(),
        Some(130)
    );
    process.close_io_and_join();
}

struct PtyProcess {
    child: Option<Child>,
    writer: Option<File>,
    reader: Option<JoinHandle<()>>,
    output_rx: Receiver<Vec<u8>>,
    /// Stops the reader, which then closes its end of the terminal.
    stop_reading: Arc<AtomicBool>,
}

impl PtyProcess {
    fn spawn(home: &std::path::Path, cwd: &std::path::Path) -> io::Result<Self> {
        Self::spawn_with_prompt(home, cwd, PROMPT)
    }

    fn spawn_with_prompt(
        home: &std::path::Path,
        cwd: &std::path::Path,
        prompt: &str,
    ) -> io::Result<Self> {
        Self::spawn_with_history_and_model(home, cwd, None, None, prompt)
    }

    fn spawn_with_model_and_prompt(
        home: &std::path::Path,
        cwd: &std::path::Path,
        model: &str,
        prompt: &str,
    ) -> io::Result<Self> {
        Self::spawn_with_history_and_model(home, cwd, None, Some(model), prompt)
    }

    fn spawn_resumed(
        home: &std::path::Path,
        cwd: &std::path::Path,
        selector: &str,
        prompt: &str,
    ) -> io::Result<Self> {
        Self::spawn_with_history(home, cwd, Some(selector), prompt)
    }

    /// `orca --resume selector` in `cwd` with no prompt.
    fn spawn_resumed_without_prompt(
        home: &std::path::Path,
        cwd: &std::path::Path,
        selector: &str,
    ) -> io::Result<Self> {
        let mut command = Command::new(env!("CARGO_BIN_EXE_orca"));
        command.args(["--provider", "mock", "--cwd"]).arg(cwd);
        command.args(["--resume", selector]);
        Self::spawn_command(command, home)
    }

    fn spawn_with_history(
        home: &std::path::Path,
        cwd: &std::path::Path,
        resume: Option<&str>,
        prompt: &str,
    ) -> io::Result<Self> {
        Self::spawn_with_history_and_model(home, cwd, resume, None, prompt)
    }

    fn spawn_with_history_and_model(
        home: &std::path::Path,
        cwd: &std::path::Path,
        resume: Option<&str>,
        model: Option<&str>,
        prompt: &str,
    ) -> io::Result<Self> {
        let mut command = Command::new(env!("CARGO_BIN_EXE_orca"));
        command.args(["--provider", "mock", "--cwd"]).arg(cwd);
        if let Some(model) = model {
            command.args(["--model", model]);
        }
        if let Some(selector) = resume {
            command.args(["--resume", selector]);
        }
        command.arg(prompt);
        Self::spawn_command(command, home)
    }

    /// `orca` in `cwd` with no prompt, as a user opens it.
    fn spawn_without_prompt(home: &std::path::Path, cwd: &std::path::Path) -> io::Result<Self> {
        let mut command = Command::new(env!("CARGO_BIN_EXE_orca"));
        command.args(["--provider", "mock", "--cwd"]).arg(cwd);
        Self::spawn_command(command, home)
    }

    /// Runs `command` on a terminal of its own, with `home` as its ORCA_HOME.
    fn spawn_command(mut command: Command, home: &std::path::Path) -> io::Result<Self> {
        let (master, slave) = open_pty(120, 40)?;
        let stdout = duplicate_fd(&slave)?;
        let stderr = duplicate_fd(&slave)?;
        let writer = File::from(duplicate_fd(&master)?);
        let mut terminal_reader = File::from(master);
        let stdin = File::from(slave);

        let child = command
            .env("ORCA_HOME", home)
            .env("ORCA_API_KEY", "pty-test-key")
            .env("TERM", "xterm-256color")
            .stdin(Stdio::from(stdin))
            .stdout(Stdio::from(File::from(stdout)))
            .stderr(Stdio::from(File::from(stderr)))
            .spawn()?;

        let (output_tx, output_rx) = mpsc::channel();
        let stop_reading = Arc::new(AtomicBool::new(false));
        let reader = std::thread::spawn({
            let stop_reading = Arc::clone(&stop_reading);
            move || {
                let mut buffer = [0_u8; 4096];
                // It waits for output a little at a time, so that `hang_up`
                // can stop it while the TUI still runs.
                while !stop_reading.load(Ordering::SeqCst) {
                    if !readable(&terminal_reader, Duration::from_millis(25)) {
                        continue;
                    }
                    match terminal_reader.read(&mut buffer) {
                        Ok(0) => break,
                        Ok(read) => {
                            if output_tx.send(buffer[..read].to_vec()).is_err() {
                                break;
                            }
                        }
                        Err(error) if error.raw_os_error() == Some(libc::EIO) => break,
                        Err(error) => panic!("read TUI PTY: {error}"),
                    }
                }
            }
        });

        Ok(Self {
            child: Some(child),
            writer: Some(writer),
            reader: Some(reader),
            output_rx,
            stop_reading,
        })
    }

    fn pid(&self) -> u32 {
        self.child.as_ref().expect("PTY child remains owned").id()
    }

    fn sigterm(&self) {
        self.signal(libc::SIGTERM);
    }

    /// Sends `signal` to the TUI, as `kill` does.
    fn signal(&self, signal: libc::c_int) {
        let pid = libc::pid_t::try_from(self.pid()).expect("the TUI's pid");
        assert_eq!(
            unsafe { libc::kill(pid, signal) },
            0,
            "send signal {signal} to the TUI"
        );
    }

    fn resize(&mut self, cols: u16, rows: u16) -> io::Result<()> {
        let master = self.writer.as_ref().ok_or(io::ErrorKind::BrokenPipe)?;
        let size = libc::winsize {
            ws_row: rows,
            ws_col: cols,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        if unsafe { libc::ioctl(master.as_raw_fd(), libc::TIOCSWINSZ, &size) } == -1 {
            return Err(io::Error::last_os_error());
        }
        // The TUI uses the slave for I/O without acquiring it as a
        // controlling terminal, so the resize needs an explicit wakeup.
        let pid = libc::pid_t::try_from(self.pid()).expect("the TUI's pid");
        if unsafe { libc::kill(pid, libc::SIGWINCH) } == -1 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    fn write(&mut self, bytes: &[u8]) -> io::Result<()> {
        let writer = self
            .writer
            .as_mut()
            .ok_or_else(|| io::Error::new(io::ErrorKind::BrokenPipe, "PTY writer is closed"))?;
        writer.write_all(bytes)?;
        writer.flush()
    }

    fn receive_output(&self, timeout: Duration) -> Option<Vec<u8>> {
        self.output_rx.recv_timeout(timeout).ok()
    }

    fn drain_output(&self, output: &mut Vec<u8>) {
        output.extend(self.output_rx.try_iter().flatten());
    }

    fn wait_for_exit(&mut self, timeout: Duration) -> ExitStatus {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(status) = self
                .child
                .as_mut()
                .expect("PTY child remains owned")
                .try_wait()
                .expect("poll TUI process")
            {
                return status;
            }
            assert!(
                Instant::now() < deadline,
                "TUI did not exit within {timeout:?}"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        self.child
            .as_mut()
            .expect("PTY child remains owned")
            .try_wait()
    }

    fn close_io_and_join(&mut self) {
        self.writer.take();
        if let Some(reader) = self.reader.take() {
            reader.join().expect("join PTY reader");
        }
    }

    /// Closes the terminal from this end while the TUI runs, as closing its
    /// window does: stops reading it and closes every descriptor of the
    /// PTY's master, so the TUI's reads end and its writes fail. What it
    /// writes from then on is lost.
    fn hang_up(&mut self) {
        self.stop_reading.store(true, Ordering::SeqCst);
        self.writer.take();
        if let Some(reader) = self.reader.take() {
            reader.join().expect("join PTY reader");
        }
    }
}

impl Drop for PtyProcess {
    fn drop(&mut self) {
        if let Some(child) = self.child.as_mut() {
            match child.try_wait() {
                Ok(Some(_)) => {}
                Ok(None) | Err(_) => {
                    let _ = child.kill();
                    let _ = child.wait();
                }
            }
        }
        self.child.take();
        self.writer.take();
        if let Some(reader) = self.reader.take() {
            let _ = reader.join();
        }
    }
}

fn arm_idle_exit(process: &mut PtyProcess, output: &mut Vec<u8>) {
    cancel_running_turn_and_exit(process, output);
}

fn cancel_running_turn_and_exit(process: &mut PtyProcess, output: &mut Vec<u8>) {
    const IDLE_EXIT_NOTICE: &str = "Press Ctrl+C again to quit.";

    process.drain_output(output);
    let notice_start = output.len();
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if send_ctrl_c_or_observe_idle_exit(process, "interrupt the running turn or arm idle exit")
        {
            return;
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        assert!(
            !remaining.is_zero(),
            "TUI did not settle the cancelled turn within 5s; output={}",
            String::from_utf8_lossy(output)
        );
        if let Some(chunk) = process.receive_output(remaining.min(Duration::from_millis(250))) {
            output.extend_from_slice(&chunk);
        }
        process.drain_output(output);
        if let Some(status) = process.try_wait().expect("poll cancelled TUI exit") {
            assert_eq!(
                status.code(),
                Some(130),
                "cancelled TUI exited with {status}"
            );
            return;
        }
        if contains_rendered_text(&output[notice_start..], IDLE_EXIT_NOTICE) {
            break;
        }
    }
    await_idle_ctrl_c_exit(process);
}

fn send_ctrl_c_or_observe_idle_exit(process: &mut PtyProcess, action: &str) -> bool {
    match process.write(&[0x03]) {
        Ok(()) => false,
        Err(error) => {
            let status = process.wait_for_exit(Duration::from_secs(1));
            assert_eq!(
                status.code(),
                Some(130),
                "{action} failed with {error}; TUI exited with {status}"
            );
            true
        }
    }
}

fn await_idle_ctrl_c_exit(process: &mut PtyProcess) {
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        match process.write(&[0x03]) {
            Ok(()) => {}
            Err(error) => {
                if let Some(status) = process.try_wait().expect("poll idle Ctrl-C exit") {
                    assert_eq!(
                        status.code(),
                        Some(130),
                        "idle Ctrl-C closed the PTY with {error}, but TUI exited with {status}"
                    );
                    return;
                }
            }
        }
        if let Some(status) = process.try_wait().expect("poll idle Ctrl-C exit") {
            assert_eq!(status.code(), Some(130), "TUI exited with {status}");
            return;
        }
        assert!(
            Instant::now() < deadline,
            "TUI did not consume idle Ctrl-C within 2s"
        );
        std::thread::sleep(Duration::from_millis(25));
    }
}

/// Accepts the review of a new workspace. A TUI launched in a fresh
/// ORCA_HOME shows it before it runs anything, a prompt given on the command
/// line included.
fn accept_new_workspace(process: &mut PtyProcess, output: &mut Vec<u8>) {
    receive_until(
        process,
        output,
        "review this workspace security boundary",
        Duration::from_secs(20),
        "TUI did not ask to review the new workspace",
    );
    process.write(b"\r").expect("trust the workspace");
}

fn receive_until(
    process: &PtyProcess,
    output: &mut Vec<u8>,
    expected: &str,
    timeout: Duration,
    failure: &str,
) {
    let deadline = Instant::now() + timeout;
    while !contains_rendered_text(output, expected) {
        let remaining = deadline.saturating_duration_since(Instant::now());
        assert!(
            !remaining.is_zero(),
            "{failure}; output={}",
            String::from_utf8_lossy(output)
        );
        if let Some(chunk) = process.receive_output(remaining.min(Duration::from_millis(250))) {
            output.extend_from_slice(&chunk);
        }
    }
}

fn receive_until_after(
    process: &PtyProcess,
    output: &mut Vec<u8>,
    expected: &str,
    start: usize,
    timeout: Duration,
    failure: &str,
) {
    let deadline = Instant::now() + timeout;
    while !contains_rendered_text(&output[start..], expected) {
        let remaining = deadline.saturating_duration_since(Instant::now());
        assert!(
            !remaining.is_zero(),
            "{failure}; output={}",
            String::from_utf8_lossy(output)
        );
        if let Some(chunk) = process.receive_output(remaining.min(Duration::from_millis(250))) {
            output.extend_from_slice(&chunk);
        }
    }
}

fn contains_rendered_text(output: &[u8], expected: &str) -> bool {
    let rendered = String::from_utf8_lossy(output);
    let mut cursor = 0;
    for token in expected.split_whitespace() {
        let Some(offset) = rendered[cursor..].find(token) else {
            return false;
        };
        cursor += offset + token.len();
    }
    true
}

fn count_history_files(root: &std::path::Path) -> usize {
    let Ok(entries) = std::fs::read_dir(root) else {
        return 0;
    };
    entries
        .filter_map(Result::ok)
        .map(|entry| {
            let path = entry.path();
            if path.is_dir() {
                count_history_files(&path)
            } else if path.extension().is_some_and(|ext| ext == "jsonl") {
                1
            } else {
                0
            }
        })
        .sum()
}

fn open_pty(columns: u16, rows: u16) -> io::Result<(OwnedFd, OwnedFd)> {
    let mut master = -1;
    let mut slave = -1;
    let mut size = libc::winsize {
        ws_row: rows,
        ws_col: columns,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    let result = unsafe {
        libc::openpty(
            &mut master,
            &mut slave,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut size,
        )
    };
    if result != 0 {
        return Err(io::Error::last_os_error());
    }
    let (master, slave) = unsafe { (OwnedFd::from_raw_fd(master), OwnedFd::from_raw_fd(slave)) };
    // Tests spawn their TUIs in parallel: an inheritable PTY would leak into
    // every other test's child, and a detached subagent worker outliving that
    // child would hold this terminal open so its reader never saw EOF. Keep
    // close-on-exec duplicates and let the inheritable originals close; each
    // child still gets its own terminal, which spawning puts on fds 0-2.
    Ok((duplicate_fd(&master)?, duplicate_fd(&slave)?))
}

/// Whether `file` has something to read, or has reached its end, within
/// `timeout`.
fn readable(file: &File, timeout: Duration) -> bool {
    let mut poll = libc::pollfd {
        fd: file.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    let timeout = libc::c_int::try_from(timeout.as_millis()).unwrap_or(libc::c_int::MAX);
    unsafe { libc::poll(&mut poll, 1, timeout) > 0 }
}

fn duplicate_fd(fd: &OwnedFd) -> io::Result<OwnedFd> {
    // `try_clone` duplicates with close-on-exec.
    fd.try_clone()
}

#[test]
fn tui_running_slash_menu_closes_without_interrupting_and_opens_status() {
    let home = tempfile::tempdir().expect("temporary ORCA_HOME");
    let cwd = tempfile::tempdir().expect("temporary workspace");
    let release = cwd.path().join("release");
    let mut process = PtyProcess::spawn_with_prompt(
        home.path(),
        cwd.path(),
        &format!("mock_stream_release_marker {}", release.display()),
    )
    .expect("spawn TUI in PTY");
    let mut output = Vec::new();
    accept_new_workspace(&mut process, &mut output);
    let running = |screen: &str| {
        screen
            .lines()
            .any(|line| line.contains("Running ") && line.contains("Esc interrupt"))
    };
    wait_for_screen(
        &process,
        &mut output,
        running,
        "the mock turn did not start",
    );

    process.write(b"/sta").expect("type the status prefix");
    wait_for_screen(
        &process,
        &mut output,
        |screen| screen.contains("/status") && screen.contains("Show session status"),
        "the running slash menu did not show /status",
    );

    process.write(b"\x1b").expect("dismiss the slash menu");
    wait_for_screen(
        &process,
        &mut output,
        |screen| {
            !screen.contains("Show session status") && screen.contains("/sta") && running(screen)
        },
        "Esc did not leave the draft and the running turn on screen",
    );

    process
        .write(b"\x15/sta")
        .expect("replace the draft with the status prefix");
    assert_screen_has_text(
        &process,
        &mut output,
        "Show session status",
        "the menu did not reopen",
    );
    process
        .write(b"\r")
        .expect("accept the highlighted status command");
    let status_open =
        |screen: &str| screen.contains("Usage & status") && screen.contains("Endpoint");
    wait_for_screen(
        &process,
        &mut output,
        status_open,
        "highlighted /status did not open the Status tab",
    );
    process.write(b"\x1b").expect("close the Status tab");
    wait_for_screen(
        &process,
        &mut output,
        |screen| !status_open(screen) && running(screen),
        "the held turn was lost after closing Status",
    );
    process
        .write(b"/status \r")
        .expect("submit typed /status with the menu closed");
    wait_for_screen(
        &process,
        &mut output,
        status_open,
        "typed /status did not open the same tab",
    );

    cancel_running_turn_and_exit(&mut process, &mut output);
    let status = process.wait_for_exit(Duration::from_secs(5));
    process.close_io_and_join();
    assert_eq!(status.code(), Some(130), "TUI exited with {status}");
}

#[test]
fn tui_console_saved_agent_preview_shows_a_completed_tool_once() {
    use orca_core::conversation::{Message, RawToolCall};
    use orca_runtime::history::{SessionWriter, create_meta};

    let (mut process, mut output, home, cwd) = surface_terminal(None);
    resize_console_wide(&mut process, &mut output);
    let previous_home = orca_core::home::current_test_orca_home();
    orca_core::home::install_test_orca_home(Some(home.path().to_path_buf()));
    let workspace = cwd.path().canonicalize().unwrap();
    let parent = create_meta(&workspace, "mock", None, "Preview parent");
    let mut child = create_meta(&workspace, "mock", None, "Preview saved agent");
    child.parent_id = Some(parent.session_id.clone());
    drop(SessionWriter::start_from_meta(parent).unwrap());
    let mut writer = SessionWriter::start_from_meta(child).unwrap();
    writer.enter_turn(orca_core::thread_identity::TurnId::new());
    writer
        .append_message(&Message::Assistant {
            cut_short: None,
            content: None,
            reasoning_content: None,
            tool_calls: vec![RawToolCall {
                id: "preview-call".into(),
                function_name: "read_file".into(),
                arguments: r#"{"path":"preview-proof.txt"}"#.into(),
            }],
            pinned: false,
        })
        .unwrap();
    writer
        .append_message(&Message::Tool {
            tool_call_id: "preview-call".into(),
            content: "The saved tool result".into(),
            images: Vec::new(),
            terminal: None,
            pinned: false,
        })
        .unwrap();
    drop(writer);
    orca_core::home::install_test_orca_home(previous_home);

    process.write(b"\x14").unwrap();
    assert_screen_has_text(&process, &mut output, "Threads", "console opened");
    process.write(b"/resume Preview parent\r").unwrap();
    wait_for_screen(
        &process,
        &mut output,
        |screen| screen.contains("1 matches") && !screen.contains("Searching…"),
        "the parent conversation search finishes",
    );
    process.write(b"\x1b[B").unwrap();
    let agent_in_overview = |line: &str| {
        line.chars()
            .skip(113)
            .collect::<String>()
            .contains("Preview saved agent")
    };
    let overview = wait_for_screen(
        &process,
        &mut output,
        |screen| screen.lines().any(agent_in_overview),
        "the parent preview did not list its saved agent in Overview",
    );
    let row = overview.lines().position(agent_in_overview).unwrap() + 1;
    process
        .write(format!("\x1b[<0;116;{row}M\x1b[<0;116;{row}m").as_bytes())
        .unwrap();
    let preview = wait_for_screen(
        &process,
        &mut output,
        |screen| {
            screen.contains("Preview · Agent conversation, read only")
                && screen.contains("preview-proof.txt")
        },
        "the saved agent preview did not show the tool row",
    );
    assert_eq!(preview.matches("preview-proof.txt").count(), 1, "{preview}");
    assert!(
        !preview.contains("Previous assistant requested tools"),
        "{preview}"
    );

    process.write(b"\x1b").unwrap();
    wait_for_screen(
        &process,
        &mut output,
        |screen| !screen.contains("Preview · Agent conversation, read only"),
        "Esc did not close the saved agent preview",
    );
    arm_idle_exit(&mut process, &mut output);
    assert_eq!(
        process.wait_for_exit(Duration::from_secs(5)).code(),
        Some(130)
    );
}

const ALARMS_PAUSE_ON_LEAVING: &str =
    "1 alarm of the previous conversation pauses until it is resumed.";
const ALARM_PAUSES_ON_EXIT: &str = "1 alarm pauses until this conversation is resumed.";

fn first_alarm_fixture_session(dir: &std::path::Path) -> std::path::PathBuf {
    fn find_session(dir: &std::path::Path) -> Option<std::path::PathBuf> {
        std::fs::read_dir(dir).unwrap().flatten().find_map(|entry| {
            let path = entry.path();
            if path.is_dir() {
                find_session(&path)
            } else {
                path.extension()
                    .is_some_and(|ext| ext == "jsonl")
                    .then_some(path)
            }
        })
    }
    find_session(&dir.join("sessions")).expect("the fixture recorded its first conversation")
}

fn alarm_fixture_session_id(path: &std::path::Path) -> String {
    let contents = std::fs::read_to_string(path).unwrap();
    let meta: serde_json::Value = serde_json::from_str(contents.lines().next().unwrap()).unwrap();
    assert_eq!(meta["type"], "session.meta");
    meta["session_id"].as_str().unwrap().to_owned()
}

fn resume_delivers_an_overdue_alarm_after_the_history(at_launch: bool) {
    const SEED: &str = "Overdue alarm history seed";
    const RESUMED: &str = "Resumed saved conversation.";
    const WAKE: &str = "Alarm due";
    let home = tempfile::tempdir().unwrap();
    let cwd = record_a_conversation(home.path(), SEED);
    let path = first_alarm_fixture_session(home.path());
    let id = alarm_fixture_session_id(&path);
    let mut file = File::options().append(true).open(path).unwrap();
    writeln!(file, r#"{{"type":"runtime.alarms.snapshot","ignorable":true,"version":1,"next_id":2,"alarms":[{{"id":"a1","note":"Check the overdue build","set_at_ms":0,"due_at_ms":60000}}]}}"#).unwrap();
    drop(file);

    let mut output = Vec::new();
    let mut process = if at_launch {
        PtyProcess::spawn_resumed_without_prompt(home.path(), cwd.path(), &id).unwrap()
    } else {
        let mut process = PtyProcess::spawn_without_prompt(home.path(), cwd.path()).unwrap();
        assert_screen_has_text(&process, &mut output, "Message Orca", "composer ready");
        process.write(b"/resume\r").unwrap();
        assert_screen_has_text(
            &process,
            &mut output,
            "Sessions · this project",
            "the saved conversations picker opened",
        );
        process.write(b"\x14").unwrap();
        wait_for_screen(
            &process,
            &mut output,
            |screen| {
                screen
                    .lines()
                    .any(|line| line.trim_start().starts_with('›') && line.contains(SEED))
            },
            "the saved conversation is ready to select",
        );
        process.write(b"\r").unwrap();
        process
    };
    let screen = wait_for_screen(
        &process,
        &mut output,
        |screen| {
            screen.matches(ASSISTANT_SENTINEL).count() >= 2 && !screen.contains("Esc interrupt")
        },
        "the saved reply and the completed alarm wake reply are visible",
    );
    assert_eq!(screen.matches(WAKE).count(), 1, "{screen}");
    let saved_reply = screen.find(ASSISTANT_SENTINEL).unwrap();
    let resumed = screen.find(RESUMED).unwrap();
    let wake = screen.find(WAKE).unwrap();
    assert!(saved_reply < resumed && resumed < wake, "{screen}");
    assert!(wake < screen.rfind(ASSISTANT_SENTINEL).unwrap(), "{screen}");
    arm_idle_exit(&mut process, &mut output);
    assert_eq!(
        process.wait_for_exit(Duration::from_secs(5)).code(),
        Some(130)
    );
}

#[test]
fn tui_resume_delivers_an_overdue_alarm_after_the_history() {
    resume_delivers_an_overdue_alarm_after_the_history(false);
}

#[test]
fn tui_launch_resume_delivers_an_overdue_alarm_after_the_history() {
    resume_delivers_an_overdue_alarm_after_the_history(true);
}

fn assert_leaving_alarm_pause_notice(process: &PtyProcess, output: &mut Vec<u8>, receipt: &str) {
    assert_screen_has_text(process, output, receipt, "the conversation switched");
    let screen = wait_for_screen(
        process,
        output,
        |screen| screen.contains(ALARMS_PAUSE_ON_LEAVING),
        "the new view must say the previous conversation's alarm pauses",
    );
    assert_eq!(
        screen.matches(ALARMS_PAUSE_ON_LEAVING).count(),
        1,
        "{screen}"
    );
    assert!(
        screen.find(receipt).unwrap() < screen.find(ALARMS_PAUSE_ON_LEAVING).unwrap(),
        "{screen}"
    );
    assert!(!screen.contains('◷'), "{screen}");
}

fn leave_fixture_alarm_pending(process: &mut PtyProcess, output: &mut Vec<u8>) {
    set_schedule_fixture_alarm(process, output);
    wait_for_screen(
        process,
        output,
        |screen| {
            screen.contains("Mock completed after tool execution.")
                && !screen.contains("Esc interrupt")
        },
        "the alarm-setting turn finished before switching conversations",
    );
}

#[test]
fn tui_leaving_a_conversation_says_its_alarms_pause() {
    let (mut process, mut output, _home, _cwd) = surface_terminal(None);
    leave_fixture_alarm_pending(&mut process, &mut output);
    process.write(b"/new\r").unwrap();
    assert_leaving_alarm_pause_notice(&process, &mut output, "Started a new conversation.");
    arm_idle_exit(&mut process, &mut output);
    assert_eq!(
        process.wait_for_exit(Duration::from_secs(5)).code(),
        Some(130)
    );
}

#[test]
fn tui_leaving_a_conversation_on_fork_says_its_alarms_pause() {
    let (mut process, mut output, _home, _cwd) = surface_terminal(None);
    leave_fixture_alarm_pending(&mut process, &mut output);
    process.write(b"/fork Alarm fork\r").unwrap();
    assert_leaving_alarm_pause_notice(&process, &mut output, "Forked saved conversation.");
    arm_idle_exit(&mut process, &mut output);
    assert_eq!(
        process.wait_for_exit(Duration::from_secs(5)).code(),
        Some(130)
    );
}

#[test]
fn tui_leaving_a_conversation_through_threads_says_its_alarms_pause() {
    const TITLE: &str = "Alarm switch destination";
    let (mut process, mut output, home, cwd) = surface_terminal(None);
    leave_fixture_alarm_pending(&mut process, &mut output);
    resize_console_wide(&mut process, &mut output);

    let workspace = cwd.path().canonicalize().unwrap();
    let meta = orca_runtime::history::create_meta(&workspace, "mock", None, TITLE);
    let path = home
        .path()
        .join("sessions")
        .join(format!("{}.jsonl", meta.session_id));
    let mut record = serde_json::to_value(meta).unwrap();
    record["type"] = serde_json::json!("session.meta");
    std::fs::write(path, format!("{record}\n")).unwrap();

    process.write(b"\x14").unwrap();
    assert_screen_has_text(&process, &mut output, "Threads", "console opened");
    process
        .write(format!("/resume {TITLE}\r").as_bytes())
        .unwrap();
    wait_for_screen(
        &process,
        &mut output,
        |screen| screen.contains("1 matches") && !screen.contains("Searching…"),
        "the alarm destination search finishes",
    );
    process.write(b"\x1b[B").unwrap();
    let preview = wait_for_screen(
        &process,
        &mut output,
        |screen| screen.contains("Preview · Enter to switch") && screen.contains(TITLE),
        "Threads previews the matching conversation",
    );
    assert!(!preview.contains(ALARMS_PAUSE_ON_LEAVING), "{preview}");
    process.write(b"\r").unwrap();
    assert_leaving_alarm_pause_notice(&process, &mut output, "Resumed saved conversation.");
    arm_idle_exit(&mut process, &mut output);
    assert_eq!(
        process.wait_for_exit(Duration::from_secs(5)).code(),
        Some(130)
    );
}

fn assert_exit_alarm_pause_notice(process: &mut PtyProcess, output: &mut Vec<u8>, id: &str) {
    process.close_io_and_join();
    process.drain_output(output);
    let rendered = String::from_utf8_lossy(output);
    let hint = rendered
        .find(&format!("orca --resume {id}"))
        .unwrap_or_else(|| panic!("resume hint must name main ({id})"));
    assert_eq!(
        rendered.matches(ALARM_PAUSES_ON_EXIT).count(),
        1,
        "quit must print a single alarm pause line"
    );
    assert!(hint < rendered.find(ALARM_PAUSES_ON_EXIT).unwrap());
    assert!(!rendered.contains(ALARMS_PAUSE_ON_LEAVING));
}

#[test]
fn tui_quitting_from_side_says_mains_alarm_pauses() {
    let (mut process, mut output, home, _cwd) = surface_terminal(None);
    leave_fixture_alarm_pending(&mut process, &mut output);
    let id = alarm_fixture_session_id(&first_alarm_fixture_session(home.path()));
    process.write(b"/side\r").unwrap();
    let side = wait_for_screen(
        &process,
        &mut output,
        |screen| {
            screen.contains("Inherited conversation context.") && screen.contains("Ctrl+/ back")
        },
        "Side is on screen",
    );
    assert!(!side.contains(ALARMS_PAUSE_ON_LEAVING), "{side}");
    // Ctrl+C closes Side. SIGTERM quits with that view still open.
    process.sigterm();
    assert_eq!(
        process.wait_for_exit(Duration::from_secs(5)).code(),
        Some(143)
    );
    assert_exit_alarm_pause_notice(&mut process, &mut output, &id);
}

#[test]
fn tui_quitting_from_an_agent_says_mains_alarm_pauses() {
    let (mut process, mut output, home, _cwd) = surface_terminal(None);
    leave_fixture_alarm_pending(&mut process, &mut output);
    let id = alarm_fixture_session_id(&first_alarm_fixture_session(home.path()));
    process.write(b"subagent sync mock_usage\r").unwrap();
    wait_for_screen(
        &process,
        &mut output,
        |screen| screen.contains("Agent completed: mock_usage") && screen.contains("Message Orca"),
        "main finished delegating",
    );
    process.write(b"/agents\r").unwrap();
    wait_for_screen(
        &process,
        &mut output,
        |screen| screen.contains("Tasks Workspace") && screen.contains("mock_usage"),
        "agent row is ready",
    );
    process.write(b"\r").unwrap();
    let agent = wait_for_screen(
        &process,
        &mut output,
        |screen| {
            screen.contains("This agent has finished. Its conversation is read-only.")
                && screen.contains("Main is idle · Esc return")
        },
        "the agent's conversation is on screen",
    );
    assert!(!agent.contains(ALARMS_PAUSE_ON_LEAVING), "{agent}");
    arm_idle_exit(&mut process, &mut output);
    assert_eq!(
        process.wait_for_exit(Duration::from_secs(5)).code(),
        Some(130)
    );
    assert_exit_alarm_pause_notice(&mut process, &mut output, &id);
}
