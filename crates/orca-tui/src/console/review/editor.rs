use std::ffi::OsString;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;

pub(crate) struct EditorCommand {
    command: Command,
    name: String,
    path: PathBuf,
}

impl EditorCommand {
    pub(super) fn new(workspace: &Path, path: &str, line: Option<usize>) -> Result<Self, String> {
        let path = workspace.join(path);
        ensure_exists(&path)?;
        let setting = ["VISUAL", "EDITOR"]
            .into_iter()
            .filter_map(std::env::var_os)
            .find(|value| !value.to_string_lossy().trim().is_empty())
            .ok_or("Set $EDITOR to open files from Review.")?;
        Self::from_setting(workspace, path, line, setting)
    }

    fn from_setting(
        workspace: &Path,
        path: PathBuf,
        line: Option<usize>,
        setting: OsString,
    ) -> Result<Self, String> {
        let mut args = if Path::new(&setting).is_file() {
            vec![setting]
        } else {
            split_setting(setting)
                .ok_or("Could not read the editor command. Check $VISUAL or $EDITOR.")?
        }
        .into_iter();
        let program = args
            .next()
            .ok_or("Set $EDITOR to open files from Review.")?;
        let program_path = Path::new(&program);
        let name = program_path
            .file_name()
            .unwrap_or(&program)
            .to_string_lossy()
            .into_owned();
        let mut command = Command::new(&program);
        command.current_dir(workspace).args(args);
        let known = ["vi", "vim", "nvim", "nano", "emacs", "hx", "micro", "kak"];
        if let Some(line) = line
            && program_path
                .file_stem()
                .and_then(|name| name.to_str())
                .is_some_and(|name| known.contains(&name))
        {
            command.arg(format!("+{line}"));
        }
        let file_arg = path.as_path();
        #[cfg(windows)]
        let ordinary = file_arg
            .to_str()
            .and_then(|path| orca_platform::fs::ordinary_windows_path(path).ok());
        #[cfg(windows)]
        let file_arg = ordinary.as_deref().map_or(file_arg, Path::new);
        command.arg(file_arg);
        Ok(Self {
            command,
            name,
            path,
        })
    }

    pub(crate) fn name(&self) -> &str {
        &self.name
    }

    pub(crate) fn run(mut self) -> Result<(), String> {
        ensure_exists(&self.path)?;
        #[cfg(unix)]
        {
            use std::io::IsTerminal;
            use std::os::fd::AsFd;

            // The renderer captures its stderr. Give the editor a terminal for its stderr too.
            let output = std::io::stdout();
            if output.is_terminal()
                && !std::io::stderr().is_terminal()
                && let Ok(terminal) = output.as_fd().try_clone_to_owned()
            {
                self.command.stderr(terminal);
            }
        }
        match editor_status(&mut self.command) {
            Ok(status) if status.success() => Ok(()),
            Ok(status) => Err(format!("Could not start {}: {status}", self.name)),
            Err(error) => Err(format!("Could not start {}: {error}", self.name)),
        }
    }
}

#[cfg(not(unix))]
fn editor_status(command: &mut Command) -> std::io::Result<std::process::ExitStatus> {
    command.status()
}

#[cfg(unix)]
fn editor_status(command: &mut Command) -> std::io::Result<std::process::ExitStatus> {
    use std::io;
    use std::os::unix::process::ExitStatusExt;

    let child = command.spawn()?;
    let pid = child.id() as libc::pid_t;
    loop {
        let mut status = 0;
        // SAFETY: pid identifies our child and status is writable for waitpid.
        if unsafe { libc::waitpid(pid, &mut status, libc::WUNTRACED) } == -1 {
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(error);
        }
        if !libc::WIFSTOPPED(status) {
            return Ok(std::process::ExitStatus::from_raw(status));
        }
        // The shell still sees Orca's job running. Continue the editor and
        // any helpers in the same group so the terminal stays usable.
        // SAFETY: process group 0 targets the group Orca and its editor share.
        if unsafe { libc::kill(0, libc::SIGCONT) } == -1 {
            return Err(io::Error::last_os_error());
        }
    }
}

fn ensure_exists(path: &Path) -> Result<(), String> {
    match path.try_exists() {
        Ok(true) => Ok(()),
        Ok(false) => Err("This file was deleted.".into()),
        Err(error) => Err(format!("Could not open the file: {error}")),
    }
}

#[cfg(not(windows))]
fn split_setting(setting: OsString) -> Option<Vec<OsString>> {
    if let Some(text) = setting.to_str() {
        Some(
            shlex::split(text)?
                .into_iter()
                .map(OsString::from)
                .collect(),
        )
    } else {
        Some(vec![setting])
    }
}

#[cfg(windows)]
fn split_setting(setting: OsString) -> Option<Vec<OsString>> {
    crate::clipboard_image::split_windows_command_line(&setting)
}

#[cfg(windows)]
#[cfg(test)]
mod windows_tests {
    use super::*;

    #[test]
    fn editor_passes_ordinary_windows_file_paths_when_possible() {
        let long_path = format!(r"\\?\C:\{}\notes.txt", "a".repeat(250));
        for (path, expected) in [
            (r"\\?\C:\Work\notes.txt", r"C:\Work\notes.txt"),
            (
                r"\\?\UNC\server\share\Work\notes.txt",
                r"\\server\share\Work\notes.txt",
            ),
            (long_path.as_str(), long_path.as_str()),
        ] {
            let path = PathBuf::from(path);
            let editor = EditorCommand::from_setting(
                path.parent().unwrap(),
                path.clone(),
                Some(28),
                "vim.exe -f".into(),
            )
            .unwrap();
            assert_eq!(
                editor.command.get_args().collect::<Vec<_>>(),
                ["-f", "+28", expected]
            );
            assert_eq!(editor.path, path);
        }
    }

    #[test]
    fn editor_settings_split_windows_exe_paths_and_arguments() {
        for (setting, program, flag) in [
            (r"C:\Tools\vim.exe -f", r"C:\Tools\vim.exe", "-f"),
            (
                r#""C:\Program Files\Vim\vim.exe" "two words""#,
                r"C:\Program Files\Vim\vim.exe",
                "two words",
            ),
        ] {
            let root = Path::new(r"C:\Work");
            let editor =
                EditorCommand::from_setting(root, root.join("notes.txt"), Some(28), setting.into())
                    .unwrap();
            assert_eq!(editor.command.get_program(), program);
            let args: Vec<_> = editor.command.get_args().collect();
            assert_eq!(args, [flag, "+28", r"C:\Work\notes.txt"]);
        }
    }
}
