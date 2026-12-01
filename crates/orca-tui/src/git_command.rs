use std::io;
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
}

pub(crate) fn run_git(
    workspace: &Path,
    args: &[&str],
    label: &'static str,
    timeout: Duration,
    limit: usize,
) -> io::Result<GitCommandResult> {
    let mut command = Command::new("git");
    command
        .current_dir(workspace)
        .args(args)
        .env("GIT_OPTIONAL_LOCKS", "0")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for name in GIT_LOCAL_ENV {
        command.env_remove(name);
    }
    orca_tools::process::prepare_non_interactive_command(&mut command);
    let (child, process_job, _receipt) =
        orca_tools::process::spawn_user_trusted(command, label, workspace)?;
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
    })
}

#[cfg(test)]
mod tests {
    use super::*;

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
