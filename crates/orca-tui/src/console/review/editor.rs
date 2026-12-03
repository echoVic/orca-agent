use std::ffi::OsString;
use std::path::Path;
use std::process::Command;

pub(crate) struct EditorCommand {
    command: Command,
    name: String,
}

impl EditorCommand {
    pub(super) fn new(workspace: &Path, path: &str, line: Option<usize>) -> Result<Self, String> {
        let setting = ["VISUAL", "EDITOR"]
            .into_iter()
            .filter_map(std::env::var_os)
            .find(|value| !value.to_string_lossy().trim().is_empty())
            .ok_or("Set $EDITOR to open files from Review.")?;
        let mut args = if Path::new(&setting).is_file() {
            vec![setting]
        } else if let Some(text) = setting.to_str() {
            shlex::split(text)
                .ok_or("Could not read the editor command. Check $VISUAL or $EDITOR.")?
                .into_iter()
                .map(OsString::from)
                .collect()
        } else {
            vec![setting]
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
        command.arg(workspace.join(path));
        Ok(Self { command, name })
    }

    pub(crate) fn name(&self) -> &str {
        &self.name
    }

    pub(crate) fn run(mut self) -> Result<(), String> {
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
        match self.command.status() {
            Ok(status) if status.success() => Ok(()),
            Ok(status) => Err(format!("Could not start {}: {status}", self.name)),
            Err(error) => Err(format!("Could not start {}: {error}", self.name)),
        }
    }
}
