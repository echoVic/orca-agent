use std::io::{self, Read};
use std::path::PathBuf;

use base64::Engine;

use orca_core::approval_types::ApprovalMode;
use orca_core::config::file::{ConfigOverrides, parse_approval_mode_value};
use orca_core::config::{HistoryMode, OutputFormat, ProviderKind, RunConfig};

use crate::subagent::SubagentRequest;
use crate::subagent_async_worker::{self, AsyncSubagentWorkerInput, AsyncSubagentWorktree};

use super::config::{DesktopNotifications, RunConfigRequest, build_run_config};
use super::exec::resolve_history_mode;

const MAX_WORKER_API_KEY_BYTES: u64 = 64 * 1024;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ProtocolMode {
    Server,
    Acp,
}

#[derive(Clone, Debug)]
pub struct ProtocolLaunchRequest {
    pub app_version: String,
    pub mode: ProtocolMode,
    pub has_command: bool,
    pub prompt: Vec<String>,
    pub cwd: Option<PathBuf>,
    pub provider: ProviderKind,
    pub model: Option<String>,
    pub api_key: Option<String>,
    pub base_url: Option<String>,
}

#[derive(Clone, Debug)]
pub struct InteractiveLaunchRequest {
    pub app_version: String,
    pub resume: Option<String>,
    pub fork: Option<String>,
    pub continue_latest: bool,
    pub session_picker: bool,
    pub cwd: Option<PathBuf>,
    pub model: Option<String>,
    pub mode: Option<String>,
    pub api_key: Option<String>,
    pub base_url: Option<String>,
    pub provider: ProviderKind,
    pub prompt: Vec<String>,
}

#[derive(Clone, Debug)]
pub struct SubagentWorkerLaunchRequest {
    pub app_version: String,
    pub cwd: PathBuf,
    pub child_cwd: PathBuf,
    pub provider: ProviderKind,
    pub model: Option<String>,
    pub api_key: Option<String>,
    pub api_key_stdin: bool,
    pub base_url: Option<String>,
    pub session_id: String,
    pub agent_id: String,
    pub subagent_depth: u32,
    pub request_json: String,
    pub worktree_repo_root: Option<PathBuf>,
    pub worktree_path: Option<PathBuf>,
    pub permission_response_public_key: String,
    pub child_turn_id: String,
    pub activity_start_precommitted: bool,
    pub headless_exec: bool,
}

pub fn prepare_interactive(request: InteractiveLaunchRequest) -> Result<RunConfig, String> {
    let mut config = prepare_interactive_with_default(request, ApprovalMode::FullAuto)?;
    config.alarms.interactive = true;
    Ok(config)
}

/// A daemon owns shared sessions and retains the non-TUI default policy.
pub fn prepare_daemon(request: InteractiveLaunchRequest) -> Result<RunConfig, String> {
    prepare_interactive_with_default(request, ApprovalMode::default())
}

fn prepare_interactive_with_default(
    request: InteractiveLaunchRequest,
    default_approval_mode: ApprovalMode,
) -> Result<RunConfig, String> {
    let resume_like = request.resume.is_some() as u8
        + request.fork.is_some() as u8
        + request.continue_latest as u8;
    if resume_like > 1 {
        return Err("--resume, --fork, and --continue are mutually exclusive".to_string());
    }
    let cwd = request
        .cwd
        .clone()
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_default());
    let mode = request
        .mode
        .as_deref()
        .map(parse_approval_mode_value)
        .transpose()?;
    let history_mode = resolve_history_mode(
        request.resume,
        request.fork,
        request.continue_latest,
        None,
        HistoryMode::Record,
    );
    let mut config_request = RunConfigRequest::new(request.app_version, cwd.clone());
    config_request.runtime_cwd = Some(cwd);
    config_request.prompt = request.prompt.join(" ");
    config_request.output_format = OutputFormat::Text;
    config_request.provider = request.provider;
    config_request.history_mode = history_mode;
    config_request.show_session_picker = request.session_picker;
    config_request.default_approval_mode = default_approval_mode;
    config_request.overrides = ConfigOverrides {
        model: request.model,
        mode,
        api_key: request.api_key,
        base_url: request.base_url,
        reasoning_effort: None,
    };
    let mut config = build_run_config(config_request)?;
    config.computer_use.interactive = true;
    Ok(config)
}

pub fn run_protocol(request: ProtocolLaunchRequest) -> i32 {
    if let Err(error) = validate_protocol_request(&request) {
        eprintln!("orca: {error}");
        return 1;
    }
    let cwd = request
        .cwd
        .clone()
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_default());
    let mut config_request = RunConfigRequest::new(request.app_version, cwd.clone());
    config_request.runtime_cwd = Some(cwd);
    config_request.output_format = OutputFormat::Jsonl;
    config_request.provider = request.provider;
    config_request.history_mode = HistoryMode::Record;
    config_request.desktop_notifications = DesktopNotifications::Disabled;
    config_request.overrides = ConfigOverrides {
        model: request.model,
        mode: None,
        api_key: request.api_key,
        base_url: request.base_url,
        reasoning_effort: None,
    };
    let config = match build_run_config(config_request) {
        Ok(config) => config,
        Err(error) => {
            eprintln!("orca: {error}");
            return 1;
        }
    };
    match request.mode {
        ProtocolMode::Server => {
            crate::server::run(crate::server::ServerConfig { run_config: config })
        }
        ProtocolMode::Acp => run_acp(config),
    }
}

fn run_acp(config: RunConfig) -> i32 {
    let host = match crate::runtime_host::RuntimeHost::start() {
        Ok(host) => host,
        Err(error) => {
            eprintln!("orca: failed to start runtime host: {error}");
            return 1;
        }
    };
    let exit_code = crate::acp::run_with_surface_host(host.surface_handle(), config);
    drop(host);
    exit_code
}

pub fn run_subagent_worker(request: SubagentWorkerLaunchRequest) -> i32 {
    let stdin = io::stdin();
    run_subagent_worker_with_reader(request, stdin)
}

fn run_subagent_worker_with_reader(request: SubagentWorkerLaunchRequest, reader: impl Read) -> i32 {
    let subagent_request: SubagentRequest = match serde_json::from_str(&request.request_json) {
        Ok(request) => request,
        Err(error) => {
            eprintln!("orca: invalid subagent worker request JSON: {error}");
            return 1;
        }
    };
    let api_key =
        match resolve_worker_api_key_from_reader(request.api_key, request.api_key_stdin, reader) {
            Ok(api_key) => api_key,
            Err(error) => {
                eprintln!("orca: {error}");
                return 1;
            }
        };
    let public_key_bytes = match base64::engine::general_purpose::STANDARD
        .decode(request.permission_response_public_key.as_bytes())
    {
        Ok(bytes) if bytes.len() == 32 => {
            let mut key = [0_u8; 32];
            key.copy_from_slice(&bytes);
            key
        }
        _ => {
            eprintln!("orca: invalid detached permission response public key");
            return 1;
        }
    };
    let child_turn_id =
        match orca_core::thread_identity::TurnId::parse(request.child_turn_id.clone()) {
            Ok(turn_id) => turn_id,
            Err(error) => {
                eprintln!("orca: invalid detached child turn id: {error}");
                return 1;
            }
        };
    let worktree = match validate_worktree_pair(request.worktree_repo_root, request.worktree_path) {
        Ok(worktree) => worktree,
        Err(error) => {
            eprintln!("orca: {error}");
            return 1;
        }
    };
    let mut config_request = RunConfigRequest::new(request.app_version, request.cwd.clone());
    config_request.runtime_cwd = Some(request.cwd.clone());
    config_request.output_format = OutputFormat::Jsonl;
    config_request.provider = request.provider;
    config_request.history_mode = HistoryMode::Disabled;
    config_request.desktop_notifications = DesktopNotifications::Disabled;
    config_request.overrides = ConfigOverrides {
        model: request.model,
        mode: None,
        api_key,
        base_url: request.base_url,
        reasoning_effort: None,
    };
    let mut config = match build_run_config(config_request) {
        Ok(config) => config,
        Err(error) => {
            eprintln!("orca: {error}");
            return 1;
        }
    };
    if let Some(snapshot) = subagent_request.delegation.as_ref() {
        snapshot.apply_to(&mut config, subagent_request.model.clone());
    }
    config.tools.headless_exec = request.headless_exec;

    subagent_async_worker::run_async_subagent_worker(AsyncSubagentWorkerInput {
        config,
        cwd: request.cwd,
        child_cwd: request.child_cwd,
        task_session_id: request.session_id,
        agent_id: request.agent_id,
        request: subagent_request,
        child_depth: request.subagent_depth,
        worktree,
        permission_response_public_key: public_key_bytes,
        child_turn_id,
        activity_start_precommitted: request.activity_start_precommitted,
    })
}

fn validate_protocol_request(request: &ProtocolLaunchRequest) -> Result<(), String> {
    if request.has_command || !request.prompt.is_empty() {
        let mode = match request.mode {
            ProtocolMode::Server => "server",
            ProtocolMode::Acp => "acp",
        };
        return Err(format!(
            "--mode={mode} cannot be combined with a subcommand or prompt"
        ));
    }
    Ok(())
}

fn validate_worktree_pair(
    repo_root: Option<PathBuf>,
    path: Option<PathBuf>,
) -> Result<Option<AsyncSubagentWorktree>, String> {
    match (repo_root, path) {
        (Some(repo_root), Some(path)) => Ok(Some(AsyncSubagentWorktree { repo_root, path })),
        (None, None) => Ok(None),
        _ => Err("--worktree-repo-root and --worktree-path must be provided together".to_string()),
    }
}

fn resolve_worker_api_key_from_reader(
    api_key_arg: Option<String>,
    api_key_stdin: bool,
    reader: impl Read,
) -> Result<Option<String>, String> {
    if !api_key_stdin {
        return Ok(api_key_arg);
    }
    if api_key_arg.is_some() {
        return Err("--api-key and --api-key-stdin cannot be used together".to_string());
    }
    let mut api_key = String::new();
    reader
        .take(MAX_WORKER_API_KEY_BYTES + 1)
        .read_to_string(&mut api_key)
        .map_err(|error| format!("failed to read worker credential from stdin: {error}"))?;
    if api_key.len() as u64 > MAX_WORKER_API_KEY_BYTES {
        return Err("worker credential from stdin exceeds 64 KiB".to_string());
    }
    Ok(Some(api_key))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn protocol_launch_rejects_subcommands_and_prompts() {
        let request = ProtocolLaunchRequest {
            app_version: "0.2.55".to_string(),
            mode: ProtocolMode::Server,
            has_command: true,
            prompt: Vec::new(),
            cwd: None,
            provider: ProviderKind::Mock,
            model: None,
            api_key: None,
            base_url: None,
        };
        assert_eq!(
            validate_protocol_request(&request).unwrap_err(),
            "--mode=server cannot be combined with a subcommand or prompt"
        );
    }

    #[test]
    fn interactive_launch_rejects_multiple_resume_selectors() {
        let request = InteractiveLaunchRequest {
            app_version: "0.2.55".to_string(),
            resume: Some("one".to_string()),
            fork: Some("two".to_string()),
            continue_latest: false,
            session_picker: false,
            cwd: None,
            model: None,
            mode: None,
            api_key: None,
            base_url: None,
            provider: ProviderKind::Mock,
            prompt: Vec::new(),
        };
        assert_eq!(
            prepare_interactive(request).unwrap_err(),
            "--resume, --fork, and --continue are mutually exclusive"
        );
    }

    #[test]
    fn tui_launch_defaults_to_full_access_without_a_persisted_override() {
        let home = tempfile::tempdir().unwrap();
        let _home = crate::history::redirect_test_orca_home(home.path());
        let cwd = tempfile::tempdir().unwrap();
        let request = InteractiveLaunchRequest {
            app_version: "test".into(),
            resume: None,
            fork: None,
            continue_latest: false,
            session_picker: false,
            cwd: Some(cwd.path().into()),
            model: None,
            mode: None,
            api_key: Some("test-key".into()),
            base_url: None,
            provider: ProviderKind::Mock,
            prompt: Vec::new(),
        };
        let daemon = prepare_daemon(request.clone()).expect("daemon config");
        assert_eq!(daemon.approval_mode, ApprovalMode::AutoEdit);
        assert_eq!(
            daemon.execution_profile,
            orca_core::capability::ExecutionProfile::Workspace
        );
        assert_eq!(daemon.startup_approval_mode, None);
        let config = prepare_interactive(request.clone()).expect("interactive config");
        assert_eq!(
            config.approval_mode,
            orca_core::approval_types::ApprovalMode::FullAuto
        );
        assert_eq!(
            config.execution_profile,
            orca_core::capability::ExecutionProfile::TrustedHost
        );
        assert_eq!(config.startup_approval_mode, None);
        assert!(!home.path().join("config.toml").exists());

        for mode in ["suggest", "auto-edit", "plan"] {
            std::fs::write(
                home.path().join("config.toml"),
                format!("mode = \"{mode}\"\n"),
            )
            .unwrap();
            let configured = prepare_interactive(request.clone()).expect("configured TUI");
            assert_eq!(configured.approval_mode.as_str(), mode);
            assert_eq!(configured.startup_approval_mode, None);
        }
        for mode in ["suggest", "auto-edit", "plan"] {
            let explicit = prepare_interactive(InteractiveLaunchRequest {
                mode: Some(mode.into()),
                ..request.clone()
            })
            .expect("explicit TUI mode");
            assert_eq!(explicit.approval_mode.as_str(), mode);
            assert_eq!(explicit.startup_approval_mode, Some(explicit.approval_mode));
        }
        let explicit = prepare_interactive(InteractiveLaunchRequest {
            mode: Some("full-auto".into()),
            ..request
        })
        .expect("explicit Full Access");
        assert_eq!(
            explicit.approval_mode,
            orca_core::approval_types::ApprovalMode::FullAuto
        );
        assert_eq!(
            explicit.startup_approval_mode,
            Some(orca_core::approval_types::ApprovalMode::FullAuto)
        );
    }

    #[test]
    fn interactive_launch_preserves_requested_cwd() {
        let cwd = tempfile::tempdir().expect("temporary workspace");
        let request = InteractiveLaunchRequest {
            app_version: "0.2.55".to_string(),
            resume: None,
            fork: None,
            continue_latest: false,
            session_picker: false,
            cwd: Some(cwd.path().to_path_buf()),
            model: None,
            mode: None,
            api_key: Some("test-key".to_string()),
            base_url: None,
            provider: ProviderKind::Mock,
            prompt: vec!["hello".to_string()],
        };

        let config = prepare_interactive(request).expect("interactive config");
        assert_eq!(config.cwd.as_deref(), Some(cwd.path()));
    }

    #[test]
    fn alarm_is_enabled_only_by_the_interactive_launch() {
        let home = tempfile::tempdir().unwrap();
        let _home = crate::history::redirect_test_orca_home(home.path());
        let cwd = tempfile::tempdir().expect("temporary workspace");
        let request = InteractiveLaunchRequest {
            app_version: "0.2.55".to_string(),
            resume: None,
            fork: None,
            continue_latest: false,
            session_picker: false,
            cwd: Some(cwd.path().to_path_buf()),
            model: None,
            mode: None,
            api_key: Some("test-key".to_string()),
            base_url: None,
            provider: ProviderKind::Mock,
            prompt: vec!["hello".to_string()],
        };

        let daemon = prepare_daemon(request.clone()).expect("daemon config");
        assert!(!daemon.alarms.interactive);
        let config = prepare_interactive(request).expect("interactive config");
        assert!(config.computer_use.interactive);
        assert!(config.alarms.interactive);
    }

    #[test]
    fn subagent_worker_requires_complete_worktree_identity() {
        assert!(validate_worktree_pair(Some(PathBuf::from("repo")), None).is_err());
        assert!(validate_worktree_pair(None, Some(PathBuf::from("tree"))).is_err());
        assert!(validate_worktree_pair(None, None).unwrap().is_none());
    }
}
