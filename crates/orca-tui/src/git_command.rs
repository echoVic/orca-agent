use std::io::{self, Seek, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::Duration;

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
    let mut command = git_command(workspace, args);
    command.env("GIT_OPTIONAL_LOCKS", "0");
    orca_tools::process::prepare_non_interactive_command(&mut command);
    collect_output(
        orca_tools::process::spawn_user_trusted(command, label, workspace)?,
        timeout,
        limit,
    )
}

pub(crate) fn run_git_write(
    workspace: &Path,
    args: &[&str],
    label: &'static str,
    timeout: Duration,
) -> io::Result<GitCommandResult> {
    run_git_write_with_stdin(workspace, args, label, timeout, Stdio::null())
}

pub(crate) fn run_git_write_with_input(
    workspace: &Path,
    args: &[&str],
    label: &'static str,
    timeout: Duration,
    input: &[u8],
) -> io::Result<GitCommandResult> {
    // Stage the input before launch so a child that stops reading still obeys the deadline.
    let mut file = tempfile::tempfile()?;
    file.write_all(input)?;
    file.rewind()?;
    run_git_write_with_stdin(workspace, args, label, timeout, file.into())
}

fn run_git_write_with_stdin(
    workspace: &Path,
    args: &[&str],
    label: &'static str,
    timeout: Duration,
    stdin: Stdio,
) -> io::Result<GitCommandResult> {
    let mut command = git_command(workspace, args);
    command
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GCM_INTERACTIVE", "never")
        .stdin(stdin);
    collect_output(
        orca_tools::process::spawn_user_trusted_without_terminal(command, label, workspace)?,
        timeout,
        64 * 1024,
    )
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

fn collect_output(
    (child, process_job, _): (
        std::process::Child,
        orca_platform::process::ProcessJob,
        orca_core::capability::CapabilityReceipt,
    ),
    timeout: Duration,
    limit: usize,
) -> io::Result<GitCommandResult> {
    let output =
        orca_tools::process::wait_for_background_child_output(child, process_job, timeout, limit)?;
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
    fn git_write_returns_stderr() {
        let repo = tempfile::tempdir().unwrap();
        if !init_write_fixture(repo.path()) {
            return;
        }
        let output = run_git_write(
            repo.path(),
            &["add", "--", "missing-file"],
            "test:git-write",
            Duration::from_secs(2),
        )
        .unwrap();
        assert!(!output.success && !output.timed_out);
        assert!(String::from_utf8_lossy(&output.stderr).contains("missing-file"));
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
                &["-c", "alias.tty-probe=!\"$GIT_ASKPASS\"", "tty-probe"],
                "test:git-write",
                Duration::from_secs(2),
            )
            .unwrap();
            assert!(!output.timed_out);
            assert_eq!(output.exit_code, Some(7), "{output:?}");
            return;
        }
        let repo = tempfile::tempdir().unwrap();
        if !init_write_fixture(repo.path()) {
            return;
        }
        let askpass = repo.path().join("askpass");
        std::fs::write(
            &askpass,
            "#!/bin/sh\n[ \"$GIT_TERMINAL_PROMPT/$GCM_INTERACTIVE\" = 0/never ] || exit 8\n(: </dev/tty) 2>/dev/null || exit 7\nexit 0\n",
        )
        .unwrap();
        std::fs::set_permissions(&askpass, Permissions::from_mode(0o700)).unwrap();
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
