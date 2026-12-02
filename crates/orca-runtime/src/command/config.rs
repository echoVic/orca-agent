use std::path::{Component, Path, PathBuf};

use orca_core::approval_types::ApprovalMode;
use orca_core::config::file::{ConfigOverrides, FileConfig, load_effective_config};
use orca_core::config::{BudgetConfig, HistoryMode, OutputFormat, ProviderKind, RunConfig};
use orca_core::model::ModelSelection;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum DesktopNotifications {
    #[default]
    FromConfig,
    Disabled,
}

#[derive(Clone, Debug)]
pub struct RunConfigRequest {
    pub app_version: String,
    pub config_cwd: PathBuf,
    pub runtime_cwd: Option<PathBuf>,
    pub prompt: String,
    pub output_format: OutputFormat,
    pub provider: ProviderKind,
    pub verifier: Option<String>,
    pub history_mode: HistoryMode,
    pub show_session_picker: bool,
    pub budget: BudgetConfig,
    /// Launch-specific fallback; configured and explicitly selected modes take precedence.
    pub default_approval_mode: ApprovalMode,
    pub overrides: ConfigOverrides,
    pub desktop_notifications: DesktopNotifications,
}

impl RunConfigRequest {
    pub fn new(app_version: impl Into<String>, config_cwd: PathBuf) -> Self {
        Self {
            app_version: app_version.into(),
            config_cwd,
            runtime_cwd: None,
            prompt: String::new(),
            output_format: OutputFormat::Text,
            provider: ProviderKind::DeepSeek,
            verifier: None,
            history_mode: HistoryMode::Record,
            show_session_picker: false,
            budget: BudgetConfig::default(),
            default_approval_mode: ApprovalMode::default(),
            overrides: ConfigOverrides::default(),
            desktop_notifications: DesktopNotifications::FromConfig,
        }
    }
}

/// Load the user config and install its process-wide price overrides, including
/// for detached workers. InteractiveSession installs the same map for callers
/// that supply a RunConfig directly.
pub fn build_run_config(request: RunConfigRequest) -> Result<RunConfig, String> {
    let file = load_effective_config(&request.config_cwd, request.overrides.clone())?;
    let config = assemble_run_config(request, file)?;
    crate::pricing::book::set_user_overrides(crate::pricing::rates_from_overrides(
        &config.model.price_overrides(),
    ));
    Ok(config)
}

/// The working directory a run records. One named from where Orca was started
/// (`--cwd sub`, `--cwd ..`, `--cwd dir/`) is resolved against that directory
/// here, by name alone: a thread refuses a directory that is not absolute, or
/// that is spelled with `.`, `..` or a trailing separator.
fn absolute_runtime_cwd(cwd: PathBuf) -> PathBuf {
    let cwd = if cwd.is_absolute() {
        cwd
    } else {
        match std::env::current_dir() {
            Ok(start) => start.join(cwd),
            Err(_) => return cwd,
        }
    };
    let mut absolute = PathBuf::new();
    for component in cwd.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                absolute.pop();
            }
            named => absolute.push(named.as_os_str()),
        }
    }
    absolute
}

pub(crate) fn user_workflow_directory() -> Option<PathBuf> {
    let path = orca_core::config::folder_trust::config_dir()?.join("workflows");
    canonicalize_config_path(&std::path::absolute(path).ok()?).ok()
}

// The directory may be created later when the user saves their first workflow.
pub(crate) fn canonicalize_config_path(path: &Path) -> std::io::Result<PathBuf> {
    match path.canonicalize() {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            let Some((parent, name)) = path.parent().zip(path.file_name()) else {
                return Err(error);
            };
            Ok(canonicalize_config_path(parent)?.join(name))
        }
        result => result,
    }
}

pub(crate) fn accept_workspace(config: &mut RunConfig, cwd: &Path) -> std::io::Result<()> {
    config.tools.workspace_read_root = Some(cwd.canonicalize()?);
    Ok(())
}

pub(crate) fn inherit_workspace(
    config: &mut RunConfig,
    accepted: &RunConfig,
    cwd: &Path,
) -> std::io::Result<()> {
    let accepted_cwd = accepted
        .cwd
        .clone()
        .map_or_else(std::env::current_dir, Ok)?;
    if cwd == accepted_cwd
        && let Some(root) = &accepted.tools.workspace_read_root
    {
        config.tools.workspace_read_root = Some(root.clone());
    } else {
        accept_workspace(config, cwd)?;
    }
    config.cwd = Some(cwd.to_path_buf());
    config
        .workflows
        .user_directory
        .clone_from(&accepted.workflows.user_directory);
    Ok(())
}

pub fn assemble_run_config(
    request: RunConfigRequest,
    file: FileConfig,
) -> Result<RunConfig, String> {
    let approval_mode = file.mode.unwrap_or(request.default_approval_mode);
    let model = ModelSelection::parse_with_models(file.model.clone(), file.models.clone())?;
    let desktop_notifications = match request.desktop_notifications {
        DesktopNotifications::FromConfig => file.desktop_notifications,
        DesktopNotifications::Disabled => false,
    };

    Ok(RunConfig {
        app_version: request.app_version,
        prompt: request.prompt,
        cwd: request.runtime_cwd.map(absolute_runtime_cwd),
        output_format: request.output_format,
        approval_mode,
        startup_approval_mode: request.overrides.mode,
        execution_profile: orca_core::capability::ExecutionProfile::for_approval_mode(
            approval_mode,
        ),
        provider: request.provider,
        verifier: request.verifier,
        model,
        model_runtime: file.model_runtime,
        reasoning_effort: file.reasoning_effort,
        api_key: file.api_key,
        base_url: file.base_url,
        history_mode: request.history_mode,
        show_session_picker: request.show_session_picker,
        active_permission_profile: None,
        permission_profiles: file.permission_profiles,
        runtime_workspace_roots: None,
        permission_rules: file.permissions,
        additional_working_directories: Vec::new(),
        budget: {
            // CLI arguments take precedence over file configuration: the
            // request budget is the base and file values fill only the
            // dimensions the caller did not explicitly set.
            let mut budget = request.budget;
            if budget.max_turns.is_none() {
                budget.max_turns = file.budget.max_turns;
            }
            if budget.max_tool_calls.is_none() {
                budget.max_tool_calls = file.budget.max_tool_calls;
            }
            if budget.max_cost_usd_micros.is_none() {
                budget.max_cost_usd_micros = file.budget.max_cost_usd_micros;
            }
            if budget.max_wall_time_ms.is_none() {
                budget.max_wall_time_ms = file.budget.max_wall_time_ms;
            }
            budget.validate()?;
            budget
        },
        mcp_servers: file.mcp_servers,
        mcp_credentials_path: orca_core::config::mcp_credentials::mcp_credentials_path(),
        hooks: file.hooks,
        external_tools: orca_tools::external::load_default_external_tools(),
        subagents: file.subagents.normalized(),
        computer_use: file.computer_use,
        alarms: Default::default(),
        tools: file.tools.normalized(),
        workflows: orca_core::config::WorkflowConfig {
            user_directory: user_workflow_directory(),
            ..file.workflows.resolved()
        },
        theme: file.theme,
        vim_mode: file.vim_mode,
        vim_insert_escape: file.vim_insert_escape,
        update_check: file.update_check,
        pricing_refresh: file.pricing.refresh,
        desktop_notifications,
        terminal_notifications: file.terminal_notifications,
        auto_memory: file.auto_memory,
    })
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::path::PathBuf;

    use orca_core::approval_types::ApprovalMode;
    use orca_core::config::file::{ConfigOverrides, FileConfig};
    use orca_core::config::{HistoryMode, OutputFormat, ProviderKind};
    use orca_core::model::ModelDefinition;

    use super::*;

    #[test]
    fn build_run_config_installs_latest_user_prices_for_every_tracker() {
        crate::pricing::tests::with_isolated_user_overrides(|| {
            let home = orca_core::home::orca_home().expect("isolated ORCA_HOME");
            let cwd = tempfile::tempdir().unwrap();
            let model = "build-run-config-user-price-probe";
            std::fs::write(
                home.join("config.toml"),
                format!(
                    r#"
model = "{model}"
[pricing]
refresh = false
[models."{model}".pricing]
input_cache_miss = 1.0
input_cache_hit = 0.5
output = 2.0
"#
                ),
            )
            .unwrap();
            let config = build_run_config(RunConfigRequest::new("test", cwd.path().into()))
                .expect("build config without an interactive session");
            assert_eq!(config.model.as_deref(), Some(model));
            let mut tracker = crate::cost::CostTracker::new(Some(model))
                .with_clock(crate::pricing::rates::peak_instant);
            let totals = tracker.add_usage(orca_core::provider_types::Usage {
                input_tokens: 1_000_000,
                output_tokens: 1_000_000,
                cache_tokens: 500_000,
            });
            assert!(
                (totals.estimated_cost_usd - 2.75).abs() < 1e-12,
                "{totals:?}"
            );

            // Loading a newer user config replaces the process map, including removals.
            std::fs::write(home.join("config.toml"), "[pricing]\nrefresh = false\n").unwrap();
            build_run_config(RunConfigRequest::new("test", cwd.path().into())).unwrap();
            assert!(!crate::pricing::book::user_overrides().contains_key(model));
        });
    }

    #[test]
    fn missing_file_mode_defaults_to_auto_edit() {
        let request = RunConfigRequest::new("0.3.4", PathBuf::from("/workspace"));

        let config = assemble_run_config(request, FileConfig::default()).unwrap();

        assert_eq!(config.approval_mode, ApprovalMode::AutoEdit);
        assert_eq!(config.startup_approval_mode, None);
    }

    #[test]
    fn only_an_explicit_mode_is_reapplied_after_session_recovery() {
        let file = FileConfig {
            mode: Some(ApprovalMode::FullAuto),
            ..FileConfig::default()
        };
        let implicit = assemble_run_config(
            RunConfigRequest::new("test", PathBuf::from("/workspace")),
            file.clone(),
        )
        .unwrap();
        assert_eq!(implicit.startup_approval_mode, None);

        let mut request = RunConfigRequest::new("test", PathBuf::from("/workspace"));
        request.overrides.mode = Some(ApprovalMode::FullAuto);
        let explicit = assemble_run_config(request, file).unwrap();
        assert_eq!(explicit.startup_approval_mode, Some(ApprovalMode::FullAuto));
    }

    #[test]
    fn assembles_per_model_capabilities() {
        let model = "deepseek-v4.1-flash-expires-on-0910";
        let file = FileConfig {
            model: Some(model.to_string()),
            models: BTreeMap::from([(
                model.to_string(),
                ModelDefinition {
                    supports_images: Some(true),
                    ..ModelDefinition::default()
                },
            )]),
            ..FileConfig::default()
        };

        let config = assemble_run_config(
            RunConfigRequest::new("0.3.4", PathBuf::from("/workspace")),
            file,
        )
        .unwrap();

        assert_eq!(config.model.as_deref(), Some(model));
        assert!(config.model.supports_images(model));
    }

    #[test]
    fn assembles_retired_flash_alias_as_canonical_flash() {
        let file = FileConfig {
            model: Some(orca_core::model::LEGACY_VISION_MODEL.to_string()),
            ..FileConfig::default()
        };

        let config = assemble_run_config(
            RunConfigRequest::new("0.3.4", PathBuf::from("/workspace")),
            file,
        )
        .expect("assemble config");

        assert_eq!(config.model.as_deref(), Some(orca_core::model::FLASH_MODEL));
        assert!(config.model.supports_images(orca_core::model::FLASH_MODEL));
    }

    #[test]
    fn assembles_shared_run_config_without_losing_launch_fields() {
        let file = FileConfig {
            mode: Some(ApprovalMode::Plan),
            vim_insert_escape: Some(
                orca_core::config::VimInsertEscapeSequence::parse("jj").unwrap(),
            ),
            update_check: false,
            desktop_notifications: true,
            auto_memory: true,
            ..FileConfig::default()
        };
        let request = RunConfigRequest {
            app_version: "9.8.7".to_string(),
            config_cwd: PathBuf::from("/config-root"),
            runtime_cwd: Some(std::env::temp_dir().join("runtime-root")),
            prompt: "inspect".to_string(),
            output_format: OutputFormat::Jsonl,
            provider: ProviderKind::Mock,
            verifier: Some("cargo test".to_string()),
            history_mode: HistoryMode::Resume("latest".to_string()),
            show_session_picker: true,
            budget: BudgetConfig {
                max_cost_usd_micros: Some(2_500_000),
                ..BudgetConfig::default()
            },
            default_approval_mode: ApprovalMode::default(),
            overrides: ConfigOverrides::default(),
            desktop_notifications: DesktopNotifications::FromConfig,
        };

        let config = assemble_run_config(request, file).unwrap();

        assert_eq!(config.app_version, "9.8.7");
        assert_eq!(
            config.cwd,
            Some(absolute_runtime_cwd(
                std::env::temp_dir().join("runtime-root")
            ))
        );
        assert_eq!(config.prompt, "inspect");
        assert_eq!(config.output_format, OutputFormat::Jsonl);
        assert_eq!(config.approval_mode, ApprovalMode::Plan);
        assert_eq!(config.provider, ProviderKind::Mock);
        assert_eq!(config.verifier.as_deref(), Some("cargo test"));
        assert!(matches!(
            config.history_mode,
            HistoryMode::Resume(ref selector) if selector == "latest"
        ));
        assert!(config.show_session_picker);
        assert_eq!(config.budget.max_cost_usd_micros, Some(2_500_000));
        assert!(!config.update_check);
        assert_eq!(
            config
                .vim_insert_escape
                .as_ref()
                .map(|value| value.as_str()),
            Some("jj")
        );
        assert!(config.desktop_notifications);
        assert!(config.auto_memory);
    }

    #[test]
    fn cli_budget_overrides_file_budget_dimension_wise() {
        let file = FileConfig {
            budget: BudgetConfig {
                max_turns: Some(16),
                max_cost_usd_micros: Some(1_000_000),
                ..BudgetConfig::default()
            },
            ..FileConfig::default()
        };
        let request = RunConfigRequest {
            // CLI explicitly sets max_turns=8; cost stays from the file.
            budget: BudgetConfig {
                max_turns: Some(8),
                ..BudgetConfig::default()
            },
            ..RunConfigRequest::new("0.3.0", PathBuf::from("/workspace"))
        };

        let config = assemble_run_config(request, file).unwrap();
        assert_eq!(config.budget.max_turns, Some(8));
        assert_eq!(config.budget.max_cost_usd_micros, Some(1_000_000));
        assert_eq!(config.budget.max_tool_calls, None);
    }

    #[test]
    fn zero_budget_dimension_is_rejected_with_clear_error() {
        let request = RunConfigRequest {
            budget: BudgetConfig {
                max_turns: Some(0),
                ..BudgetConfig::default()
            },
            ..RunConfigRequest::new("0.3.0", PathBuf::from("/workspace"))
        };

        let error = assemble_run_config(request, FileConfig::default())
            .expect_err("zero max_turns must be rejected");
        assert!(error.contains("max_turns"));
    }

    #[test]
    fn launch_can_disable_desktop_notifications_without_changing_file_config() {
        let file = FileConfig {
            desktop_notifications: true,
            ..FileConfig::default()
        };
        let request = RunConfigRequest {
            desktop_notifications: DesktopNotifications::Disabled,
            ..RunConfigRequest::new("0.2.55", PathBuf::from("/workspace"))
        };

        let config = assemble_run_config(request, file).unwrap();

        assert!(!config.desktop_notifications);
    }

    #[test]
    fn run_config_carries_the_pricing_refresh_switch() {
        let request = || RunConfigRequest::new("0.0.0", PathBuf::from("/workspace"));
        assert!(
            assemble_run_config(request(), FileConfig::default())
                .unwrap()
                .pricing_refresh
        );
        let mut file = FileConfig::default();
        file.pricing.refresh = false;
        assert!(
            !assemble_run_config(request(), file)
                .unwrap()
                .pricing_refresh
        );
    }

    #[test]
    fn a_working_directory_named_from_the_starting_directory_is_made_absolute() {
        let start = std::env::current_dir().expect("starting directory");
        assert_eq!(
            absolute_runtime_cwd(PathBuf::from("work")),
            start.join("work")
        );
        assert_eq!(
            absolute_runtime_cwd(PathBuf::from("./sub/../work/.")),
            start.join("work")
        );
        assert_eq!(
            Some(absolute_runtime_cwd(PathBuf::from(".."))),
            start.parent().map(PathBuf::from)
        );
        // What a thread accepts: no `.`, no `..`, no trailing separator.
        let spelled = start.join("work").join("..").join("work").join("");
        let absolute = absolute_runtime_cwd(spelled);
        assert_eq!(absolute, start.join("work"));
        assert!(crate::runtime_surface::CanonicalPath::try_new(absolute).is_ok());
    }
}
