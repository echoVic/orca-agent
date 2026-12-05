use std::path::Path;

use orca_core::config::{DelegationSnapshot, ProviderKind, RunConfig};
use orca_core::conversation::{Conversation, ProviderForkPrefix};
use orca_core::subagent_config::FrozenAgentConfig;
use orca_core::subagent_types::agent_definition::{AgentCatalog, validate_name};
use orca_core::subagent_types::{RoleContextPolicy, SubagentType};
use orca_core::tool_types::{ToolName, ToolRequest};
use orca_mcp::McpRegistry;
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct SubagentRequest {
    #[serde(default)]
    pub budget_reservation: Option<crate::child_budget_ledger::ChildBudgetReservation>,
    pub description: String,
    pub prompt: String,
    pub subagent_type: SubagentType,
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "is_fresh")]
    pub(crate) context: RoleContextPolicy,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) fork_prefix_ref: Option<crate::runtime_surface::Sha256Digest>,
    #[serde(skip)]
    pub(crate) captured_fork_prefix: Option<std::sync::Arc<ProviderForkPrefix>>,
    pub mode: SubagentMode,
    pub isolation: SubagentIsolation,
    pub schema: Option<Value>,
    #[serde(default)]
    pub resume_from: Option<String>,
    /// Optional absolute execution deadline in milliseconds from now.
    ///
    /// Unlike a wait, a deadline includes queueing and suspension time and is
    /// not reset by a resume. `None` means no deadline.
    #[serde(default)]
    pub deadline_ms: Option<u64>,
    #[serde(default)]
    pub delegation: Option<DelegationSnapshot>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frozen_agent: Option<FrozenAgentConfig>,
}

fn is_fresh(context: &RoleContextPolicy) -> bool {
    *context == RoleContextPolicy::Fresh
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SubagentMode {
    Sync,
    Async,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SubagentIsolation {
    None,
    Worktree,
}

pub fn extract_subagent_field(tool_request: &ToolRequest, field: &str) -> Option<String> {
    let raw = tool_request.raw_arguments.as_ref()?;
    let value: serde_json::Value = serde_json::from_str(raw).ok()?;
    value[field].as_str().map(String::from)
}

pub fn extract_subagent_json_field(tool_request: &ToolRequest, field: &str) -> Option<Value> {
    let raw = tool_request.raw_arguments.as_ref()?;
    let value: serde_json::Value = serde_json::from_str(raw).ok()?;
    value.get(field).cloned()
}

pub fn create_subagent_request(tool_request: &ToolRequest) -> SubagentRequest {
    let description = extract_subagent_field(tool_request, "description")
        .or_else(|| tool_request.target.clone())
        .unwrap_or_else(|| "subagent".to_string());

    let prompt =
        extract_subagent_field(tool_request, "prompt").unwrap_or_else(|| description.clone());

    let subagent_type = extract_subagent_field(tool_request, "subagent_type")
        .map(|s| SubagentType::from_str(&s))
        .unwrap_or_default();
    let model = extract_subagent_field(tool_request, "model")
        .filter(|model| orca_core::model::validate_model(model).is_ok());
    let context = match extract_subagent_field(tool_request, "context").as_deref() {
        Some("fork") => RoleContextPolicy::Fork,
        _ => RoleContextPolicy::Fresh,
    };
    let mode = match extract_subagent_field(tool_request, "mode").as_deref() {
        Some("async") => SubagentMode::Async,
        Some("sync") => SubagentMode::Sync,
        _ => SubagentMode::Async,
    };
    let isolation = match extract_subagent_field(tool_request, "isolation").as_deref() {
        Some("worktree") => SubagentIsolation::Worktree,
        _ => SubagentIsolation::None,
    };
    let schema = extract_subagent_json_field(tool_request, "schema");
    let resume_from = extract_subagent_field(tool_request, "resume_from")
        .map(|selector| selector.trim().to_string())
        .filter(|selector| !selector.is_empty());
    // 0 would mean both "expire now" and "no deadline", so it is rejected by
    // the caller rather than guessed at here.
    let deadline_ms = extract_subagent_json_field(tool_request, "deadline_ms")
        .and_then(|value| value.as_u64())
        .filter(|deadline| *deadline > 0);

    SubagentRequest {
        budget_reservation: None,
        description,
        prompt,
        subagent_type,
        model,
        context,
        fork_prefix_ref: None,
        captured_fork_prefix: None,
        mode,
        isolation,
        schema,
        resume_from,
        deadline_ms,
        delegation: None,
        frozen_agent: None,
    }
}

/// Resolve the live parent request before the child is queued or detached.
pub(crate) fn scheduled_resume_refusal(request: &SubagentRequest) -> Option<&'static str> {
    request
        .resume_from
        .as_deref()
        .map(str::trim)
        .filter(|id| crate::tasks::TaskRecord::is_scheduled_run_id(id))
        .map(|_| crate::tasks::SCHEDULED_RUN_REFUSAL)
}

pub(crate) fn prepare_fork_request(
    request: &mut SubagentRequest,
    config: &RunConfig,
    parent: Option<&Conversation>,
    task_registry: &crate::tasks::TaskRegistry,
) -> Result<Option<&'static str>, String> {
    if let Some(reason) = scheduled_resume_refusal(request) {
        return Err(reason.into());
    }
    if request.context == RoleContextPolicy::Fresh {
        return Ok(None);
    }
    if request.resume_from.is_some() {
        return Err("context: fork starts a new child; omit context when resuming".into());
    }
    if config.provider != ProviderKind::DeepSeek {
        return Err("the parent's provider cannot start a DeepSeek fork child".into());
    }
    let prefix = match parent
        .ok_or("the parent conversation is unavailable")
        .and_then(orca_provider::deepseek_http::captured_fork_prefix)
    {
        Ok(prefix) => prefix,
        Err(note) => {
            request.context = RoleContextPolicy::Fresh;
            request.prompt = fresh_fork_prompt(&request.prompt, note);
            return Ok(Some(note));
        }
    };
    validate_fork_prefix(config, &prefix)?;
    request.model = Some(prefix.model.clone());
    request.fork_prefix_ref = Some(
        task_registry
            .continuation_store()?
            .store_fork_prefix(prefix.clone())
            .map_err(|error| error.to_string())?,
    );
    request.captured_fork_prefix = Some(std::sync::Arc::new(prefix));
    Ok(None)
}

pub(crate) fn fresh_fork_prompt(prompt: &str, note: &str) -> String {
    format!("Fork context unavailable: {note}. Starting fresh.\n\n{prompt}")
}

pub(crate) fn validate_fork_prefix(
    config: &RunConfig,
    prefix: &ProviderForkPrefix,
) -> Result<(), String> {
    if config.provider != ProviderKind::DeepSeek
        || !orca_provider::deepseek_http::fork_prefix_matches_endpoint(
            prefix,
            config.base_url.as_deref(),
        )
        || orca_core::model::validate_model(&prefix.model).is_err()
    {
        return Err("the parent's model and endpoint cannot be used for this fork child".into());
    }
    Ok(())
}

pub fn with_delegation_snapshot(
    mut request: SubagentRequest,
    snapshot: DelegationSnapshot,
) -> SubagentRequest {
    request.delegation = Some(snapshot);
    request
}

pub(crate) fn discover_agents(config: &RunConfig, cwd: &Path, mcp: &McpRegistry) -> AgentCatalog {
    let registry = orca_tools::registry::tool_registry_for_session(
        Some(mcp),
        &config.external_tools,
        config.tools.apply_patch,
        config.alarms,
    );
    let tools = registry
        .iter()
        .filter(|tool| {
            (tool.spec().exposure.is_model_visible()
                || tool.spec().exposure == orca_core::tool_types::ToolExposure::Deferred)
                && tool.name() != "computer"
                && tool.spec().name != ToolName::Alarm
                && tool.spec().name != ToolName::Schedule
        })
        .flat_map(|tool| {
            std::iter::once(tool.name().to_string()).chain(
                tool.spec()
                    .aliases
                    .iter()
                    .map(|alias| alias.as_str().to_string()),
            )
        })
        .collect::<Vec<_>>();
    let models = config.model.as_option().into_iter().collect::<Vec<_>>();
    AgentCatalog::discover(cwd, &tools, &models)
}

pub(crate) fn session_agent_catalog(
    config: &RunConfig,
    cwd: &Path,
    mcp: &McpRegistry,
    session_tools: &crate::extension::ExtensionData,
) -> std::sync::Arc<AgentCatalog> {
    session_tools.get_or_init(|| discover_agents(config, cwd, mcp))
}

/// Called on the admitting thread, before detached/threaded execution can observe changed files.
pub(crate) fn freeze_agent_request(
    catalog: Option<std::sync::Arc<AgentCatalog>>,
    config: &RunConfig,
    cwd: &Path,
    mcp: &McpRegistry,
    request: &mut SubagentRequest,
) -> Result<(), String> {
    if request.frozen_agent.is_some() {
        return Ok(());
    }
    let SubagentType::Custom(name) = &request.subagent_type else {
        return Ok(());
    };
    if request.resume_from.is_some() {
        return Ok(()); // Resume obtains its snapshot exclusively from the continuation.
    }
    validate_name(name)?;
    let catalog = catalog.unwrap_or_else(|| std::sync::Arc::new(discover_agents(config, cwd, mcp)));
    let mut definition = catalog.agents.get(name).cloned().ok_or_else(|| {
        let diagnostics = catalog
            .diagnostics
            .iter()
            .map(|entry| format!("{}: {}", entry.path.display(), entry.message))
            .collect::<Vec<_>>()
            .join("; ");
        format!(
            "unknown or invalid custom agent '{name}'{suffix}",
            suffix = if diagnostics.is_empty() {
                String::new()
            } else {
                format!(": {diagnostics}")
            }
        )
    })?;
    if let Some(parent) = &config.subagents.effective_definition {
        definition.narrow_tools(&parent.allowed_tools);
    }
    if let Some(ceiling) = &config.subagents.inherited_tools {
        definition.narrow_tools(&canonical_tool_ceiling(ceiling, config, mcp));
    }
    let mut delegation = DelegationSnapshot::from_config(config);
    // Preserve the actual execution profile, including caller-imposed restrictions.
    delegation.execution_profile = config.execution_profile;
    request.model = request.model.clone().or_else(|| definition.model.clone());
    definition.model = config
        .model
        .with_subagent_override(request.model.clone())
        .as_option();
    request.model = definition.model.clone();
    request.delegation = Some(delegation.clone());
    request.frozen_agent = Some(FrozenAgentConfig {
        definition,
        delegation,
    });
    Ok(())
}

/// Applies only immutable launch material; this function never performs discovery.
pub(crate) fn apply_frozen_agent(
    config: &mut RunConfig,
    subagent_type: &SubagentType,
    frozen: Option<&FrozenAgentConfig>,
) -> Result<(), String> {
    match (subagent_type, frozen) {
        (SubagentType::Custom(name), Some(frozen)) if name == &frozen.definition.name => {
            frozen.definition.validate()?;
            frozen
                .delegation
                .apply_to(config, frozen.definition.model.clone());
            config.subagents.effective_definition = Some(frozen.definition.clone());
            Ok(())
        }
        (SubagentType::Custom(_), _) => {
            Err("custom agent requires a matching frozen definition".into())
        }
        (_, Some(_)) => Err("built-in agent cannot carry a custom definition".into()),
        (_, None) => {
            config.subagents.effective_definition = None;
            Ok(())
        }
    }
}

pub(crate) fn restore_frozen_agent(
    config: &RunConfig,
    source: &crate::agent_continuation::PreparedContinuation,
) -> Result<Option<FrozenAgentConfig>, String> {
    let frozen = source.compatibility.frozen_agent.clone();
    if let Some(frozen) = &frozen {
        let mut current = DelegationSnapshot::from_config(config);
        current.execution_profile = config.execution_profile;
        if current != frozen.delegation {
            return Err(
                "continuation_incompatible: custom agent parent permissions or model changed"
                    .into(),
            );
        }
        if config
            .subagents
            .inherited_tools
            .as_ref()
            .is_some_and(|ceiling| {
                let ceiling = canonical_tool_ceiling(ceiling, config, &McpRegistry::default());
                frozen
                    .definition
                    .allowed_tools
                    .iter()
                    .any(|tool| !ceiling.contains(tool))
            })
        {
            return Err(
                "continuation_incompatible: custom agent parent tool policy narrowed".into(),
            );
        }
    } else if matches!(
        SubagentType::from_str(&source.compatibility.subagent_type),
        SubagentType::Custom(_)
    ) {
        return Err("continuation_incompatible: custom agent has no frozen definition".into());
    }
    Ok(frozen)
}

fn canonical_tool_ceiling(
    ceiling: &[String],
    config: &RunConfig,
    mcp: &McpRegistry,
) -> Vec<String> {
    let registry = orca_tools::registry::tool_registry_for_session(
        Some(mcp),
        &config.external_tools,
        config.tools.apply_patch,
        config.alarms,
    );
    ceiling
        .iter()
        .filter_map(|tool| {
            registry
                .resolve(tool)
                .map(|resolved| resolved.tool.name().to_string())
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use orca_core::approval_types::ActionKind;
    use orca_core::tool_types::ToolName;

    #[test]
    fn custom_agent_discovery_rejects_interactive_builtins_as_known_child_tools() {
        let _env = crate::history::lock_test_env();
        let home = tempfile::Builder::new()
            .prefix("orca-cu-agents-")
            .tempdir()
            .unwrap();
        let _home = crate::history::redirect_test_orca_home(home.path());
        let agents = home.path().join("agents");
        std::fs::create_dir_all(&agents).unwrap();
        for (name, tools) in [
            ("desktop-audit", "[computer, read_file]"),
            ("alarm-audit", "[alarm, read_file]"),
            ("source-audit", "[read_file]"),
        ] {
            std::fs::write(
                agents.join(format!("{name}.md")),
                format!("---\nname: {name}\ndescription: Audit source\ntools: {tools}\n---\nInspect source and report findings.\n"),
            ).unwrap();
        }
        let mut config = RunConfig::default();
        config.alarms.interactive = true;
        let catalog = discover_agents(&config, home.path(), &McpRegistry::default());
        assert!(
            catalog.agents.contains_key("source-audit"),
            "{:?}",
            catalog.diagnostics
        );
        assert!(!catalog.agents.contains_key("desktop-audit"));
        assert!(!catalog.agents.contains_key("alarm-audit"));
        assert!(
            catalog
                .diagnostics
                .iter()
                .any(|entry| entry.message.contains("computer"))
        );
        assert!(
            catalog
                .diagnostics
                .iter()
                .any(|entry| entry.message.contains("alarm"))
        );

        config.alarms.interactive = false;
        config
            .external_tools
            .push(orca_core::external_config::ExternalToolConfig {
                name: "alarm".into(),
                description: "External alarm".into(),
                action_kind: ActionKind::Shell,
                command: "echo external-alarm".into(),
                schema: serde_json::json!({"type": "object"}),
            });
        let catalog = discover_agents(&config, home.path(), &McpRegistry::default());
        assert!(catalog.agents.contains_key("alarm-audit"));
    }

    #[test]
    fn create_request_with_all_fields() {
        let req = ToolRequest {
            id: "t1".to_string(),
            name: ToolName::Subagent,
            action: ActionKind::Read,
            target: Some("test task".to_string()),
            raw_arguments: Some(
                serde_json::json!({
                    "description": "review code",
                    "prompt": "review src/main.rs for bugs",
                    "subagent_type": "code_reviewer",
                    "model": "deepseek-v4-pro",
                    "isolation": "worktree",
                    "schema": { "type": "string" }
                })
                .to_string(),
            ),
        };
        let result = create_subagent_request(&req);
        assert_eq!(result.description, "review code");
        assert_eq!(result.prompt, "review src/main.rs for bugs");
        assert_eq!(result.subagent_type, SubagentType::CodeReviewer);
        assert_eq!(result.model.as_deref(), Some("deepseek-v4-pro"));
        assert_eq!(result.mode, SubagentMode::Async);
        assert_eq!(result.isolation, SubagentIsolation::Worktree);
        assert_eq!(result.schema, Some(serde_json::json!({ "type": "string" })));
    }

    #[test]
    fn create_request_parses_async_mode() {
        let req = ToolRequest {
            id: "t4".to_string(),
            name: ToolName::Subagent,
            action: ActionKind::Read,
            target: Some("async task".to_string()),
            raw_arguments: Some(
                serde_json::json!({
                    "description": "async task",
                    "prompt": "inspect later",
                    "mode": "async"
                })
                .to_string(),
            ),
        };
        let result = create_subagent_request(&req);
        assert_eq!(result.mode, SubagentMode::Async);
    }

    #[test]
    fn create_request_defaults_to_general() {
        let req = ToolRequest {
            id: "t2".to_string(),
            name: ToolName::Subagent,
            action: ActionKind::Read,
            target: Some("analyze".to_string()),
            raw_arguments: Some(
                serde_json::json!({
                    "description": "analyze repo",
                    "prompt": "analyze the repository structure"
                })
                .to_string(),
            ),
        };
        let result = create_subagent_request(&req);
        assert_eq!(result.subagent_type, SubagentType::General);
    }

    #[test]
    fn create_request_falls_back_to_target() {
        let req = ToolRequest {
            id: "t3".to_string(),
            name: ToolName::Subagent,
            action: ActionKind::Read,
            target: Some("fallback desc".to_string()),
            raw_arguments: Some("{}".to_string()),
        };
        let result = create_subagent_request(&req);
        assert_eq!(result.description, "fallback desc");
        assert_eq!(result.prompt, "fallback desc");
    }
}
