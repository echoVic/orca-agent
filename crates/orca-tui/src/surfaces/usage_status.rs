use std::path::Path;
use std::time::Instant;

use orca_core::approval_types::ApprovalMode;
use orca_core::capability::ExecutionProfile;
use orca_core::config::RunConfig;
use orca_core::tool_types::ToolServiceUsage;
use orca_runtime::pricing::rates;
use orca_runtime::shell_session::ShellSandboxMode;
use ratatui::text::Line;

use super::SurfaceCommand;
use crate::chrome::MetaField;
use crate::command_surface::{
    CommandSurface, SurfaceData, SurfaceItem, SurfaceKind, SurfaceOutcome, SurfaceView,
    open_surface,
};
use crate::surface_actions::TuiHostActions;
use crate::types::AppState;

pub(super) const SHORTCUTS: &[(char, &str)] = &[('y', "copy the value")];

pub(crate) struct UsageStatusState {
    endpoint: String,
    folder_trust: &'static str,
    shell_sandbox: String,
    execution_profile: &'static str,
    permission_profile: String,
}

pub(crate) fn open(state: &mut AppState, config: &RunConfig, tab: usize) {
    let cwd = config
        .cwd
        .as_deref()
        .unwrap_or_else(|| Path::new(&state.cwd));
    let shell_sandbox = match orca_runtime::server::bash_sandbox_for_cwd(config, cwd) {
        Ok(sandbox) => match sandbox.mode {
            ShellSandboxMode::ReadOnly { .. } => "read-only",
            ShellSandboxMode::WorkspaceWrite { .. } => "workspace-write",
            ShellSandboxMode::DangerFullAccess => "danger-full-access",
        }
        .into(),
        Err(error) => format!("unavailable ({error})"),
    };
    let data = UsageStatusState {
        endpoint: crate::diagnostics::base_url_summary(config.base_url.as_deref()),
        folder_trust: if TuiHostActions::folder_is_trusted(cwd) {
            "trusted"
        } else {
            "untrusted"
        },
        shell_sandbox,
        execution_profile: match config.execution_profile {
            ExecutionProfile::ReadOnly => "read-only",
            ExecutionProfile::Workspace => "workspace",
            ExecutionProfile::TrustedHost => "trusted-host",
            ExecutionProfile::RemoteSandbox => "remote-sandbox",
        },
        permission_profile: config
            .active_permission_profile
            .as_ref()
            .map_or_else(|| "None".into(), |profile| profile.id.clone()),
    };
    open_surface(state, SurfaceKind::UsageStatus, tab, "");
    state.command_surface.as_mut().unwrap().data = SurfaceData::UsageStatus(data);
}

fn item(group: &str, label: &str, value: impl Into<String>) -> SurfaceItem {
    SurfaceItem {
        id: format!("{group}/{label}"),
        title: label.into(),
        group: Some(group.into()),
        marker: None,
        meta: vec![MetaField {
            text: value.into(),
            priority: 1,
        }],
    }
}

fn remaining_context(state: &AppState) -> String {
    let limit = state.context_limit_tokens();
    if limit == 0 {
        return "Unknown".into();
    }
    let remaining = limit.saturating_sub(state.context_used_tokens());
    format!("{remaining} left before compaction (compacts at {limit})")
}

fn status_items(state: &AppState, data: &UsageStatusState) -> Vec<SurfaceItem> {
    let sandbox = if state.approval_mode == ApprovalMode::FullAuto {
        format!(
            "{} (full-auto bypasses the folder-trust gate)",
            data.shell_sandbox
        )
    } else {
        data.shell_sandbox.clone()
    };
    let active = state
        .workflow_tasks()
        .iter()
        .filter(|task| task.status.is_active() || task.status.requires_attention())
        .count();
    vec![
        item(
            "Session",
            "Title",
            state.current_session_title().unwrap_or("Untitled"),
        ),
        item(
            "Session",
            "ID",
            state.current_session_id().unwrap_or("None"),
        ),
        item(
            "Model",
            "Model",
            format!("{} ({})", state.model_name, state.reasoning_effort.as_str()),
        ),
        item("Model", "Endpoint", &data.endpoint),
        item("Safety", "Mode", state.approval_mode.as_str()),
        item("Safety", "Folder trust", data.folder_trust),
        item("Safety", "Shell sandbox", sandbox),
        item("Safety", "Capability profile", data.execution_profile),
        item("Safety", "Permission profile", &data.permission_profile),
        item("Workspace", "Working directory", &state.cwd),
        item("Context", "Context left", remaining_context(state)),
        item(
            "Work",
            "Goal",
            state.current_goal().map_or("None", |goal| {
                orca_core::goal_types::goal_status_label(goal.status)
            }),
        ),
        item("Work", "Active tasks", active.to_string()),
        item(
            "Work",
            "Recoverable",
            if state.recoverable_operation_id().is_some() {
                "yes"
            } else {
                "no"
            },
        ),
    ]
}

fn usage_items(state: &AppState) -> Vec<SurfaceItem> {
    let usage = state.usage();
    let cache = (usage.input_tokens > 0)
        .then(|| {
            let hits = usage.cache_tokens.min(usage.input_tokens) as f64;
            format!("{:.1}%", 100.0 * hits / usage.input_tokens as f64)
        })
        .unwrap_or_else(|| "No input tokens yet".into());
    let unit = |count: u64, one: &str, many: &str, service| {
        let fee = rates::service_cost_usd(service) * count as f64;
        format!(
            "{count} {} · ${fee:.6}",
            if count == 1 { one } else { many }
        )
    };
    vec![
        item(
            "Session usage",
            "Estimated cost",
            format!("${:.6}", usage.estimated_cost_usd),
        ),
        item("Session usage", "Cache hit rate", cache),
        item(
            "Session usage",
            "Tokens",
            format!(
                "{} input · {} output · {} cached · {} uncached",
                usage.input_tokens,
                usage.output_tokens,
                usage.cache_tokens,
                usage.input_tokens.saturating_sub(usage.cache_tokens)
            ),
        ),
        item("Session usage", "Context left", remaining_context(state)),
        item(
            "DeepSeek tool fees",
            "Tool fees included in cost",
            format!("${:.6}", usage.service.cost_usd),
        ),
        item(
            "DeepSeek tool fees",
            "Search",
            unit(
                usage.service.deepseek_searches,
                "search",
                "searches",
                ToolServiceUsage {
                    deepseek_searches: 1,
                    ..Default::default()
                },
            ),
        ),
        item(
            "DeepSeek tool fees",
            "Fetch",
            unit(
                usage.service.deepseek_fetches,
                "fetch",
                "fetches",
                ToolServiceUsage {
                    deepseek_fetches: 1,
                    ..Default::default()
                },
            ),
        ),
        item(
            "DeepSeek tool fees",
            "OCR",
            unit(
                usage.service.deepseek_ocr_pages,
                "page",
                "pages",
                ToolServiceUsage {
                    deepseek_ocr_pages: 1,
                    ..Default::default()
                },
            ),
        ),
    ]
}

fn items(state: &AppState, surface: &CommandSurface, data: &UsageStatusState) -> Vec<SurfaceItem> {
    let query = surface.query.to_lowercase();
    let items = if surface.tab == 0 {
        usage_items(state)
    } else {
        status_items(state, data)
    };
    items
        .into_iter()
        .filter(|item| {
            query.is_empty()
                || item.id.to_lowercase().contains(&query)
                || item.meta[0].text.to_lowercase().contains(&query)
        })
        .collect()
}

pub(super) fn view(
    state: &AppState,
    surface: &CommandSurface,
    data: &UsageStatusState,
) -> SurfaceView {
    let items = items(state, surface, data);
    #[cfg(test)]
    let now = rates::off_peak_instant();
    #[cfg(not(test))]
    let now = chrono::Utc::now();
    let period = if rates::is_peak(now) {
        "Peak"
    } else {
        "Off-peak"
    };
    let detail = if surface.tab == 0 {
        let mut lines = vec![Line::from(format!("DeepSeek pricing  {period}"))];
        lines.extend(
            items
                .iter()
                .skip(4)
                .map(|item| Line::from(format!("{}  {}", item.title, item.meta[0].text))),
        );
        lines
    } else {
        items.get(surface.selected).map_or_else(Vec::new, |item| {
            vec![
                Line::from(item.title.clone()),
                Line::from(item.meta[0].text.clone()),
            ]
        })
    };
    SurfaceView {
        title: "Usage & status".into(),
        title_note: (surface.tab == 0).then(|| format!("DeepSeek · {period}")),
        form_error: None,
        tabs: vec!["usage".into(), "status".into()],
        search_placeholder: "Search usage and status".into(),
        items,
        empty_text: "No values match.".into(),
        detail,
        hints: vec!["Tab to switch tabs".into()],
    }
}

pub(super) fn on_command(
    state: &mut AppState,
    surface: &CommandSurface,
    data: &UsageStatusState,
    command: SurfaceCommand,
) -> SurfaceOutcome {
    if matches!(command, SurfaceCommand::Shortcut('y'))
        && let Some(item) = items(state, surface, data)
            .into_iter()
            .nth(surface.selected)
    {
        state.stage_clipboard_copy(item.meta[0].text.clone(), Instant::now());
    }
    SurfaceOutcome::Stay
}
