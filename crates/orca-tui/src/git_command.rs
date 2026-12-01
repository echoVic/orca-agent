use std::io;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::Duration;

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
    orca_tools::process::prepare_non_interactive_command(&mut command);
    let (child, process_job, _receipt) =
        orca_tools::process::spawn_user_trusted(command, label, workspace)?;
    let output = orca_tools::process::wait_for_child_output_with_timeout_or_cancel_and_limit(
        child,
        process_job,
        timeout,
        || false,
        limit,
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
        output_omitted,
        stdout_omitted,
        stdout,
    })
}
