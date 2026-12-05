use std::io::{self, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

// Git's repository-local environment (git rev-parse --local-env-vars).
const GIT_LOCAL_ENV: &[&str] = &[
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_CONFIG",
    "GIT_CONFIG_PARAMETERS",
    "GIT_CONFIG_COUNT",
    "GIT_OBJECT_DIRECTORY",
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_IMPLICIT_WORK_TREE",
    "GIT_GRAFT_FILE",
    "GIT_INDEX_FILE",
    "GIT_NO_REPLACE_OBJECTS",
    "GIT_REPLACE_REF_BASE",
    "GIT_PREFIX",
    "GIT_SHALLOW_FILE",
    "GIT_COMMON_DIR",
];

#[derive(Debug)]
pub(crate) struct GitCommandResult {
    pub success: bool,
    pub exit_code: Option<i32>,
    pub timed_out: bool,
    pub cancelled: bool,
    pub output_omitted: bool,
    pub stdout_omitted: bool,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

pub(crate) fn run_git(
    workspace: &Path,
    args: &[&str],
    label: &'static str,
    timeout: Duration,
    limit: usize,
) -> io::Result<GitCommandResult> {
    run_git_with_index(workspace, args, label, timeout, limit, None)
}

pub(crate) fn run_git_with_index(
    workspace: &Path,
    args: &[&str],
    label: &'static str,
    timeout: Duration,
    limit: usize,
    index: Option<&Path>,
) -> io::Result<GitCommandResult> {
    run_git_read(workspace, args, label, timeout, limit, index, || false)
}

pub(crate) fn run_git_read(
    workspace: &Path,
    args: &[&str],
    label: &'static str,
    timeout: Duration,
    limit: usize,
    index: Option<&Path>,
    should_cancel: impl Fn() -> bool,
) -> io::Result<GitCommandResult> {
    let mut command = git_command(workspace, args);
    command.env("GIT_OPTIONAL_LOCKS", "0");
    if let Some(index) = index {
        set_git_index_file(&mut command, index)?;
    }
    orca_tools::process::prepare_non_interactive_command(&mut command);
    collect_output(
        orca_tools::process::spawn_user_trusted(command, label, workspace)?,
        timeout,
        limit,
        should_cancel,
    )
}

pub(crate) enum GitWrite<'a> {
    Stage(&'a [&'a str]),
    RestoreStaged(&'a [&'a str]),
    RemoveIndex(&'a [&'a str]),
    StoreBlob {
        path: Option<&'a str>,
        bytes: &'a [u8],
    },
    SetIndex {
        mode: &'a str,
        id: &'a str,
        path: &'a str,
        add: bool,
    },
    Commit {
        message: &'a str,
        reflog_action: Option<&'a str>,
    },
    Push {
        tip: &'a str,
        remote: &'a str,
        destination: &'a str,
    },
    SetUpstream {
        upstream: &'a str,
        branch: &'a str,
    },
}

pub(crate) fn run_git_write(
    workspace: &Path,
    operation: GitWrite<'_>,
    label: &'static str,
    timeout: Duration,
) -> io::Result<GitCommandResult> {
    run_git_write_with_index(workspace, operation, label, timeout, None)
}

pub(crate) fn run_git_write_with_index(
    workspace: &Path,
    operation: GitWrite<'_>,
    label: &'static str,
    timeout: Duration,
    index: Option<&Path>,
) -> io::Result<GitCommandResult> {
    run_git_write_inner(workspace, operation, label, timeout, index, || false)
}

pub(crate) fn run_git_write_controlled(
    workspace: &Path,
    operation: GitWrite<'_>,
    label: &'static str,
    timeout: Duration,
    should_cancel: impl Fn() -> bool,
) -> io::Result<GitCommandResult> {
    run_git_write_inner(workspace, operation, label, timeout, None, should_cancel)
}

fn run_git_write_inner(
    workspace: &Path,
    operation: GitWrite<'_>,
    label: &'static str,
    timeout: Duration,
    index: Option<&Path>,
    should_cancel: impl Fn() -> bool,
) -> io::Result<GitCommandResult> {
    let reflog_action = match operation {
        GitWrite::Commit { reflog_action, .. } => reflog_action,
        _ => None,
    };
    let pushing = matches!(operation, GitWrite::Push { .. });
    let argument;
    let mirror_config;
    let (args, input) = match operation {
        GitWrite::Stage(paths) => (
            [&["--literal-pathspecs", "add", "--"][..], paths].concat(),
            None,
        ),
        GitWrite::RestoreStaged(paths) => (
            [
                &["--literal-pathspecs", "restore", "--staged", "--"][..],
                paths,
            ]
            .concat(),
            None,
        ),
        // Remove exact index entries without descending into replacement directories.
        GitWrite::RemoveIndex(paths) => (
            [&["update-index", "--force-remove", "--"][..], paths].concat(),
            None,
        ),
        GitWrite::StoreBlob { path, bytes } => {
            argument = path.map(|path| format!("--path={path}"));
            (
                vec![
                    "hash-object",
                    "-w",
                    argument.as_deref().unwrap_or("--no-filters"),
                    "--stdin",
                ],
                Some(bytes),
            )
        }
        GitWrite::SetIndex {
            mode,
            id,
            path,
            add,
        } => {
            let mut args = vec!["update-index"];
            if add {
                args.push("--add");
            }
            argument = Some(format!("{mode},{id},{path}"));
            args.extend(["--cacheinfo", argument.as_deref().unwrap()]);
            (args, None)
        }
        GitWrite::Commit { message, .. } => (vec!["commit", "-F", "-"], Some(message.as_bytes())),
        GitWrite::Push {
            tip,
            remote,
            destination,
        } => {
            mirror_config = format!("remote.{remote}.mirror=false");
            let mut args = vec![
                "-c",
                "credential.interactive=false",
                "-c",
                &mirror_config,
                "push",
                "--porcelain",
                "--no-follow-tags",
                "--no-recurse-submodules",
                "--no-mirror",
            ];
            argument = Some(format!("{tip}:refs/heads/{destination}"));
            args.extend(["--", remote, argument.as_deref().unwrap()]);
            (args, None)
        }
        GitWrite::SetUpstream { upstream, branch } => {
            argument = Some(format!("--set-upstream-to={upstream}"));
            (
                vec!["branch", argument.as_deref().unwrap(), "--", branch],
                None,
            )
        }
    };
    let mut command = git_command(workspace, &args);
    if let Some(index) = index {
        set_git_index_file(&mut command, index)?;
    }
    command
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GCM_INTERACTIVE", "never")
        .stdin(if input.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        });
    if let Some(action) = reflog_action {
        command.env("GIT_REFLOG_ACTION", action);
    }
    if pushing {
        if std::env::var_os("GIT_SSH_COMMAND").is_none() && std::env::var_os("GIT_SSH").is_none() {
            let configured = run_git(
                workspace,
                &["config", "--get", "core.sshCommand"],
                label,
                Duration::from_secs(2),
                1024,
            )?;
            if configured.exit_code == Some(1) {
                command.env("GIT_SSH_COMMAND", "ssh -o BatchMode=yes");
            }
        }
        // Configured credential helpers can supply credentials without a prompt.
        command
            .env("LC_ALL", "C")
            .env("GIT_ASKPASS", "")
            .env("SSH_ASKPASS_REQUIRE", "never");
    }
    if should_cancel() {
        return Ok(GitCommandResult {
            success: false,
            exit_code: None,
            timed_out: false,
            cancelled: true,
            output_omitted: false,
            stdout_omitted: false,
            stdout: Vec::new(),
            stderr: Vec::new(),
        });
    }
    let started = Instant::now();
    let mut launched =
        orca_tools::process::spawn_user_trusted_without_terminal(command, label, workspace)?;
    let mut stdin_written = None;
    let (allow_eof, wait_to_close) = std::sync::mpsc::channel::<()>();
    let allow_eof = std::cell::Cell::new(Some(allow_eof));
    if let Some((input, mut stdin)) = input.zip(launched.0.stdin.take()) {
        let input = input.to_vec();
        let (report, written) = std::sync::mpsc::channel();
        stdin_written = Some(written);
        // Keep the pipe open until the collector confirms the completed write
        // is still within its deadline and has not been cancelled.
        if let Err(error) = std::thread::Builder::new()
            .name("orca-tui-git-stdin".into())
            .spawn(move || {
                let _ = report.send(stdin.write_all(&input));
                let _ = wait_to_close.recv();
                drop(stdin);
            })
        {
            orca_tools::process::terminate_child_tree(&mut launched.0, &launched.1);
            let _ = launched.0.wait();
            return Err(error);
        }
    }
    let stdin_result = std::cell::Cell::new(None);
    let output = collect_output(
        launched,
        timeout.saturating_sub(started.elapsed()),
        64 * 1024,
        || {
            if should_cancel() {
                return true;
            }
            if started.elapsed() < timeout
                && let Some(written) = &stdin_written
                && let Ok(result) = written.try_recv()
            {
                let allow = result.is_ok();
                stdin_result.set(Some(result));
                if allow && let Some(permit) = allow_eof.take() {
                    let _ = permit.send(());
                }
            }
            false
        },
    )?;
    drop(allow_eof.take());
    if output.success && !output.timed_out && !output.cancelled && stdin_written.is_some() {
        stdin_result.into_inner().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::BrokenPipe,
                "Git closed before reading its input.",
            )
        })??;
    }
    Ok(output)
}

fn git_command(workspace: &Path, args: &[&str]) -> Command {
    let mut command = Command::new("git");
    command
        .current_dir(workspace)
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for name in GIT_LOCAL_ENV {
        command.env_remove(name);
    }
    command
}

fn set_git_index_file(command: &mut Command, index: &Path) -> io::Result<()> {
    // Git for Windows can silently see an empty index with a verbatim path.
    #[cfg(windows)]
    let ordinary = index
        .to_str()
        .and_then(|path| orca_platform::fs::ordinary_windows_path(path).ok())
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "The repository path is too long or unusable by Git on Windows.",
            )
        })?;
    #[cfg(windows)]
    let index = Path::new(ordinary.as_ref());
    command.env("GIT_INDEX_FILE", index);
    Ok(())
}

fn collect_output(
    (child, process_job, _): (
        std::process::Child,
        orca_platform::process::ProcessJob,
        orca_core::capability::CapabilityReceipt,
    ),
    timeout: Duration,
    limit: usize,
    should_cancel: impl Fn() -> bool,
) -> io::Result<GitCommandResult> {
    let output = orca_tools::process::wait_for_background_child_output_or_cancel(
        child,
        process_job,
        timeout,
        limit,
        should_cancel,
    )?;
    let stdout_omitted = output.stdout_omitted_bytes > 0;
    let output_omitted = output.output_was_omitted();
    let mut stdout = output.stdout;
    if stdout_omitted {
        stdout.truncate(output.stdout_head_bytes);
    }
    Ok(GitCommandResult {
        success: output.status.success(),
        exit_code: output.status.code(),
        timed_out: output.timed_out,
        cancelled: output.termination == orca_tools::process::CommandTermination::Cancelled,
        output_omitted,
        stdout_omitted,
        stdout,
        stderr: output.stderr,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn init_write_fixture(path: &Path) -> bool {
        let run = |args: &[&str]| run_git(path, args, "test:git", Duration::from_secs(2), 4096);
        if !run(&["--version"]).is_ok_and(|output| output.success) {
            return false;
        }
        assert!(run(&["init", "-q"]).unwrap().success);
        true
    }

    #[test]
    fn git_reads_and_updates_a_canonical_index_copy() {
        let repo = tempfile::tempdir().unwrap();
        let workspace = repo.path().canonicalize().unwrap();
        let timeout = Duration::from_secs(5);
        let run = |args: &[&str], index: Option<&Path>| {
            let output =
                run_git_with_index(&workspace, args, "test:git", timeout, 4096, index).unwrap();
            assert!(output.success, "{args:?}: {output:?}");
            String::from_utf8(output.stdout).unwrap()
        };
        run(&["init", "-q"], None);
        std::fs::write(workspace.join("tracked.txt"), "tracked\n").unwrap();
        run(&["add", "--", "tracked.txt"], None);
        let git_dir = workspace.join(".git");
        let temporary = tempfile::tempdir_in(&git_dir).unwrap();
        let copy = temporary.path().join("index");
        std::fs::copy(git_dir.join("index"), &copy).unwrap();

        let ls_files = ["ls-files", "-s"];
        let tracked = run(&ls_files, Some(&copy));
        let (entry, path) = tracked
            .trim_end()
            .split_once('\t')
            .unwrap_or_else(|| panic!("Git did not list the tracked file: {tracked:?}"));
        assert_eq!(path, "tracked.txt");
        let id = entry.split_whitespace().nth(1).unwrap();
        let tree = run(&["write-tree"], Some(&copy));
        let tree = tree.trim();
        assert!(matches!(tree.len(), 40 | 64) && tree.bytes().all(|byte| byte.is_ascii_hexdigit()));

        let output = run_git_write_with_index(
            &workspace,
            GitWrite::SetIndex {
                mode: "100644",
                id,
                path: "added.txt",
                add: true,
            },
            "test:git-write",
            timeout,
            Some(&copy),
        )
        .unwrap();
        assert!(output.success, "{output:?}");
        let updated = run(&ls_files, Some(&copy));
        let added = format!("100644 {id} 0\tadded.txt");
        assert!(updated.lines().any(|line| line == added), "{updated:?}");
        assert_eq!(run(&ls_files, None), tracked);
    }

    #[cfg(windows)]
    #[test]
    fn git_index_environment_requires_an_ordinary_windows_path() {
        let mut command = Command::new("git");
        set_git_index_file(&mut command, Path::new(r"\\?\C:\work\.git\copy\index")).unwrap();
        assert_eq!(
            command.get_envs().next().unwrap(),
            (
                std::ffi::OsStr::new("GIT_INDEX_FILE"),
                Some(std::ffi::OsStr::new(r"C:\work\.git\copy\index"))
            )
        );

        let long_path = format!(r"\\?\C:\{}\.git\copy\index", "a".repeat(245));
        let error = set_git_index_file(&mut command, Path::new(&long_path)).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
    }

    #[test]
    fn git_write_returns_stderr() {
        let repo = tempfile::tempdir().unwrap();
        if !init_write_fixture(repo.path()) {
            return;
        }
        let output = run_git_write(
            repo.path(),
            GitWrite::Stage(&["missing-file"]),
            "test:git-write",
            Duration::from_secs(2),
        )
        .unwrap();
        assert!(!output.success && !output.timed_out);
        assert!(String::from_utf8_lossy(&output.stderr).contains("missing-file"));
    }

    #[cfg(unix)]
    #[test]
    fn git_push_uses_the_configured_ssh_wrapper() {
        const CHILD: &str = "ORCA_TEST_GIT_SSH";
        if let Some(workspace) = std::env::var_os(CHILD) {
            let output = run_git_write(
                Path::new(&workspace),
                GitWrite::Push {
                    tip: "HEAD",
                    remote: "ssh://example.invalid/repo",
                    destination: "main",
                },
                "test:git-write",
                Duration::from_secs(5),
            )
            .unwrap();
            assert!(
                String::from_utf8_lossy(&output.stderr).contains("Orca test SSH wrapper"),
                "{output:?}"
            );
            return;
        }
        let repo = tempfile::tempdir().unwrap();
        if !init_write_fixture(repo.path()) {
            return;
        }
        let wrapper = repo.path().join("test-ssh");
        make_test_program(&repo.path().join("ssh"), "#!/bin/sh\nexit 99\n");
        let path = std::env::join_paths(std::iter::once(repo.path().to_owned()).chain(
            std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()),
        ))
        .unwrap();
        make_test_program(
            &wrapper,
            "#!/bin/sh\necho Orca test SSH wrapper >&2\nexit 1\n",
        );
        let git = |args: &[&str]| {
            let output =
                run_git(repo.path(), args, "test:git", Duration::from_secs(2), 4096).unwrap();
            assert!(output.success, "{output:?}");
        };
        git(&[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.invalid",
            "-c",
            "commit.gpgsign=false",
            "-c",
            "core.hooksPath=.git/no-hooks",
            "commit",
            "--allow-empty",
            "-qm",
            "test",
        ]);
        for setting in ["GIT_SSH", "GIT_SSH_COMMAND", "core.sshCommand"] {
            let mut test = Command::new(std::env::current_exe().unwrap());
            test.args([
                "--exact",
                "git_command::tests::git_push_uses_the_configured_ssh_wrapper",
            ])
            .env(CHILD, repo.path())
            .env("PATH", &path)
            .env_remove("GIT_SSH")
            .env_remove("GIT_SSH_COMMAND")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_SSH_VARIANT", "simple");
            if setting == "core.sshCommand" {
                git(&["config", setting, wrapper.to_str().unwrap()]);
            } else {
                test.env(setting, &wrapper);
            }
            let output = test.output().unwrap();
            assert!(
                output.status.success(),
                "{setting}: {}",
                String::from_utf8_lossy(&output.stdout)
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn cancelling_during_ssh_config_lookup_does_not_launch_push() {
        const CHILD: &str = "ORCA_TEST_CANCEL_GIT_PUSH";
        if let Some(workspace) = std::env::var_os(CHILD) {
            let workspace = Path::new(&workspace);
            let output = run_git_write_controlled(
                workspace,
                GitWrite::Push {
                    tip: "HEAD",
                    remote: "origin",
                    destination: "main",
                },
                "test:git-write",
                Duration::from_secs(3),
                || workspace.join("lookup-finished").is_file(),
            )
            .unwrap();
            assert!(output.cancelled && !output.success);
            assert!(workspace.join("lookup-finished").is_file());
            return;
        }
        let repo = tempfile::tempdir().unwrap();
        make_test_program(
            &repo.path().join("git"),
            "#!/bin/sh\n[ \"$1\" = config ] || exit 98\n/bin/chmod -x \"$0\"\n: > lookup-finished\nexit 1\n",
        );
        let output = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "git_command::tests::cancelling_during_ssh_config_lookup_does_not_launch_push",
            ])
            .env(CHILD, repo.path())
            .env("PATH", repo.path())
            .env_remove("GIT_SSH")
            .env_remove("GIT_SSH_COMMAND")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stdout)
        );
    }

    #[cfg(unix)]
    #[test]
    fn git_stdin_requires_the_full_payload() {
        const CHILD: &str = "ORCA_TEST_GIT_STDIN";
        if let Some(workspace) = std::env::var_os(CHILD) {
            let workspace = Path::new(&workspace);
            let mode = std::env::var("ORCA_TEST_STDIN_MODE").unwrap();
            let timeout = if mode == "deadline" {
                Duration::from_secs(1)
            } else {
                Duration::from_secs(5)
            };
            let payload = vec![b'x'; 8 * 1024 * 1024];
            let result = run_git_write_controlled(
                workspace,
                GitWrite::StoreBlob {
                    path: None,
                    bytes: &payload,
                },
                "test:git-write",
                timeout,
                || {
                    if mode == "cancel-before-eof" && workspace.join("draining-input").is_file() {
                        let until = Instant::now() + Duration::from_millis(500);
                        while Instant::now() < until && !workspace.join("changed-index").is_file() {
                            std::thread::sleep(Duration::from_millis(10));
                        }
                        return true;
                    }
                    mode == "cancel" && workspace.join("reading-input").is_file()
                },
            );
            match mode.as_str() {
                "deadline" => assert!(result.unwrap().timed_out),
                "cancel" | "cancel-before-eof" => assert!(result.unwrap().cancelled),
                _ => assert!(result.is_err() || !result.unwrap().success),
            }
            assert_eq!(
                std::fs::read(workspace.join("index")).unwrap(),
                b"original index"
            );
            return;
        }
        let repo = tempfile::tempdir().unwrap();
        std::fs::write(repo.path().join("index"), b"original index").unwrap();
        for (mode, script) in [
            (
                "short",
                "#!/bin/sh\n/bin/dd bs=1 count=1 >/dev/null 2>&1\nexit 0\n",
            ),
            (
                "deadline",
                "#!/bin/sh\n/bin/dd bs=1 count=1 >/dev/null 2>&1\nexec /bin/sleep 20\n",
            ),
            (
                "cancel",
                "#!/bin/sh\n/bin/dd bs=1 count=1 >/dev/null 2>&1\n: > reading-input\nexec /bin/sleep 20\n",
            ),
            (
                "cancel-before-eof",
                "#!/bin/sh\n/bin/dd bs=1 count=1 >/dev/null 2>&1\n: > draining-input\n/bin/cat >/dev/null\nprintf changed > index\n: > changed-index\n",
            ),
        ] {
            make_test_program(&repo.path().join("git"), script);
            let output = Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "git_command::tests::git_stdin_requires_the_full_payload",
                ])
                .env(CHILD, repo.path())
                .env("PATH", repo.path())
                .env("ORCA_TEST_STDIN_MODE", mode)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{mode}: {}",
                String::from_utf8_lossy(&output.stdout)
            );
        }
    }

    #[cfg(unix)]
    fn make_test_program(path: &Path, script: &str) {
        use std::os::unix::fs::PermissionsExt;
        std::fs::write(path, script).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn git_write_has_no_controlling_terminal() {
        use std::fs::{File, Permissions};
        use std::os::fd::FromRawFd;
        use std::os::unix::{fs::PermissionsExt, process::CommandExt};

        const CHILD: &str = "ORCA_TEST_GIT_WRITE_TTY";
        if let Some(workspace) = std::env::var_os(CHILD) {
            assert!(File::open("/dev/tty").is_ok(), "test needs a terminal");
            let output = run_git_write(
                Path::new(&workspace),
                GitWrite::Commit {
                    message: "Test message",
                    reflog_action: None,
                },
                "test:git-write",
                Duration::from_secs(8),
            )
            .unwrap();
            assert!(!output.timed_out);
            assert!(
                String::from_utf8_lossy(&output.stderr).contains("No controlling terminal"),
                "{output:?}"
            );
            return;
        }
        let repo = tempfile::tempdir().unwrap();
        if !init_write_fixture(repo.path()) {
            return;
        }
        let askpass = repo.path().join("askpass");
        std::fs::write(
            &askpass,
            "#!/bin/sh\n[ \"$GIT_TERMINAL_PROMPT/$GCM_INTERACTIVE\" = 0/never ] || exit 8\n(: </dev/tty) 2>/dev/null && exit 9\necho 'No controlling terminal' >&2\nexit 7\n",
        ).unwrap();
        std::fs::set_permissions(&askpass, Permissions::from_mode(0o700)).unwrap();
        let hooks = repo.path().join(".git/tty-hooks");
        std::fs::create_dir(&hooks).unwrap();
        let hook = hooks.join("pre-commit");
        std::fs::write(&hook, "#!/bin/sh\nexec \"$GIT_ASKPASS\"\n").unwrap();
        std::fs::set_permissions(&hook, Permissions::from_mode(0o700)).unwrap();
        std::fs::write(repo.path().join("notes"), "staged\n").unwrap();
        for args in [
            &["config", "core.hooksPath", ".git/tty-hooks"][..],
            &["config", "user.name", "Orca Test"],
            &["config", "user.email", "orca@example.invalid"],
            &["config", "commit.gpgsign", "false"],
            &["add", "notes"],
        ] {
            assert!(
                run_git(repo.path(), args, "test:git", Duration::from_secs(2), 4096)
                    .unwrap()
                    .success
            );
        }
        let (mut master, mut slave) = (-1, -1);
        // SAFETY: the descriptors are initialized by openpty on success and owned below.
        assert_eq!(
            unsafe {
                libc::openpty(
                    &mut master,
                    &mut slave,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                )
            },
            0
        );
        let (_master, slave) = unsafe { (File::from_raw_fd(master), File::from_raw_fd(slave)) };
        let mut child = Command::new(std::env::current_exe().unwrap());
        child
            .args([
                "--exact",
                "git_command::tests::git_write_has_no_controlling_terminal",
            ])
            .env(CHILD, repo.path())
            .env("GIT_ASKPASS", askpass)
            .stdin(slave);
        // SAFETY: setsid and ioctl only set the test child's terminal session.
        unsafe {
            child.pre_exec(|| {
                if libc::setsid() == -1 || libc::ioctl(0, libc::TIOCSCTTY as _, 0) == -1 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let output = child.output().unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stdout)
        );
    }

    #[test]
    fn git_reads_the_workspace_when_orca_inherits_a_different_git_directory() {
        const CHILD: &str = "ORCA_TEST_GIT_WORKSPACE";
        const FIXTURE_CHILD: &str = "ORCA_TEST_GIT_FIXTURE";
        if let Some(workspace) = std::env::var_os(CHILD) {
            assert_eq!(
                crate::workspace_status::snapshot(Path::new(&workspace)).git,
                Some(crate::workspace_status::GitIdentity::Branch(
                    "workspace".into()
                ))
            );
            return;
        }
        let root = tempfile::tempdir().unwrap();
        let mut child = Command::new(std::env::current_exe().unwrap());
        child.args(["--exact", "git_command::tests::git_reads_the_workspace_when_orca_inherits_a_different_git_directory"]);
        if std::env::var_os(FIXTURE_CHILD).is_none() {
            child
                .env(FIXTURE_CHILD, "1")
                .env("GIT_DIR", root.path().join(".git"))
                .env("GIT_WORK_TREE", root.path());
        } else {
            let workspace = root.path().join("workspace");
            let other = root.path().join("other");
            for (path, branch) in [(&workspace, "workspace"), (&other, "other")] {
                std::fs::create_dir(path).unwrap();
                let mut init = Command::new("git");
                init.current_dir(path).args(["init", "-q", "-b", branch]);
                for name in GIT_LOCAL_ENV {
                    init.env_remove(name);
                }
                let output = init.output().unwrap();
                assert!(
                    output.status.success(),
                    "{}",
                    String::from_utf8_lossy(&output.stderr)
                );
            }
            child
                .env(CHILD, &workspace)
                .env("GIT_DIR", other.join(".git"))
                .env("GIT_WORK_TREE", &other);
        }
        let output = child.output().unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stdout)
        );
    }
}
