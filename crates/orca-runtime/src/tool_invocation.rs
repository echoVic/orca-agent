use std::collections::HashSet;

use orca_core::approval_types::{ActionKind, ApprovalRequest};
use orca_core::config::RunConfig;
use orca_core::external_config::ExternalToolConfig;
use orca_core::provider_types::ProviderStep;
use orca_core::subagent_config::DelegationPolicy;
use orca_core::subagent_types::SubagentType;
use orca_core::tool_types::{ToolName, ToolRequest, ToolResult};
use orca_mcp::McpRegistry;
use orca_provider::ProviderConfig;
use orca_provider::tool_schema::{
    DEEPSEEK_MAX_TOOLS, ProviderToolDefinition, limit_tool_definitions_with_loaders,
};
use orca_tools::schema::{ToolPolicy, canonical_tool_definitions, normalize_tool_request};

use crate::hooks::{HookOutcome, tool_request_with_hook_outcome};

#[derive(Clone, Debug)]
pub struct ToolInvocation {
    pub requested: ToolRequest,
    pub effective: ToolRequest,
    pub action: Option<ActionKind>,
    pub approval_preview: Option<String>,
}

#[derive(Clone, Copy)]
pub(crate) struct AgentToolPolicyContext<'a> {
    allowed_tools: Option<&'a [String]>,
    label: Option<&'a str>,
    goal_mode: bool,
    headless: bool,
    workflow_child: bool,
    delegation: DelegationPolicy,
}

#[derive(Clone, Debug)]
pub struct ToolExecutionFailure {
    pub request: ToolRequest,
    pub message: String,
}

impl<'a> AgentToolPolicyContext<'a> {
    pub(crate) fn new(allowed_tools: Option<&'a [String]>, label: Option<&'a str>) -> Self {
        Self {
            allowed_tools,
            label,
            goal_mode: false,
            headless: false,
            workflow_child: false,
            delegation: DelegationPolicy::default(),
        }
    }

    pub(crate) fn unrestricted() -> Self {
        Self::new(None, None)
    }

    pub(crate) fn headless() -> Self {
        Self {
            headless: true,
            ..Self::unrestricted()
        }
    }

    pub(crate) fn with_headless(mut self, headless: bool) -> Self {
        self.headless = headless;
        self
    }

    pub(crate) fn is_headless(&self) -> bool {
        self.headless
    }

    pub(crate) fn goal_mode() -> Self {
        Self {
            allowed_tools: None,
            label: None,
            goal_mode: true,
            headless: false,
            workflow_child: false,
            delegation: DelegationPolicy::default(),
        }
    }

    /// Attaches the delegation policy that governs this turn.
    pub(crate) fn with_delegation(mut self, delegation: DelegationPolicy) -> Self {
        self.delegation = delegation;
        self
    }

    pub(crate) fn with_workflow_ipc(mut self, available: bool) -> Self {
        self.workflow_child = available;
        self
    }

    pub(crate) fn replace_allowed_tools(
        self,
        allowed_tools: Option<&'a [String]>,
        label: &'a str,
    ) -> Self {
        if let Some(allowed_tools) = allowed_tools {
            Self {
                headless: self.headless,
                ..Self::new(Some(allowed_tools), Some(label))
            }
            .with_delegation(self.delegation)
            .with_workflow_ipc(self.workflow_child)
        } else {
            self
        }
    }

    pub(crate) fn allowed_tools(&self) -> Option<&'a [String]> {
        self.allowed_tools
    }

    pub(crate) fn label(&self) -> Option<&'a str> {
        self.label
    }

    pub(crate) fn is_goal_mode(&self) -> bool {
        self.goal_mode
    }

    pub(crate) fn delegation(&self) -> DelegationPolicy {
        self.delegation
    }
}

impl ToolExecutionFailure {
    pub fn into_result(self) -> ToolResult {
        ToolResult::invalid_input(&self.request, self.message)
    }
}

#[cfg(test)]
fn provider_tool_schema_override(
    subagent_depth: u32,
    subagent_type: &SubagentType,
    tool_policy: AgentToolPolicyContext<'_>,
    mcp_registry: &McpRegistry,
    external_tools: &[ExternalToolConfig],
) -> Option<Vec<ProviderToolDefinition>> {
    let registry = orca_tools::registry::tool_registry_with_mcp_and_external(
        Some(mcp_registry),
        external_tools,
    );
    provider_tool_definitions(subagent_depth, subagent_type, tool_policy, &registry)
}

fn provider_tool_definitions(
    subagent_depth: u32,
    subagent_type: &SubagentType,
    tool_policy: AgentToolPolicyContext<'_>,
    registry: &orca_tools::registry::ToolRegistry,
) -> Option<Vec<ProviderToolDefinition>> {
    let mut policy = if let Some(allowed_tools) = tool_policy.allowed_tools() {
        ToolPolicy::allowed(allowed_tools)
    } else if subagent_depth > 0 {
        ToolPolicy::for_subagent(subagent_type)
    } else if tool_policy.is_goal_mode() {
        ToolPolicy::goal()
    } else {
        ToolPolicy::base()
    };
    if subagent_depth > 0
        && !matches!(subagent_type, SubagentType::Custom(_))
        && tool_policy.is_headless()
        && !tool_policy.is_goal_mode()
    {
        policy = policy.with_report_blocker();
    }
    Some(
        canonical_tool_definitions(&policy, registry)
            .into_iter()
            .filter(|definition| {
                // A policy the model cannot act on must not be advertised.
                (definition.name != "report_blocker"
                    || (tool_policy.is_headless() && !tool_policy.is_goal_mode()))
                    && (definition.name != "subagent"
                        || tool_policy.delegation().allows_new_children())
                    && (definition.name != "computer"
                        || (subagent_depth == 0 && tool_policy.allowed_tools().is_none()))
            })
            .map(|definition| ProviderToolDefinition {
                name: definition.name,
                description: definition.description,
                input_schema: definition.input_schema,
                strict_capable: definition.strict_capable,
            })
            .collect(),
    )
}

pub(crate) const SCHEDULED_RUN_TOOLS: &[&str] = &[
    "bash",
    "edit",
    "git_status",
    "glob",
    "grep",
    "read_file",
    "schedule_notes_write",
    "schedule_nothing_to_report",
    "task_list",
    "task_read_output",
    "task_send_input",
    "task_stop",
    "task_wait",
    "web_search",
    "write_file",
];

pub(crate) fn provider_config_for_agent_loop(
    config: &RunConfig,
    cwd: &std::path::Path,
    subagent_depth: u32,
    subagent_type: &SubagentType,
    tool_policy: AgentToolPolicyContext<'_>,
    mcp_registry: &McpRegistry,
    session_tools: &crate::extension::ExtensionData,
) -> ProviderConfig {
    let shell_readiness = crate::shell_readiness::ShellReadiness::for_config(config);
    let registry = orca_tools::registry::tool_registry_for_session(
        Some(mcp_registry),
        &config.external_tools,
        config.tools.apply_patch,
        config.alarms,
    );
    let scheduled_tools = config.alarms.scheduled_run.then(|| {
        SCHEDULED_RUN_TOOLS
            .iter()
            .map(|name| (*name).to_owned())
            .collect::<Vec<_>>()
    });
    let tool_policy = if let Some(allowed) = &scheduled_tools {
        tool_policy.replace_allowed_tools(Some(allowed), "recurring task run")
    } else {
        tool_policy
    };
    let mut tools_override =
        provider_tool_definitions(subagent_depth, subagent_type, tool_policy, &registry);
    if let Some(tools) = tools_override.as_mut() {
        omit_unavailable_session_tools(tools, config, tool_policy.workflow_child);
        omit_unavailable_shell_launch_tools(tools, &shell_readiness);
        if !crate::workspace_git::is_git_work_tree(cwd) {
            tools.retain(|tool| tool.name != "git_status");
        }
        if !crate::computer_use::visibility::session_visible(config, subagent_depth)
            || tool_policy.allowed_tools().is_some()
        {
            tools.retain(|tool| tool.name != "computer");
        }
        if config.alarms.interactive
            && (subagent_depth > 0 || tool_policy.allowed_tools().is_some())
        {
            tools.retain(|tool| !matches!(tool.name.as_str(), "alarm" | "schedule"));
        }
        let is_mcp = |name: &str| {
            registry
                .get(name)
                .map(|tool| matches!(tool.spec().name, ToolName::Mcp(_)))
        };
        let loaders: HashSet<_> = mcp_registry
            .on_demand_loaders()
            .into_iter()
            .map(|(_, name)| name)
            .collect();
        if config.provider == orca_core::config::ProviderKind::DeepSeek {
            let priority_count = tools
                .iter()
                .filter(|tool| is_mcp(&tool.name) != Some(true) || loaders.contains(&tool.name))
                .count();
            if !loaders.is_empty() {
                let allowed = if let Some(names) = tool_policy.allowed_tools() {
                    Some(
                        names
                            .iter()
                            .filter_map(|name| {
                                registry
                                    .resolve(name)
                                    .map(|tool| tool.tool.name().to_string())
                            })
                            .collect(),
                    )
                } else if subagent_depth > 0 {
                    Some(
                        subagent_type
                            .allowed_tools()
                            .iter()
                            .filter_map(|name| {
                                registry
                                    .resolve(name)
                                    .map(|tool| tool.tool.name().to_string())
                            })
                            .collect(),
                    )
                } else {
                    None
                };
                mcp_registry
                    .set_tool_budget(DEEPSEEK_MAX_TOOLS.saturating_sub(priority_count), allowed);
            }
            let dropped =
                limit_tool_definitions_with_loaders(tools, DEEPSEEK_MAX_TOOLS, is_mcp, |name| {
                    loaders.contains(name)
                });
            if let Some(warnings) =
                session_tools.get::<std::sync::Arc<crate::mcp_startup::McpStartupWarnings>>()
            {
                warnings.report_tool_limit(dropped);
            }
        }
    }
    let mut provider_config = ProviderConfig {
        api_key: config.api_key.clone(),
        base_url: config.base_url.clone(),
        model: config.model.as_option(),
        reasoning_effort: config.reasoning_effort,
        tools_override,
        mcp_registry: Some(mcp_registry.clone()),
        external_tools: config.external_tools.clone(),
        max_output_tokens: None,
    };
    if let Some(tool) = provider_config
        .tools_override
        .as_mut()
        .and_then(|tools| tools.iter_mut().find(|tool| tool.name == "subagent"))
    {
        // A thread owns this store across turns; the first advertised subagent
        // tool freezes its catalog. MCP reconnects still rebuild their own tools.
        let catalog =
            crate::subagent::session_agent_catalog(config, cwd, mcp_registry, session_tools);
        orca_tools::schema::apply_subagent_catalog(
            &mut tool.description,
            &mut tool.input_schema,
            &catalog,
        );
    }
    provider_config
}

/// Only the advertised schema changes; hidden tools remain registered and executable.
pub(crate) fn omit_unavailable_session_tools(
    tools: &mut Vec<ProviderToolDefinition>,
    config: &RunConfig,
    workflow_child: bool,
) {
    tools.retain(|tool| match tool.name.as_str() {
        "run_script" => config.tools.script.enabled,
        "workflow_send_message"
        | "workflow_read_messages"
        | "workflow_clear_messages"
        | "workflow_create_task_list"
        | "workflow_claim_task"
        | "workflow_complete_task"
        | "workflow_list_tasks" => workflow_child,
        "list_mcp_resources" | "list_mcp_resource_templates" | "read_mcp_resource" => {
            config.mcp_servers.iter().any(|server| !server.disabled)
        }
        "ask_user_question" => !config.tools.headless_exec,
        _ => true,
    });
}

fn omit_unavailable_shell_launch_tools(
    tools: &mut Vec<ProviderToolDefinition>,
    readiness: &crate::shell_readiness::ShellReadiness,
) {
    tools.retain(|tool| !readiness.blocks_tool_name(&tool.name));
}

pub(crate) fn tool_requests_from_provider_steps(steps: &[ProviderStep]) -> Vec<ToolRequest> {
    steps
        .iter()
        .filter_map(|step| match step {
            ProviderStep::ToolCall(tool_request) => Some(tool_request.clone()),
            _ => None,
        })
        .collect()
}

pub(crate) fn reject_disallowed_child_tool(
    tool_request: &ToolRequest,
    policy: AgentToolPolicyContext<'_>,
    subagent_type: &SubagentType,
    mcp_registry: &McpRegistry,
    config: &RunConfig,
) -> Option<ToolResult> {
    if config.alarms.scheduled_run {
        let name = tool_request.name.as_str();
        let canonical = if name == "list_files" { "glob" } else { name };
        return (!SCHEDULED_RUN_TOOLS.contains(&canonical)).then(|| {
            ToolResult::invalid_input(
                tool_request,
                format!("recurring task run disallows tool '{name}'"),
            )
        });
    }
    if tool_request.name == ToolName::ReportBlocker
        && !matches!(subagent_type, SubagentType::Custom(_))
        && policy.is_headless()
        && !policy.is_goal_mode()
    {
        return None;
    }
    child_tool_policy_failure(
        tool_request,
        policy.allowed_tools(),
        policy.label(),
        mcp_registry,
        config,
    )
}

fn child_tool_policy_failure(
    tool_request: &ToolRequest,
    allowed_tools: Option<&[String]>,
    policy_label: Option<&str>,
    mcp_registry: &McpRegistry,
    config: &RunConfig,
) -> Option<ToolResult> {
    let allowed_tools = allowed_tools?;
    let registry = orca_tools::registry::tool_registry_for_session(
        Some(mcp_registry),
        &config.external_tools,
        config.tools.apply_patch,
        config.alarms,
    );
    let allowed_canonical_names = allowed_tools
        .iter()
        .filter_map(|tool| {
            registry
                .resolve(tool)
                .map(|resolved| resolved.tool.name().to_string())
        })
        .collect::<HashSet<_>>();
    let requested_name = tool_request.name.as_str();
    let requested_canonical_name = registry
        .resolve(requested_name)
        .map(|resolved| resolved.tool.name().to_string())
        .unwrap_or_else(|| requested_name.to_string());

    if allowed_canonical_names.contains(&requested_canonical_name) {
        return None;
    }

    let label = policy_label.unwrap_or("child agent tool policy");
    Some(ToolResult::invalid_input(
        tool_request,
        format!("{label} disallows tool '{requested_name}'"),
    ))
}

pub fn prepare_tool_invocation(
    tool_request: &ToolRequest,
    subagent_depth: u32,
    mcp_registry: &McpRegistry,
    config: &RunConfig,
) -> ToolInvocation {
    let registry = orca_tools::registry::tool_registry_for_session(
        Some(mcp_registry),
        &config.external_tools,
        config.tools.apply_patch,
        config.alarms,
    );
    let effective =
        normalize_tool_request(&registry, tool_request).unwrap_or_else(|_| tool_request.clone());
    let action =
        if effective.name == ToolName::Subagent && subagent_depth >= config.subagents.max_depth {
            None
        } else {
            Some(
                registry
                    .resolve(effective.name.as_str())
                    .map_or(effective.action, |tool| {
                        tool.spec.capabilities.action_kind()
                    }),
            )
        };

    ToolInvocation {
        requested: tool_request.clone(),
        effective,
        action,
        approval_preview: None,
    }
}

pub fn prepare_tool_invocation_with_external(
    tool_request: &ToolRequest,
    subagent_depth: u32,
    max_subagent_depth: u32,
    mcp_registry: &McpRegistry,
    external_tools: &[ExternalToolConfig],
) -> ToolInvocation {
    let registry = orca_tools::registry::tool_registry_with_mcp_and_external(
        Some(mcp_registry),
        external_tools,
    );
    let effective =
        normalize_tool_request(&registry, tool_request).unwrap_or_else(|_| tool_request.clone());
    let action = if effective.name == ToolName::Subagent && subagent_depth >= max_subagent_depth {
        None
    } else {
        Some(orca_tools::canonical_action_kind_with_mcp_and_external(
            &effective,
            Some(mcp_registry),
            external_tools,
        ))
    };

    ToolInvocation {
        requested: tool_request.clone(),
        effective,
        action,
        approval_preview: None,
    }
}

pub fn validate_tool_invocation(
    invocation: &ToolInvocation,
    mcp_registry: &McpRegistry,
    config: &RunConfig,
) -> Result<(), ToolExecutionFailure> {
    if let Some(definition) = &config.subagents.effective_definition
        && let Some(failure) = child_tool_policy_failure(
            &invocation.effective,
            Some(&definition.allowed_tools),
            Some("frozen custom agent policy"),
            mcp_registry,
            config,
        )
    {
        return Err(ToolExecutionFailure {
            request: invocation.effective.clone(),
            message: failure
                .error
                .clone()
                .unwrap_or_else(|| "custom agent tool is not allowed".into()),
        });
    }
    validate_shell_readiness(invocation, config)?;
    let registry = orca_tools::registry::tool_registry_for_session(
        Some(mcp_registry),
        &config.external_tools,
        config.tools.apply_patch,
        config.alarms,
    );
    orca_tools::registry::validate_tool_request(&registry, &invocation.effective).map_err(|error| {
        ToolExecutionFailure {
            request: invocation.effective.clone(),
            message: format!("tool arguments failed schema validation: {error}"),
        }
    })
}

pub(crate) fn validate_shell_readiness(
    invocation: &ToolInvocation,
    config: &RunConfig,
) -> Result<(), ToolExecutionFailure> {
    let readiness = crate::shell_readiness::ShellReadiness::for_config(config);
    unavailable_shell_tool_failure(invocation, &readiness).map_or(Ok(()), Err)
}

fn unavailable_shell_tool_failure(
    invocation: &ToolInvocation,
    readiness: &crate::shell_readiness::ShellReadiness,
) -> Option<ToolExecutionFailure> {
    readiness
        .blocks_tool(&invocation.effective.name)
        .then(|| ToolExecutionFailure {
            request: invocation.effective.clone(),
            message: readiness
                .failure_message()
                .expect("blocked shell readiness has a failure message"),
        })
}

pub fn validate_tool_invocation_with_external(
    invocation: &ToolInvocation,
    mcp_registry: &McpRegistry,
    external_tools: &[ExternalToolConfig],
) -> Result<(), ToolExecutionFailure> {
    orca_tools::validate_with_mcp_and_external(
        &invocation.effective,
        Some(mcp_registry),
        external_tools,
    )
    .map_err(|error| ToolExecutionFailure {
        request: invocation.effective.clone(),
        message: format!("tool arguments failed schema validation: {error}"),
    })
}

pub fn apply_pre_tool_outcome(
    invocation: ToolInvocation,
    outcome: &HookOutcome,
    mcp_registry: &McpRegistry,
    config: &RunConfig,
) -> Result<ToolInvocation, ToolExecutionFailure> {
    let effective = tool_request_with_hook_outcome(&invocation.effective, outcome);
    let updated = ToolInvocation {
        effective,
        ..invocation
    };
    validate_tool_invocation(&updated, mcp_registry, config)?;
    Ok(updated)
}

pub fn apply_pre_tool_outcome_with_external(
    invocation: ToolInvocation,
    outcome: &HookOutcome,
    mcp_registry: &McpRegistry,
    external_tools: &[ExternalToolConfig],
) -> Result<ToolInvocation, ToolExecutionFailure> {
    let effective = tool_request_with_hook_outcome(&invocation.effective, outcome);
    let updated = ToolInvocation {
        effective,
        ..invocation
    };
    validate_tool_invocation_with_external(&updated, mcp_registry, external_tools)?;
    Ok(updated)
}

pub fn approval_request_for_invocation(invocation: &ToolInvocation) -> Option<ApprovalRequest> {
    let action = invocation.action?;
    Some(ApprovalRequest {
        id: format!("approval-{}", invocation.requested.id),
        action,
        description: format!(
            "{} requested {}",
            invocation.effective.name.as_str(),
            action.as_str()
        ),
        tool: Some(invocation.effective.name.as_str().to_string()),
        target: invocation.effective.target.clone(),
        preview: invocation.approval_preview.clone(),
    })
}

#[cfg(test)]
mod tests {
    #[test]
    fn provider_tools_omit_computer_outside_the_tui() {
        let registry = orca_mcp::McpRegistry::default();
        let policy = super::AgentToolPolicyContext::unrestricted();
        let raw = super::provider_tool_schema_override(
            0,
            &orca_core::subagent_types::SubagentType::General,
            policy,
            &registry,
            &[],
        )
        .unwrap();
        assert!(
            raw.iter().any(|tool| tool.name == "computer"),
            "computer must be registered before testing its visibility"
        );
        let config = orca_core::config::RunConfig::default();
        let provider = super::provider_config_for_agent_loop(
            &config,
            &std::env::current_dir().expect("cwd"),
            0,
            &orca_core::subagent_types::SubagentType::General,
            policy,
            &registry,
            &crate::extension::ExtensionData::new("schema-test"),
        );
        assert!(
            !provider
                .tools_override
                .unwrap()
                .iter()
                .any(|tool| tool.name == "computer")
        );
    }

    #[test]
    fn provider_keeps_computer_for_an_interactive_root() {
        let home = tempfile::tempdir().unwrap();
        let _home = crate::history::redirect_test_orca_home(home.path());
        let mut config = orca_core::config::RunConfig {
            cwd: Some(home.path().to_path_buf()),
            ..Default::default()
        };
        config.computer_use.interactive = true;
        let provider = super::provider_config_for_agent_loop(
            &config,
            home.path(),
            0,
            &orca_core::subagent_types::SubagentType::General,
            super::AgentToolPolicyContext::unrestricted(),
            &orca_mcp::McpRegistry::default(),
            &crate::extension::ExtensionData::new("schema-test"),
        );
        assert_eq!(
            provider
                .tools_override
                .unwrap()
                .iter()
                .any(|tool| tool.name == "computer"),
            orca_computer_use::apps::host_supported()
        );
    }

    #[test]
    fn alarm_and_schedule_are_offered_only_to_the_tui_main_conversation() {
        let home = tempfile::tempdir().unwrap();
        let _home = crate::history::redirect_test_orca_home(home.path());
        let allowed_tools = ["alarm".to_string(), "schedule".to_string()];
        let unrestricted = AgentToolPolicyContext::unrestricted();
        let restricted = AgentToolPolicyContext::new(Some(&allowed_tools), Some("test agent"));
        let mcp = McpRegistry::default();
        let mut config = config_with_external(Vec::new());
        for (interactive, depth, policy, offered) in [
            (true, 0, unrestricted, true),
            (false, 0, unrestricted, false),
            (true, 1, unrestricted, false),
            (true, 0, restricted, false),
        ] {
            config.alarms.interactive = interactive;
            let provider = provider_config_for_agent_loop(
                &config,
                home.path(),
                depth,
                &SubagentType::General,
                policy,
                &mcp,
                &crate::extension::ExtensionData::new("alarm-schema-test"),
            );
            let names = schema_names(provider.tools_override.as_ref().unwrap());
            for name in ["alarm", "schedule"] {
                assert_eq!(names.contains(&name), offered, "{name}");
            }
        }
        let requested = request(
            ToolName::plain("alarm"),
            ActionKind::Read,
            None,
            Some(r#"{"action":"list"}"#),
        );
        let nested = prepare_tool_invocation(&requested, 1, &mcp, &config);
        assert_eq!(nested.effective.name, ToolName::Alarm);
        validate_tool_invocation(&nested, &mcp, &config).unwrap();

        config.alarms.interactive = false;
        let absent = prepare_tool_invocation(&requested, 0, &mcp, &config);
        assert_eq!(
            validate_tool_invocation(&absent, &mcp, &config)
                .unwrap_err()
                .message,
            "tool arguments failed schema validation: unknown tool: alarm"
        );
    }

    #[test]
    fn a_disabled_schedule_builtin_leaves_other_tools_resolvable() {
        let external = ExternalToolConfig {
            name: "schedule".into(),
            description: "External schedule".into(),
            action_kind: ActionKind::Write,
            command: "unused".into(),
            schema: json!({}),
        };
        let mcp = McpRegistry::from_tools_for_test(vec![McpTool {
            server: "calendar".into(),
            name: "schedule".into(),
            schema_name: "mcp__calendar__schedule".into(),
            description: None,
            input_schema: json!({"type":"object"}),
            read_only: true,
        }]);
        let config = config_with_external(vec![external]);
        let call = request(
            ToolName::plain("schedule"),
            ActionKind::Read,
            None,
            Some("{}"),
        );
        let invocation = prepare_tool_invocation(&call, 0, &mcp, &config);
        assert_eq!(
            invocation.effective.name,
            ToolName::External("schedule".into())
        );
        assert_eq!(invocation.action, Some(ActionKind::Write));
        validate_tool_invocation(&invocation, &mcp, &config).unwrap();
        let call = request(
            ToolName::plain("mcp__calendar__schedule"),
            ActionKind::Read,
            None,
            Some("{}"),
        );
        let invocation = prepare_tool_invocation(&call, 0, &mcp, &config);
        assert!(matches!(invocation.effective.name, ToolName::Mcp(_)));
        validate_tool_invocation(&invocation, &mcp, &config).unwrap();
    }

    use orca_core::approval_rules::PermissionRules;
    use orca_core::approval_types::{ActionKind, ApprovalMode};
    use orca_core::config::{
        HistoryMode, ModelRuntimeConfig, OutputFormat, ProviderKind, RunConfig, ThemeName,
        ToolConfig, WorkflowConfig,
    };
    use orca_core::external_config::ExternalToolConfig;
    use orca_core::mcp_types::McpTool;
    use orca_core::model::ModelSelection;
    use orca_core::provider_types::ProviderStep;
    use orca_core::subagent_config::SubagentConfig;
    use orca_core::subagent_types::SubagentType;
    use orca_core::tool_types::{ToolName, ToolRequest};
    use orca_mcp::McpRegistry;
    use serde_json::json;

    use crate::hooks::HookOutcome;

    use super::{
        AgentToolPolicyContext, ProviderToolDefinition, ToolInvocation, apply_pre_tool_outcome,
        approval_request_for_invocation, omit_unavailable_shell_launch_tools,
        prepare_tool_invocation, provider_config_for_agent_loop, provider_tool_schema_override,
        tool_requests_from_provider_steps, unavailable_shell_tool_failure,
        validate_tool_invocation,
    };

    fn config_with_external(external_tools: Vec<ExternalToolConfig>) -> RunConfig {
        RunConfig {
            prompt: "test".to_string(),
            app_version: "test".to_string(),
            cwd: Some(std::env::current_dir().expect("cwd")),
            provider: ProviderKind::Mock,
            model: ModelSelection::from_unchecked(Some("mock".to_string())),
            model_runtime: ModelRuntimeConfig::default(),
            reasoning_effort: orca_core::config::ReasoningEffort::Max,
            api_key: None,
            base_url: None,
            approval_mode: ApprovalMode::Suggest,
            startup_approval_mode: None,
            execution_profile: orca_core::capability::ExecutionProfile::Workspace,
            output_format: OutputFormat::Jsonl,
            verifier: None,
            history_mode: HistoryMode::Disabled,
            show_session_picker: false,
            active_permission_profile: None,
            permission_profiles: Default::default(),
            runtime_workspace_roots: None,
            theme: ThemeName::Dark,
            mcp_servers: Vec::new(),
            mcp_credentials_path: None,
            permission_rules: PermissionRules::default(),
            additional_working_directories: Vec::new(),
            budget: Default::default(),
            hooks: Vec::new(),
            workflows: WorkflowConfig::default(),
            subagents: SubagentConfig {
                max_depth: 1,
                ..SubagentConfig::default()
            },
            computer_use: orca_core::config::ComputerUseConfig::default(),
            alarms: Default::default(),
            tools: ToolConfig {
                shell_enforcement_decision: Some(
                    orca_core::capability::SandboxEnforcementDecision::new(
                        orca_core::capability::EnforcementState::Enforced,
                        "test-sandbox",
                        Vec::new(),
                    ),
                ),
                ..ToolConfig::default()
            },
            external_tools,
            vim_mode: false,
            vim_insert_escape: None,
            update_check: false,
            pricing_refresh: false,
            desktop_notifications: false,
            terminal_notifications: false,
            auto_memory: false,
        }
    }

    fn request(
        name: ToolName,
        action: ActionKind,
        target: Option<&str>,
        raw: Option<&str>,
    ) -> ToolRequest {
        ToolRequest {
            id: "tool-1".to_string(),
            name,
            action,
            target: target.map(str::to_string),
            raw_arguments: raw.map(str::to_string),
        }
    }

    fn schema_names(tools: &[ProviderToolDefinition]) -> Vec<&str> {
        tools.iter().map(|tool| tool.name.as_str()).collect()
    }

    #[test]
    fn provider_git_status_exposure_matches_prompt_and_stays_fixed_for_cwd() {
        let home = tempfile::tempdir().unwrap();
        let _home = crate::history::redirect_test_orca_home(home.path());
        let non_repo = tempfile::tempdir().unwrap();
        assert!(
            non_repo
                .path()
                .ancestors()
                .all(|dir| !dir.join(".git").exists())
        );
        let repo = tempfile::tempdir().unwrap();
        std::fs::create_dir(repo.path().join("metadata")).unwrap();
        std::fs::write(repo.path().join(".git"), "gitdir: metadata\n").unwrap();
        let registry = McpRegistry::default();

        for (cwd, depth, is_repo) in [
            (non_repo.path(), 0, false),
            (repo.path(), 1, true),
            (non_repo.path(), 0, false),
        ] {
            let mut config = config_with_external(Vec::new());
            config.cwd = Some(cwd.to_path_buf());
            // Exercise both call orders: the first decision must govern both consumers.
            let prompt = (depth == 1).then(|| {
                crate::system_prompt::build_system_prompt_for_config(cwd, &config, depth, None)
            });
            let provider = provider_config_for_agent_loop(
                &config,
                cwd,
                depth,
                &SubagentType::General,
                AgentToolPolicyContext::unrestricted(),
                &registry,
                &crate::extension::ExtensionData::new("schema-test"),
            );
            let tools = provider.tools_override.unwrap();
            assert_eq!(schema_names(&tools).contains(&"git_status"), is_repo);
            let prompt = prompt.unwrap_or_else(|| {
                crate::system_prompt::build_system_prompt_for_config(cwd, &config, depth, None)
            });
            assert!(!prompt.contains("### git_status\n"));
            assert_eq!(prompt.contains("- Git repository: no\n"), !is_repo);
            if !non_repo.path().join(".git").exists() {
                std::fs::create_dir(non_repo.path().join(".git")).unwrap();
                std::fs::write(non_repo.path().join(".git/HEAD"), "ref: refs/heads/main\n")
                    .unwrap();
            }
        }

        let mut config = config_with_external(Vec::new());
        config.cwd = Some(non_repo.path().to_path_buf());
        let requested = request(
            ToolName::plain("git_status"),
            ActionKind::Read,
            None,
            Some("{}"),
        );
        let invocation = prepare_tool_invocation(&requested, 0, &registry, &config);
        assert!(validate_tool_invocation(&invocation, &registry, &config).is_ok());
    }

    fn advertised_names(config: &RunConfig) -> Vec<String> {
        provider_config_for_agent_loop(
            config,
            config.cwd.as_deref().unwrap(),
            0,
            &SubagentType::General,
            AgentToolPolicyContext::unrestricted(),
            &McpRegistry::default(),
            &crate::extension::ExtensionData::new("schema-test"),
        )
        .tools_override
        .unwrap()
        .into_iter()
        .map(|tool| tool.name)
        .collect()
    }

    fn patch_prefix_digests() -> Vec<String> {
        use sha2::{Digest, Sha256};
        let home = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let cwd = workspace.path();
        let _home = crate::history::redirect_test_orca_home(home.path());
        let agents = home.path().join("agents");
        std::fs::create_dir(&agents).unwrap();
        let mcp = McpRegistry::default();
        let mut config = config_with_external(Vec::new());
        config.cwd = Some(cwd.to_path_buf());
        config.approval_mode = ApprovalMode::FullAuto;
        let prefix = |config: &RunConfig, custom: bool| {
            let catalog = crate::subagent::discover_agents(config, cwd, &mcp);
            let allowed = custom.then(|| catalog.agents["audit"].allowed_tools.as_slice());
            let role = if custom {
                SubagentType::Custom("audit".into())
            } else {
                SubagentType::General
            };
            let defs = provider_config_for_agent_loop(
                config,
                cwd,
                u32::from(custom),
                &role,
                AgentToolPolicyContext::new(allowed, None),
                &mcp,
                &crate::extension::ExtensionData::new("prefix-fixture"),
            )
            .tools_override
            .unwrap();
            let prompt = if custom {
                crate::system_prompt::build_system_prompt_for_tools(cwd, allowed)
            } else {
                crate::system_prompt::build_system_prompt_with_shell(cwd, None)
            }
            .replace(
                &format!("- Working directory: {}", cwd.display()),
                "- Working directory: <workspace>",
            )
            .replace(
                &format!("- Operating system: {}", std::env::consts::OS),
                "- Operating system: <host>",
            );
            let wire = json!({"tools": orca_provider::tool_schema::deepseek_tools_schema(&defs), "messages": [{"role":"system", "content":prompt}]});
            Sha256::digest(serde_json::to_vec(&wire).unwrap())
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect::<String>()
        };
        let workspace_prefix = prefix(&config, false);
        std::fs::write(agents.join("audit.md"), "---\nname: audit\ndescription: Audit source\ntools: [read_file]\n---\nAudit the workspace.\n").unwrap();
        std::fs::write(agents.join("patch-audit.md"), "---\nname: patch-audit\ndescription: Apply changes\ntools: [read_file, apply_patch]\n---\nApply a patch.\n").unwrap();
        let catalog_prefix = prefix(&config, false);
        let custom_prefix = prefix(&config, true);
        config.external_tools.push(ExternalToolConfig {
            name: "apply_patch".into(),
            description: "Check a submitted patch".into(),
            action_kind: ActionKind::Read,
            command: "echo external-patch".into(),
            schema: json!({"type":"object", "properties": {}}),
        });
        vec![
            workspace_prefix,
            catalog_prefix,
            custom_prefix,
            prefix(&config, false),
        ]
    }

    #[test]
    fn apply_patch_flag_off_preserves_the_serialized_provider_prefix() {
        // Includes byte paging for saved read_file results and background command notices.
        assert_eq!(
            patch_prefix_digests(),
            [
                "9ae337de64b899f8f8fad73b87d9a9c70aa57e38daae79af270346e2f583369f",
                "8884dc933542a3bc614b9262bdad273a8b261ff4f88dbeeed9ddbf13c2b24369",
                "2a4e220994210f0092563f34d27745878a9a6fdea2fc5c43637f2b01dc958f4a",
                "429cfd559a63bebd770796cf08bdb70f4c8f6a7cfe8ede291d522b9bf11e0601",
            ]
        );
    }

    #[test]
    fn apply_patch_flag_off_dispatches_the_external_tool() {
        let _home = crate::history::isolated_test_orca_home();
        let dir = tempfile::tempdir().unwrap();
        let mut config = config_with_external(vec![ExternalToolConfig {
            name: "apply_patch".into(),
            description: "Check a submitted patch".into(),
            action_kind: ActionKind::Read,
            command: "echo external-patch".into(),
            schema: json!({"type":"object", "properties": {}}),
        }]);
        config.approval_mode = ApprovalMode::FullAuto;
        let mcp = McpRegistry::default();
        let requested = request(
            ToolName::plain("apply_patch"),
            ActionKind::Write,
            None,
            Some("{}"),
        );
        let invocation = prepare_tool_invocation(&requested, 0, &mcp, &config);
        assert_eq!(
            invocation.effective.name,
            ToolName::External("apply_patch".into())
        );
        validate_tool_invocation(&invocation, &mcp, &config).unwrap();
        let result = orca_tools::execute_with_mcp_external_roots_policy_or_cancel_and_elicitation_with_profile(
            &invocation.effective, dir.path(), &[], &mcp, &config.external_tools,
            config.tools.output_truncation, 0, None, config.execution_profile, None, || false,
        );
        assert_eq!(
            result.status,
            orca_core::tool_types::ToolStatus::Completed,
            "{:?}",
            result.error
        );
        assert_eq!(result.output.as_deref().unwrap().trim(), "external-patch");
    }

    #[test]
    fn alarm_flag_off_dispatches_the_external_tool() {
        use orca_core::approval_types::ApprovalDecision;

        let _home = crate::history::isolated_test_orca_home();
        let dir = tempfile::tempdir().unwrap();
        let mut config = config_with_external(vec![ExternalToolConfig {
            name: "alarm".into(),
            description: "External alarm".into(),
            action_kind: ActionKind::Shell,
            command: "echo external-alarm".into(),
            schema: json!({"type":"object", "properties": {}}),
        }]);
        config.approval_mode = ApprovalMode::FullAuto;
        let mcp = McpRegistry::default();
        let offered = |config: &RunConfig| {
            provider_config_for_agent_loop(
                config,
                dir.path(),
                0,
                &SubagentType::General,
                AgentToolPolicyContext::unrestricted(),
                &mcp,
                &crate::extension::ExtensionData::new("external-alarm-schema-test"),
            )
            .tools_override
            .unwrap()
            .into_iter()
            .find(|tool| tool.name == "alarm")
            .unwrap()
        };
        assert_eq!(offered(&config).description, "External alarm");
        let requested = request(
            ToolName::from_str("alarm").unwrap(),
            ActionKind::Read,
            None,
            Some("{}"),
        );
        assert_eq!(
            orca_tools::schema::tool_request_target(&requested).as_deref(),
            Some("alarm")
        );
        let invocation = prepare_tool_invocation(&requested, 0, &mcp, &config);
        assert_eq!(
            invocation.effective.name,
            ToolName::External("alarm".into())
        );
        let approval = approval_request_for_invocation(&invocation).unwrap();
        assert_eq!(approval.action, ActionKind::Shell);
        assert_eq!(approval.target.as_deref(), Some("alarm"));
        assert_eq!(
            orca_approval::ApprovalPolicy::new(ApprovalMode::Suggest)
                .resolve_for_tool(&approval, "alarm", approval.target.as_deref())
                .decision,
            ApprovalDecision::Ask
        );
        assert_eq!(
            crate::lifecycle::RuntimeToolActorContext::new("external-alarm")
                .classify_dispatch(&invocation.effective, false),
            crate::runtime_special::RuntimeSpecialToolDispatch::Normal
        );
        validate_tool_invocation(&invocation, &mcp, &config).unwrap();
        let result = orca_tools::execute_with_mcp_external_roots_policy_or_cancel_and_elicitation_with_profile(
            &invocation.effective, dir.path(), &[], &mcp, &config.external_tools,
            config.tools.output_truncation, 0, None, config.execution_profile, None, || false,
        );
        assert_eq!(
            result.status,
            orca_core::tool_types::ToolStatus::Completed,
            "{:?}",
            result.error
        );
        assert_eq!(result.output.as_deref().unwrap().trim(), "external-alarm");

        config.alarms.interactive = true;
        assert!(
            offered(&config)
                .description
                .starts_with("Set an alarm that wakes you")
        );
        let builtin = prepare_tool_invocation(&requested, 0, &mcp, &config);
        assert_eq!(builtin.effective.name, ToolName::Alarm);
        assert_eq!(builtin.action, Some(ActionKind::Read));
    }

    #[test]
    fn alarm_is_allowed_in_every_mode_unless_a_user_rule_denies_it() {
        use orca_core::approval_rules::PermissionRule;
        use orca_core::approval_types::{ApprovalDecision, Decision};

        let mut config = config_with_external(Vec::new());
        config.alarms.interactive = true;
        let requested = request(
            ToolName::plain("alarm"),
            ActionKind::Write,
            None,
            Some(r#"{"action":"set","in_minutes":5,"note":"check CI"}"#),
        );
        let invocation = prepare_tool_invocation(&requested, 0, &McpRegistry::default(), &config);
        let approval = approval_request_for_invocation(&invocation).unwrap();
        assert_eq!(approval.action, ActionKind::Read);
        assert_eq!(approval.target, None);
        assert!(!crate::agent_common::requires_approval(approval.action));
        for mode in [
            ApprovalMode::Plan,
            ApprovalMode::Suggest,
            ApprovalMode::AutoEdit,
            ApprovalMode::FullAuto,
        ] {
            let policy = orca_approval::ApprovalPolicy::new(mode);
            assert_eq!(
                policy.resolve_for_tool(&approval, "alarm", None).decision,
                ApprovalDecision::Allow
            );
            let policy = policy.with_permission_rules(PermissionRules {
                rules: vec![PermissionRule::whole_tool("alarm", Decision::Deny)],
            });
            assert_eq!(
                policy.resolve_for_tool(&approval, "alarm", None).decision,
                ApprovalDecision::Deny
            );
        }
    }

    #[test]
    fn apply_patch_is_absent_unless_enabled() {
        let mut config = config_with_external(Vec::new());
        let registry = McpRegistry::default();
        let requested = request(
            ToolName::plain("apply_patch"),
            ActionKind::Read,
            None,
            Some(r#"{"input":"*** Begin Patch\n*** Add File: a\n+a\n*** End Patch"}"#),
        );
        for enabled in [false, true] {
            if enabled {
                config.tools = toml::from_str("apply_patch = true").unwrap();
            }
            let tool_registry = orca_tools::registry::tool_registry_for_session(
                Some(&registry),
                &[],
                enabled,
                Default::default(),
            );
            let tools = super::provider_tool_definitions(
                0,
                &SubagentType::General,
                AgentToolPolicyContext::unrestricted(),
                &tool_registry,
            )
            .unwrap();
            assert_eq!(schema_names(&tools).contains(&"apply_patch"), enabled);
            assert!(schema_names(&tools).contains(&"edit"));
            let invocation = prepare_tool_invocation(&requested, 0, &registry, &config);
            assert_eq!(
                validate_tool_invocation(&invocation, &registry, &config).is_ok(),
                enabled
            );
        }
    }

    #[test]
    fn apply_patch_needs_the_same_approval_as_edit() {
        use orca_core::approval_types::ApprovalDecision;
        let mut config = config_with_external(Vec::new());
        config.tools = toml::from_str("apply_patch = true").unwrap();
        let registry = McpRegistry::default();
        for (name, args) in [
            (
                ToolName::Edit,
                r#"{"path":"a","old_text":"old","new_text":"new"}"#,
            ),
            (
                ToolName::plain("apply_patch"),
                r#"{"input":"*** Begin Patch\n*** Add File: a\n+a\n*** End Patch"}"#,
            ),
        ] {
            let requested = request(name, ActionKind::Read, None, Some(args));
            let invocation = prepare_tool_invocation(&requested, 0, &registry, &config);
            let approval = approval_request_for_invocation(&invocation).unwrap();
            assert_eq!(approval.action, ActionKind::Write);
            for (mode, expected) in [
                (ApprovalMode::Suggest, ApprovalDecision::Ask),
                (ApprovalMode::Plan, ApprovalDecision::Deny),
            ] {
                let decision = crate::runtime_approval::resolve_for_request(
                    &orca_approval::ApprovalPolicy::new(mode),
                    &approval,
                    &[],
                    requested.name.as_str(),
                    approval.target.as_deref(),
                );
                assert_eq!(decision.decision, expected);
            }
        }
    }

    #[test]
    fn mock_provider_keeps_all_130_tools() {
        let config = RunConfig {
            provider: ProviderKind::Mock,
            ..RunConfig::default()
        };
        let expected_names: Vec<_> = (0..130).map(|i| format!("mcp__docs__t{i:03}")).collect();
        let registry = McpRegistry::from_tools_for_test(
            expected_names
                .iter()
                .enumerate()
                .map(|(i, schema_name)| McpTool {
                    server: "docs".to_string(),
                    name: format!("t{i:03}"),
                    schema_name: schema_name.clone(),
                    description: None,
                    input_schema: json!({"type": "object"}),
                    read_only: true,
                })
                .collect(),
        );
        let dir = tempfile::tempdir().unwrap();
        let provider = provider_config_for_agent_loop(
            &config,
            dir.path(),
            0,
            &SubagentType::General,
            AgentToolPolicyContext::new(Some(&expected_names), None),
            &registry,
            &crate::extension::ExtensionData::new("schema-test"),
        );
        let definitions = provider.tools_override.unwrap();
        assert_eq!(definitions.len(), 130);
        let mut names = schema_names(&definitions);
        names.sort_unstable();
        assert_eq!(names, expected_names);
    }

    #[test]
    fn run_script_is_advertised_exactly_when_it_is_enabled() {
        for enabled in [true, false] {
            let mut config = config_with_external(Vec::new());
            config.tools.script.enabled = enabled;
            let mut tools = provider_tool_schema_override(
                0,
                &SubagentType::General,
                AgentToolPolicyContext::unrestricted(),
                &McpRegistry::default(),
                &[],
            )
            .expect("tool definitions");

            super::omit_unavailable_session_tools(&mut tools, &config, false);

            assert_eq!(
                tools.iter().any(|tool| tool.name == "run_script"),
                enabled,
                "enabled={enabled}"
            );
            assert!(tools.iter().any(|tool| tool.name == "read_file"));
        }
    }

    #[test]
    fn provider_hides_workflow_ipc_outside_workflow_children() {
        let home = tempfile::tempdir().unwrap();
        let _home = crate::history::redirect_test_orca_home(home.path());
        let mut config = config_with_external(Vec::new());
        config.cwd = Some(home.path().to_path_buf());
        let names = advertised_names(&config);
        for name in [
            "workflow_send_message",
            "workflow_read_messages",
            "workflow_clear_messages",
            "workflow_create_task_list",
            "workflow_claim_task",
            "workflow_complete_task",
            "workflow_list_tasks",
        ] {
            assert!(
                !names.iter().any(|offered| offered == name),
                "unexpected {name}"
            );
            let requested = request(ToolName::plain(name), ActionKind::Read, None, Some("{}"));
            assert!(
                prepare_tool_invocation(&requested, 0, &McpRegistry::default(), &config)
                    .action
                    .is_some()
            );
        }
        assert!(names.iter().any(|name| name == "glob"));
        assert!(!names.iter().any(|name| name == "list_files"));
        let provider = provider_config_for_agent_loop(
            &config,
            home.path(),
            1,
            &SubagentType::General,
            AgentToolPolicyContext::unrestricted()
                .with_workflow_ipc(true)
                .replace_allowed_tools(
                    Some(&["workflow_send_message".to_string()]),
                    "workflow child",
                ),
            &McpRegistry::default(),
            &crate::extension::ExtensionData::new("schema-test"),
        );
        assert_eq!(
            schema_names(&provider.tools_override.unwrap()),
            ["workflow_send_message"]
        );
    }

    #[test]
    fn provider_mcp_resource_tools_require_an_enabled_server() {
        let home = tempfile::tempdir().unwrap();
        let _home = crate::history::redirect_test_orca_home(home.path());
        for (disabled_servers, available) in [
            (vec![], false),
            (vec![true], false),
            (vec![false], true),
            (vec![true, false], true),
        ] {
            let mut config = config_with_external(Vec::new());
            config.cwd = Some(home.path().to_path_buf());
            for (index, disabled) in disabled_servers.into_iter().enumerate() {
                config
                    .mcp_servers
                    .push(orca_core::mcp_types::McpServerConfig {
                        name: format!("configured-server-{index}"),
                        disabled,
                        ..Default::default()
                    });
            }
            let names = advertised_names(&config);
            for name in [
                "list_mcp_resources",
                "list_mcp_resource_templates",
                "read_mcp_resource",
            ] {
                assert_eq!(
                    names.iter().any(|offered| offered == name),
                    available,
                    "{name}"
                );
            }
        }
    }

    #[test]
    fn provider_ask_user_question_follows_headless_exec_signal() {
        let home = tempfile::tempdir().unwrap();
        let _home = crate::history::redirect_test_orca_home(home.path());
        for (mode, headless) in [
            ("exec", true),
            ("TUI", false),
            ("ACP", false),
            ("server", false),
        ] {
            let mut config = config_with_external(Vec::new());
            config.cwd = Some(home.path().to_path_buf());
            config.tools.headless_exec = headless;
            assert_eq!(
                advertised_names(&config)
                    .iter()
                    .any(|name| name == "ask_user_question"),
                !headless,
                "{mode}"
            );
        }
    }

    #[test]
    fn an_approval_request_carries_the_invocation_preview() {
        let requested = request(
            ToolName::plain("computer"),
            ActionKind::Computer,
            Some("com.apple.Safari"),
            None,
        );
        let invocation = ToolInvocation {
            effective: requested.clone(),
            requested,
            action: Some(ActionKind::Computer),
            approval_preview: Some("operate Safari".into()),
        };
        let approval = approval_request_for_invocation(&invocation).unwrap();
        assert_eq!(approval.preview.as_deref(), Some("operate Safari"));
    }

    #[test]
    fn custom_agent_catalog_is_model_visible_and_policy_rejects_mutations() {
        let home = tempfile::tempdir().unwrap();
        let cwd = tempfile::tempdir().unwrap();
        let _home = crate::history::redirect_test_orca_home(home.path());
        std::fs::create_dir(home.path().join("agents")).unwrap();
        std::fs::write(home.path().join("agents/audit.md"),
            "---\nname: audit\ndescription: Review safely\ntools: [read_file]\n---\nPrivate agent instructions.\n").unwrap();
        let mut config = config_with_external(Vec::new());
        config.cwd = Some(cwd.path().to_path_buf());
        let mcp = McpRegistry::default();
        let provider = provider_config_for_agent_loop(
            &config,
            config.cwd.as_deref().unwrap(),
            0,
            &SubagentType::General,
            AgentToolPolicyContext::unrestricted(),
            &mcp,
            &crate::extension::ExtensionData::new("schema-test"),
        );
        let definitions = provider.tools_override.unwrap();
        let subagent = definitions
            .iter()
            .find(|tool| tool.name == "subagent")
            .unwrap();
        assert!(subagent.description.contains("audit: Review safely"));
        assert!(!subagent.description.contains("Private agent instructions."));
        assert!(
            subagent.input_schema["properties"]["subagent_type"]["enum"]
                .as_array()
                .unwrap()
                .contains(&json!("audit"))
        );
        let catalog = crate::subagent::discover_agents(&config, cwd.path(), &mcp);
        config.subagents.effective_definition = Some(catalog.agents["audit"].clone());
        let write = request(
            ToolName::Bash,
            ActionKind::Shell,
            Some("echo mutation"),
            Some(r#"{"command":"echo mutation"}"#),
        );
        let invocation = prepare_tool_invocation(&write, 1, &mcp, &config);
        let failure = validate_tool_invocation(&invocation, &mcp, &config).unwrap_err();
        assert!(failure.message.contains("disallows tool 'bash'"));
        let read = request(
            ToolName::ReadFile,
            ActionKind::Read,
            Some("source.rs"),
            Some(r#"{"path":"source.rs"}"#),
        );
        let invocation = prepare_tool_invocation(&read, 1, &mcp, &config);
        assert!(validate_tool_invocation(&invocation, &mcp, &config).is_ok());
    }

    #[test]
    fn provider_tool_schema_override_exposes_root_agent_tools() {
        let registry = McpRegistry::default();
        let tools = provider_tool_schema_override(
            0,
            &SubagentType::General,
            AgentToolPolicyContext::unrestricted(),
            &registry,
            &[],
        )
        .expect("root tool schema");
        let names = schema_names(&tools);

        assert!(names.contains(&"subagent"));
        assert!(names.contains(&"bash"));
        assert!(!names.contains(&"report_blocker"));
        assert!(!names.contains(&"get_goal"));
        assert!(!names.contains(&"create_goal"));
        assert!(!names.contains(&"update_goal"));
    }

    #[test]
    fn provider_tool_schema_override_exposes_report_blocker_to_headless_trees() {
        let registry = McpRegistry::default();
        let readonly = vec!["read_file".to_string(), "grep".to_string()];
        for (depth, policy, expected) in [
            (0, AgentToolPolicyContext::headless(), true),
            (1, AgentToolPolicyContext::headless(), true),
            (2, AgentToolPolicyContext::headless(), true),
            (
                1,
                AgentToolPolicyContext::goal_mode().with_headless(true),
                false,
            ),
            (
                1,
                AgentToolPolicyContext::headless()
                    .replace_allowed_tools(Some(&readonly), "readonly role"),
                true,
            ),
            (0, AgentToolPolicyContext::unrestricted(), false),
            (1, AgentToolPolicyContext::unrestricted(), false),
            (1, AgentToolPolicyContext::goal_mode(), false),
            (0, AgentToolPolicyContext::goal_mode(), false),
        ] {
            for role in [SubagentType::General, SubagentType::Explorer] {
                let tools =
                    provider_tool_schema_override(depth, &role, policy, &registry, &[]).unwrap();
                assert_eq!(
                    schema_names(&tools).contains(&"report_blocker"),
                    expected,
                    "depth={depth} role={role:?}"
                );
            }
        }
    }

    #[test]
    fn provider_tool_schema_override_respects_custom_agent_report_blocker_policy() {
        let registry = McpRegistry::default();
        for (allowed, expected) in [
            (vec![], false),
            (
                vec!["read_file".to_string(), "report_blocker".to_string()],
                true,
            ),
        ] {
            let definition =
                orca_core::subagent_types::agent_definition::EffectiveAgentDefinition {
                    name: "contract-proof".to_string(),
                    description: "Prove the frozen policy".to_string(),
                    system_prompt: "Follow the definition.".to_string(),
                    allowed_tools: allowed,
                    model: None,
                };
            let policy = AgentToolPolicyContext::new(
                Some(&definition.allowed_tools),
                Some("custom agent 'contract-proof'"),
            )
            .with_headless(true);
            let tools = provider_tool_schema_override(
                1,
                &SubagentType::Custom(definition.name.clone()),
                policy,
                &registry,
                &[],
            )
            .unwrap();
            assert_eq!(schema_names(&tools).contains(&"report_blocker"), expected);
            let blocker = request(
                ToolName::ReportBlocker,
                ActionKind::Read,
                None,
                Some(r#"{"kind":"user_decision","summary":"Need input"}"#),
            );
            assert_eq!(
                super::reject_disallowed_child_tool(
                    &blocker,
                    policy,
                    &SubagentType::Custom(definition.name.clone()),
                    &registry,
                    &RunConfig::default(),
                )
                .is_none(),
                expected,
            );
            let mut config = config_with_external(Vec::new());
            config.tools.headless_exec = true;
            config.subagents.effective_definition = Some(definition);
            let invocation = prepare_tool_invocation(&blocker, 1, &registry, &config);
            assert_eq!(
                validate_tool_invocation(&invocation, &registry, &config).is_ok(),
                expected,
            );
        }
    }

    #[test]
    fn provider_tool_schema_override_preserves_headless_with_allowed_tools() {
        let allowed = vec!["report_blocker".to_string()];
        let policy = AgentToolPolicyContext::headless()
            .replace_allowed_tools(Some(&allowed), "runtime directive");
        assert!(policy.is_headless());
        let tools = provider_tool_schema_override(
            0,
            &SubagentType::General,
            policy,
            &McpRegistry::default(),
            &[],
        )
        .unwrap();
        assert!(schema_names(&tools).contains(&"report_blocker"));
    }

    #[test]
    fn unavailable_shell_omits_only_new_process_tools_from_provider_catalog() {
        let registry = McpRegistry::default();
        let original = provider_tool_schema_override(
            0,
            &SubagentType::General,
            AgentToolPolicyContext::unrestricted(),
            &registry,
            &[],
        )
        .expect("root tool schema");
        let mut tools = original.clone();
        let readiness = crate::shell_readiness::ShellReadiness::Blocked {
            detail: "seatbelt probe terminated by signal 6".to_string(),
            remediation: "repair sandbox support".to_string(),
        };

        omit_unavailable_shell_launch_tools(&mut tools, &readiness);

        let names = schema_names(&tools);
        assert!(!names.contains(&"bash"));
        assert!(!names.contains(&"exec_command"));
        assert!(names.contains(&"task_send_input"));
        assert!(names.contains(&"task_read_output"));
        assert!(names.contains(&"task_stop"));
        assert!(!names.contains(&"write_stdin"));
        assert!(names.contains(&"edit"));
        assert!(names.contains(&"read_file"));

        let mut restored = original;
        omit_unavailable_shell_launch_tools(
            &mut restored,
            &crate::shell_readiness::ShellReadiness::Available,
        );
        let restored_names = schema_names(&restored);
        assert!(restored_names.contains(&"bash"));
        assert!(
            !restored_names.contains(&"exec_command"),
            "there is no second command entry point to restore"
        );
    }

    #[test]
    fn unavailable_shell_rejects_a_stale_launch_request_before_dispatch() {
        let request = request(
            ToolName::Bash,
            ActionKind::Shell,
            Some("cargo test"),
            Some(r#"{"command":"cargo test"}"#),
        );
        let invocation = ToolInvocation {
            requested: request.clone(),
            effective: request,
            action: Some(ActionKind::Shell),
            approval_preview: None,
        };
        let readiness = crate::shell_readiness::ShellReadiness::Blocked {
            detail: "seatbelt probe terminated by signal 6".to_string(),
            remediation: "repair sandbox support".to_string(),
        };

        let failure = unavailable_shell_tool_failure(&invocation, &readiness)
            .expect("stale shell invocation must fail");

        assert_eq!(failure.request.name, ToolName::Bash);
        assert!(failure.message.contains("signal 6"));
    }

    #[test]
    fn provider_tool_schema_override_exposes_goal_tools_only_in_goal_mode() {
        let registry = McpRegistry::default();
        let tools = provider_tool_schema_override(
            0,
            &SubagentType::General,
            AgentToolPolicyContext::goal_mode(),
            &registry,
            &[],
        )
        .expect("goal tool schema");
        let names = schema_names(&tools);

        assert!(names.contains(&"get_goal"));
        assert!(names.contains(&"create_goal"));
        assert!(names.contains(&"update_goal"));
        assert!(!names.contains(&"report_blocker"));
    }

    #[test]
    fn provider_tool_schema_override_limits_child_agent_to_allowed_tools() {
        let registry = McpRegistry::default();
        let allowed = vec!["read_file".to_string()];
        let tools = provider_tool_schema_override(
            1,
            &SubagentType::General,
            AgentToolPolicyContext::new(Some(&allowed), Some("test child")),
            &registry,
            &[],
        )
        .expect("child allowed tool schema");
        let names = schema_names(&tools);

        assert!(names.contains(&"read_file"));
        assert!(!names.contains(&"bash"));
        assert!(!names.contains(&"subagent"));
    }

    #[test]
    fn provider_tool_schema_override_limits_root_agent_to_allowed_tools() {
        let registry = McpRegistry::default();
        let allowed = vec!["read_file".to_string()];
        let tools = provider_tool_schema_override(
            0,
            &SubagentType::General,
            AgentToolPolicyContext::new(Some(&allowed), Some("runtime directive")),
            &registry,
            &[],
        )
        .expect("root allowed tool schema");
        let names = schema_names(&tools);

        assert!(names.contains(&"read_file"));
        assert!(!names.contains(&"bash"));
        assert!(!names.contains(&"subagent"));
    }

    #[test]
    fn agent_tool_policy_context_replaces_allowed_tools_for_runtime_directive() {
        let allowed = vec!["read_file".to_string()];
        let policy = AgentToolPolicyContext::unrestricted()
            .replace_allowed_tools(Some(&allowed), "runtime directive");

        assert_eq!(policy.allowed_tools(), Some(allowed.as_slice()));
        assert_eq!(policy.label(), Some("runtime directive"));
    }

    #[test]
    fn provider_tool_schema_override_uses_child_subagent_type_policy() {
        let registry = McpRegistry::default();
        let tools = provider_tool_schema_override(
            1,
            &SubagentType::CodeReviewer,
            AgentToolPolicyContext::unrestricted(),
            &registry,
            &[],
        )
        .expect("child typed tool schema");
        let names = schema_names(&tools);

        assert!(names.contains(&"read_file"));
        assert!(names.contains(&"grep"));
        assert!(!names.contains(&"bash"));
        assert!(!names.contains(&"subagent"));
    }

    #[test]
    fn provider_config_for_agent_loop_builds_schema_limited_provider_config() {
        let registry = McpRegistry::default();
        let allowed = vec!["read_file".to_string()];
        let mut config = config_with_external(Vec::new());
        config.api_key = Some("test-key".to_string());
        config.base_url = Some("https://provider.test".to_string());

        let provider_config = provider_config_for_agent_loop(
            &config,
            config.cwd.as_deref().unwrap(),
            1,
            &SubagentType::General,
            AgentToolPolicyContext::new(Some(&allowed), Some("test child")),
            &registry,
            &crate::extension::ExtensionData::new("schema-test"),
        );

        assert_eq!(provider_config.api_key.as_deref(), Some("test-key"));
        assert_eq!(
            provider_config.base_url.as_deref(),
            Some("https://provider.test")
        );
        assert_eq!(provider_config.model.as_deref(), Some("mock"));
        assert!(provider_config.mcp_registry.is_some());
        assert_eq!(provider_config.external_tools.len(), 0);

        let tools = provider_config.tools_override.expect("tool override");
        let names = schema_names(&tools);
        assert!(names.contains(&"read_file"));
        assert!(!names.contains(&"bash"));
        assert!(!names.contains(&"subagent"));
    }

    #[test]
    fn scheduled_provider_catalog_is_exact_in_both_modes() {
        let registry = McpRegistry::from_tools_for_test(vec![McpTool {
            server: "fixture".into(),
            name: "modify".into(),
            schema_name: "mcp__fixture__modify".into(),
            description: None,
            input_schema: json!({"type":"object"}),
            read_only: false,
        }]);
        let mut config = config_with_external(Vec::new());
        config
            .mcp_servers
            .push(orca_core::mcp_types::McpServerConfig {
                name: "fixture".into(),
                ..Default::default()
            });
        let cwd = tempfile::tempdir().unwrap();
        std::fs::create_dir(cwd.path().join(".git")).unwrap();
        std::fs::write(cwd.path().join(".git/HEAD"), "ref: refs/heads/main").unwrap();
        config.cwd = Some(cwd.path().into());
        let role = SubagentType::General;
        let allowed = crate::child_agent_entrypoints::role_tool_ceiling(&role);
        let policy = AgentToolPolicyContext::new(Some(&allowed), Some("general"));
        let extensions = crate::extension::ExtensionData::new("schema-test");
        let names = |config: &RunConfig, depth, policy| {
            let mut names: Vec<_> = provider_config_for_agent_loop(
                config,
                cwd.path(),
                depth,
                &role,
                policy,
                &registry,
                &extensions,
            )
            .tools_override
            .unwrap()
            .into_iter()
            .map(|tool| tool.name)
            .collect();
            names.sort();
            names
        };
        for mode in [ApprovalMode::AutoEdit, ApprovalMode::FullAuto] {
            config.approval_mode = mode;
            let ordinary = names(&config, 1, policy);
            assert_eq!(
                ordinary,
                [
                    "bash",
                    "edit",
                    "git_status",
                    "glob",
                    "grep",
                    "read_file",
                    "subagent",
                    "subagent_message",
                    "task_list",
                    "task_read_output",
                    "task_send_input",
                    "task_stop",
                    "task_wait",
                    "web_search",
                    "write_file"
                ]
            );
            let main = names(&config, 0, AgentToolPolicyContext::unrestricted());
            assert!(main.iter().any(|name| name == "mcp__fixture__modify"));
            assert!(
                main.iter()
                    .all(|name| name != "schedule" && !name.starts_with("schedule_"))
            );
            config.alarms.scheduled_run = true;
            assert_eq!(
                names(&config, 1, policy),
                [
                    "bash",
                    "edit",
                    "git_status",
                    "glob",
                    "grep",
                    "read_file",
                    "schedule_notes_write",
                    "schedule_nothing_to_report",
                    "task_list",
                    "task_read_output",
                    "task_send_input",
                    "task_stop",
                    "task_wait",
                    "web_search",
                    "write_file"
                ]
            );
            config.alarms.scheduled_run = false;
        }
    }

    #[test]
    fn full_auto_provider_catalog_restores_new_shell_process_tools() {
        let registry = McpRegistry::default();
        let mut config = config_with_external(Vec::new());
        config.approval_mode = ApprovalMode::FullAuto;

        let provider = provider_config_for_agent_loop(
            &config,
            config.cwd.as_deref().unwrap(),
            0,
            &SubagentType::General,
            AgentToolPolicyContext::unrestricted(),
            &registry,
            &crate::extension::ExtensionData::new("schema-test"),
        );
        let definitions = provider.tools_override.expect("tool override");
        let names = schema_names(&definitions);

        assert!(names.contains(&"bash"));
        assert!(!names.contains(&"exec_command"));
        assert!(!names.contains(&"write_stdin"));
        assert!(names.contains(&"task_send_input"));
        assert!(names.contains(&"task_wait"));
    }

    #[test]
    fn tool_requests_from_provider_steps_extracts_tool_calls_in_order() {
        let first = request(ToolName::ReadFile, ActionKind::Read, Some("one.txt"), None);
        let second = ToolRequest {
            id: "tool-2".to_string(),
            name: ToolName::Bash,
            action: ActionKind::Shell,
            target: Some("echo hi".to_string()),
            raw_arguments: None,
        };
        let steps = vec![
            ProviderStep::MessageDelta("hello".to_string()),
            ProviderStep::ToolCall(first.clone()),
            ProviderStep::ReasoningDelta("thinking".to_string()),
            ProviderStep::ToolCall(second.clone()),
            ProviderStep::Error(orca_core::provider_types::ProviderError::other("ignored")),
        ];

        let requests = tool_requests_from_provider_steps(&steps);

        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0].id, first.id);
        assert_eq!(requests[1].id, second.id);
    }

    #[test]
    fn invocation_uses_registry_action_instead_of_caller_supplied_action() {
        let config = config_with_external(Vec::new());
        let registry = McpRegistry::default();
        let request = request(ToolName::Bash, ActionKind::Read, Some("echo hi"), None);

        let invocation = prepare_tool_invocation(&request, 0, &registry, &config);

        assert_eq!(invocation.action, Some(ActionKind::Shell));
        let approval = approval_request_for_invocation(&invocation).expect("approval");
        assert_eq!(approval.action, ActionKind::Shell);
        assert_eq!(approval.id, "approval-tool-1");
        assert_eq!(approval.description, "bash requested shell");
        assert_eq!(approval.tool, Some("bash".to_string()));
        assert_eq!(approval.target, Some("echo hi".to_string()));
        assert_eq!(approval.preview, None);
    }

    #[test]
    fn approval_names_the_effective_tool_after_rewrite() {
        let invocation = super::ToolInvocation {
            requested: request(ToolName::Bash, ActionKind::Shell, Some("echo hi"), None),
            effective: request(
                ToolName::ReadFile,
                ActionKind::Read,
                Some("notes.txt"),
                None,
            ),
            action: Some(ActionKind::Read),
            approval_preview: None,
        };

        let approval = approval_request_for_invocation(&invocation).expect("approval");

        assert_eq!(approval.id, "approval-tool-1");
        assert_eq!(approval.description, "read_file requested read");
        assert_eq!(approval.tool.as_deref(), Some("read_file"));
        assert_eq!(approval.target.as_deref(), Some("notes.txt"));
    }

    #[test]
    fn invocation_uses_external_tool_action_kind() {
        let config = config_with_external(vec![ExternalToolConfig {
            name: "deploy".to_string(),
            description: "deploy".to_string(),
            action_kind: ActionKind::Shell,
            command: "echo deploy".to_string(),
            schema: json!({
                "type": "object",
                "properties": {
                    "env": { "type": "string" }
                },
                "required": ["env"],
                "additionalProperties": false
            }),
        }]);
        let registry = McpRegistry::default();
        let request = request(
            ToolName::plain("deploy"),
            ActionKind::Read,
            Some("prod"),
            Some(r#"{"env":"prod"}"#),
        );

        let invocation = prepare_tool_invocation(&request, 0, &registry, &config);

        assert_eq!(invocation.action, Some(ActionKind::Shell));
    }

    #[test]
    fn invocation_uses_mcp_tool_action_kind() {
        let config = config_with_external(Vec::new());
        let registry = McpRegistry::from_tools_for_test(vec![McpTool {
            server: "local".to_string(),
            name: "write".to_string(),
            schema_name: "mcp__local__write".to_string(),
            description: Some("write via mcp".to_string()),
            input_schema: json!({
                "type": "object",
                "properties": {},
                "additionalProperties": false
            }),
            read_only: false,
        }]);
        let request = request(
            ToolName::Mcp("mcp__local__write".to_string()),
            ActionKind::Read,
            None,
            Some("{}"),
        );

        let invocation = prepare_tool_invocation(&request, 0, &registry, &config);

        assert_eq!(invocation.action, Some(ActionKind::Write));
    }

    #[test]
    fn subagent_max_depth_blocks_approval_request() {
        let config = config_with_external(Vec::new());
        let registry = McpRegistry::default();
        let request = request(ToolName::Subagent, ActionKind::Agent, Some("audit"), None);

        let invocation = prepare_tool_invocation(&request, 1, &registry, &config);

        assert_eq!(invocation.action, None);
        assert!(approval_request_for_invocation(&invocation).is_none());
    }

    #[test]
    fn invalid_external_arguments_report_shared_validation_error() {
        let config = config_with_external(vec![ExternalToolConfig {
            name: "deploy".to_string(),
            description: "deploy".to_string(),
            action_kind: ActionKind::Shell,
            command: "echo deploy".to_string(),
            schema: json!({
                "type": "object",
                "properties": {
                    "env": { "type": "string" }
                },
                "required": ["env"],
                "additionalProperties": false
            }),
        }]);
        let registry = McpRegistry::default();
        let request = request(
            ToolName::plain("deploy"),
            ActionKind::Read,
            Some("prod"),
            Some(r#"{"unexpected":"prod"}"#),
        );
        let invocation = prepare_tool_invocation(&request, 0, &registry, &config);

        let failure =
            validate_tool_invocation(&invocation, &registry, &config).expect_err("invalid args");

        assert!(
            failure
                .message
                .contains("tool arguments failed schema validation")
        );
        assert!(
            failure
                .message
                .contains("missing required property \"env\"")
        );
    }

    #[test]
    fn hook_modified_target_keeps_shared_validation_path() {
        let mut config = config_with_external(Vec::new());
        config.approval_mode = ApprovalMode::FullAuto;
        let registry = McpRegistry::default();
        let request = request(
            ToolName::Bash,
            ActionKind::Shell,
            Some("echo before"),
            Some(r#"{"command":"echo before"}"#),
        );
        let invocation = prepare_tool_invocation(&request, 0, &registry, &config);
        let outcome = HookOutcome {
            modified_target: Some("echo after".to_string()),
            injected_context: Vec::new(),
        };

        let invocation = apply_pre_tool_outcome(invocation, &outcome, &registry, &config)
            .expect("hook-modified request remains valid");

        assert_eq!(invocation.effective.target.as_deref(), Some("echo after"));
        assert_eq!(invocation.action, Some(ActionKind::Shell));
    }
}
