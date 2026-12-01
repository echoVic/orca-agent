use std::path::PathBuf;

use orca_core::config::user_edit::{
    add_user_mcp_server_in, remove_user_mcp_server_in, set_user_mcp_server_disabled_in,
    set_user_mcp_server_tool_loading_in,
};
use orca_core::mcp_types::{McpServerConfig, McpToolLoading, McpTransportKind};
use orca_runtime::command::mcp::{McpAddRequest, build_server};
use ratatui::text::Line;

use super::SurfaceCommand;
use crate::chrome::MetaField;
use crate::command_surface::{
    ChoiceLayout, CommandSurface, ConfirmAction, ConfirmRequest, FormField, FormFieldKind,
    ItemMarker, SurfaceData, SurfaceForm, SurfaceItem, SurfaceKind, SurfaceOutcome, SurfaceView,
    open_surface,
};
use crate::mcp_dialog_actions::{self, McpServerAction};
use crate::surface_projection::McpServerStatusView;
use crate::types::{AppState, AppStatus, McpPanelServer, SideParentStatus};

pub(super) const SHORTCUTS: &[(char, &str)] = &[
    ('r', "reconnect"),
    ('l', "log in or cancel login"),
    ('x', "log out"),
    ('e', "enable or disable"),
    ('d', "remove"),
    ('g', "switch tool loading"),
    ('y', "copy the sign-in link"),
];
const NEW_SESSIONS: &str = "Takes effect in new sessions.";
const ADD_ID: &str = "+";
const INVALID_ID: &str = "invalid-config:";
const ATTACHED: &str = "MCP management is not available in an attached daemon session: run 'orca mcp login <name>' on this machine, then 'orca attach new' for a daemon session that uses the login; this session uses it once the daemon restarts and you reattach.";

pub(crate) struct McpSurfaceState {
    config_dir: Option<PathBuf>,
    /// Configuration for future sessions. The active catalog keeps its own configuration.
    configured: Vec<McpServerConfig>,
    diagnostics: Vec<(String, String)>,
    form_error: Option<String>,
}

pub(crate) fn open(
    state: &mut AppState,
    config_dir: Option<PathBuf>,
    configured: Vec<McpServerConfig>,
) {
    use orca_core::history_redaction::redact_sensitive_text;
    let config_dir = config_dir.filter(|_| !state.attached_session);
    let (configured, diagnostics) = if state.attached_session {
        (Vec::new(), Vec::new())
    } else {
        match config_dir
            .as_deref()
            .map(orca_core::config::user_edit::list_user_mcp_servers_in)
        {
            Some(Ok(saved)) => (
                saved.servers,
                saved
                    .invalid
                    .into_iter()
                    .map(|entry| {
                        let name = entry
                            .name
                            .as_deref()
                            .map(redact_sensitive_text)
                            .unwrap_or_else(|| "Unnamed server".into());
                        (name, redact_sensitive_text(&entry.message))
                    })
                    .collect(),
            ),
            Some(Err(error)) => (
                configured,
                vec![(
                    "User MCP config".into(),
                    redact_sensitive_text(&error.to_string()),
                )],
            ),
            None => (configured, Vec::new()),
        }
    };
    let notice = diagnostics.first().map(|(_, message)| {
        // The config path can be long. Keep the entry and the field visible first.
        message
            .split_once(": ")
            .map_or(message.as_str(), |(_, detail)| detail)
            .to_owned()
    });
    open_surface(
        state,
        SurfaceKind::Mcp,
        0,
        "",
        SurfaceData::Mcp(McpSurfaceState {
            config_dir,
            configured,
            diagnostics,
            form_error: None,
        }),
    );
    let surface = state.command_surface.as_mut().unwrap();
    if state.attached_session {
        surface.notice = Some(ATTACHED.into());
    } else {
        surface.notice = notice;
    }
}

fn matches(text: &str, query: &str) -> bool {
    text.to_lowercase().contains(query)
}

fn tool_loading_label(policy: McpToolLoading) -> &'static str {
    match policy {
        McpToolLoading::Eager => "all tools",
        McpToolLoading::OnDemand => "on demand",
    }
}

fn transport_name(transport: &McpTransportKind) -> &'static str {
    match transport {
        McpTransportKind::Stdio => "stdio",
        McpTransportKind::Http => "http",
        McpTransportKind::Sse => "sse",
    }
}

fn rows(state: &AppState, data: &McpSurfaceState, surface: &CommandSurface) -> Vec<SurfaceItem> {
    let query = surface.query.to_lowercase();
    match surface.tab {
        1 => state
            .mcp_catalog
            .tools
            .iter()
            .filter(|tool| matches(&tool.rule_name, &query))
            .map(|tool| SurfaceItem {
                id: tool.rule_name.clone(),
                title: tool.name.clone(),
                marker: None,
                group: None,
                meta: vec![meta(&tool.server, 4), meta(&tool.rule_name, 5)],
            })
            .collect(),
        2 => state
            .mcp_catalog
            .prompts
            .iter()
            .map(|prompt| {
                let id = format!("mcp__{}__{}", prompt.server, prompt.name);
                SurfaceItem {
                    id,
                    title: prompt.name.clone(),
                    marker: None,
                    group: None,
                    meta: vec![
                        meta(&prompt.server, 4),
                        meta(prompt.description.as_deref().unwrap_or_default(), 5),
                    ],
                }
            })
            .filter(|item| matches(&item.id, &query))
            .collect(),
        _ => {
            let mut servers = state.mcp_panel_servers();
            for config in &data.configured {
                let key = orca_mcp::canonical_server_name(&config.name);
                if !servers.iter().any(|server| server.key == key) {
                    servers.push(McpPanelServer {
                        key,
                        name: config.name.clone(),
                        status: McpServerStatusView::Disabled,
                    });
                }
            }
            let mut rows: Vec<_> = servers
                .iter()
                .filter(|server| matches(&server.name, &query))
                .map(|server| {
                    let active_config = state.mcp_server_config(&server.key);
                    let saved = crate::types::mcp_server_config_in(&data.configured, &server.key);
                    let config = active_config.or(saved);
                    let marker = match server.status {
                        McpServerStatusView::Connected => ItemMarker::Ok,
                        McpServerStatusView::Disabled => ItemMarker::Off,
                        McpServerStatusView::Starting => ItemMarker::Running,
                        _ => ItemMarker::Warning,
                    };
                    let active = state
                        .mcp_catalog
                        .servers
                        .iter()
                        .any(|listed| listed.name == server.key);
                    let mut status = if active {
                        server_status(state, server)
                    } else {
                        "not attached".into()
                    };
                    if let Some(saved) = saved {
                        let mut pending = Vec::new();
                        if !active
                            || active_config.is_some_and(|config| config.disabled != saved.disabled)
                        {
                            pending.push(if saved.disabled {
                                "disabled"
                            } else {
                                "enabled"
                            });
                        }
                        if active_config
                            .is_some_and(|config| config.tool_loading != saved.tool_loading)
                        {
                            pending.push(tool_loading_label(saved.tool_loading));
                        }
                        if !pending.is_empty() {
                            status.push_str(&format!(" · saved: {}", pending.join(", ")));
                        }
                    } else if active_config.is_some() && data.config_dir.is_some() {
                        status.push_str(" · saved: removed");
                    }
                    let mut fields = vec![meta(status, 5)];
                    if let Some(config) = config {
                        fields.push(meta(transport_name(&config.transport), 4));
                    }
                    let tool_count = state.mcp_catalog.server_tools(&server.key).count();
                    let noun = if tool_count == 1 { "tool" } else { "tools" };
                    fields.push(meta(format!("{tool_count} {noun}"), 3));
                    if let Some(config) = config {
                        fields.push(meta(tool_loading_label(config.tool_loading), 2));
                    }
                    SurfaceItem {
                        id: server.key.clone(),
                        title: server.name.clone(),
                        meta: fields,
                        marker: Some(marker),
                        group: None,
                    }
                })
                .collect();
            rows.extend(
                data.diagnostics
                    .iter()
                    .enumerate()
                    .filter(|(_, (name, message))| {
                        matches(name, &query) || matches(message, &query)
                    })
                    .map(|(index, (name, _))| SurfaceItem {
                        id: format!("{INVALID_ID}{index}"),
                        title: name.clone(),
                        marker: Some(ItemMarker::Warning),
                        group: None,
                        meta: vec![meta("invalid saved config", 5)],
                    }),
            );
            if !state.attached_session && matches("add a server", &query) {
                rows.push(SurfaceItem {
                    id: ADD_ID.into(),
                    title: "+ Add a server".into(),
                    meta: Vec::new(),
                    marker: None,
                    group: None,
                });
            }
            rows
        }
    }
}

fn meta(text: impl Into<String>, priority: u8) -> MetaField {
    MetaField {
        text: text.into(),
        priority,
    }
}

fn server_status(state: &AppState, server: &McpPanelServer) -> String {
    state.mcp_actions_in_flight.get(&server.key).map_or_else(
        || server.status.summary(None),
        |action| {
            action
                .label()
                .replace("(l to cancel)", "(Ctrl+L to cancel)")
        },
    )
}

fn details(state: &AppState, data: &McpSurfaceState, item: &SurfaceItem) -> Vec<Line<'static>> {
    if item.id == ADD_ID {
        return vec![Line::from(NEW_SESSIONS)];
    }
    if let Some(index) = item
        .id
        .strip_prefix(INVALID_ID)
        .and_then(|index| index.parse::<usize>().ok())
        && let Some((_, message)) = data.diagnostics.get(index)
    {
        return vec![Line::from(item.title.clone()), Line::from(message.clone())];
    }
    let mut lines = vec![item.title.clone()];
    if let Some(server) = state
        .mcp_panel_servers()
        .into_iter()
        .find(|server| server.key == item.id)
    {
        lines.push(server_status(state, &server));
    }
    if let Some(crate::types::McpActionInFlight::LoggingIn {
        authorization_url: Some(_),
        ..
    }) = state.mcp_actions_in_flight.get(&item.id)
    {
        lines.push("Continue signing in in your browser.".into());
    }
    for tool in state.mcp_catalog.server_tools(&item.id) {
        let access = if tool.read_only { "read-only · " } else { "" };
        lines.push(format!("{}  {access}{}", tool.name, tool.rule_name));
    }
    for prompt in state.mcp_catalog.server_prompts(&item.id) {
        lines.push(
            format!(
                "/mcp__{}__{} {}",
                prompt.server,
                prompt.name,
                crate::commands::mcp_prompt_argument_hint(prompt)
            )
            .trim_end()
            .into(),
        );
    }
    if let Some(reason) = state
        .mcp_catalog
        .servers
        .iter()
        .find(|server| server.name == item.id)
        .and_then(|server| server.prompts_error.as_deref())
    {
        lines.push(format!("Prompts unavailable: {reason}"));
    }
    if let Some(config) = state
        .mcp_server_config(&item.id)
        .or_else(|| crate::types::mcp_server_config_in(&data.configured, &item.id))
    {
        if !config.args.is_empty() {
            lines.push(format!("Arguments  {}", display_arguments(&config.args)));
        }
        if let Some(enabled) = &config.enabled_tools {
            lines.push(format!("enabled_tools  {}", enabled.join(", ")));
        }
        if let Some(disabled) = &config.disabled_tools {
            lines.push(format!("disabled_tools  {}", disabled.join(", ")));
        }
    }
    lines.into_iter().map(Line::from).collect()
}

pub(super) fn view(
    state: &AppState,
    surface: &CommandSurface,
    data: &McpSurfaceState,
) -> SurfaceView {
    let items = if surface.form.is_none() {
        rows(state, data, surface)
    } else {
        Vec::new()
    };
    let detail = items.get(surface.selected).map_or_else(Vec::new, |item| {
        if surface.tab == 0 {
            details(state, data, item)
        } else {
            item.meta
                .iter()
                .map(|field| Line::from(field.text.clone()))
                .collect()
        }
    });
    let mut hints = if surface.form.is_some() {
        vec!["Tab to move between fields".into(), "Enter to save".into()]
    } else if surface.tab == 2 {
        vec!["Enter to use".into(), "Tab to switch tabs".into()]
    } else {
        vec!["Tab to switch tabs".into()]
    };
    if !state.attached_session
        && surface.tab == 0
        && surface.form.is_none()
        && let Some(item) = items.get(surface.selected)
        && item.id != ADD_ID
        && !item.id.starts_with(INVALID_ID)
    {
        if let Some(server) = state
            .mcp_catalog
            .servers
            .iter()
            .find(|server| server.name == item.id)
            && server.status != McpServerStatusView::Disabled
        {
            hints.push("Ctrl+R to reconnect".into());
            if state.mcp_server_config(&item.id).is_some_and(|config| {
                orca_mcp::McpAuthKind::of(config) == orca_mcp::McpAuthKind::OAuth
            }) {
                if let Some(crate::types::McpActionInFlight::LoggingIn {
                    authorization_url, ..
                }) = state.mcp_actions_in_flight.get(&item.id)
                {
                    hints.push("Ctrl+L to cancel login".into());
                    if authorization_url.is_some() {
                        hints.push("Ctrl+Y to copy the sign-in link".into());
                    }
                } else {
                    hints.extend(["Ctrl+L to log in".into(), "Ctrl+X to log out".into()]);
                }
            }
        }
        if data.config_dir.is_some()
            && let Some(saved) = crate::types::mcp_server_config_in(&data.configured, &item.id)
        {
            hints.push(
                if saved.disabled {
                    "Ctrl+E to enable"
                } else {
                    "Ctrl+E to disable"
                }
                .into(),
            );
            hints.push(format!(
                "Ctrl+G to load {}",
                if saved.tool_loading == McpToolLoading::Eager {
                    "tools on demand"
                } else {
                    "all tools"
                }
            ));
            hints.push("Ctrl+D to remove".into());
        }
    }
    SurfaceView {
        title: "MCP".into(),
        title_note: None,
        tabs: vec!["servers".into(), "tools".into(), "prompts".into()],
        search_placeholder: if surface.form.is_some() {
            String::new()
        } else {
            "Search MCP".into()
        },
        items,
        empty_text: "There are no matching entries.".into(),
        detail,
        hints,
        form_error: data.form_error.clone(),
    }
}

fn text(label: &str, placeholder: &str) -> FormField {
    FormField {
        label: label.into(),
        kind: FormFieldKind::Text {
            value: String::new(),
            placeholder: placeholder.into(),
            masked: matches!(label, "URL" | "Env var"),
        },
    }
}
fn choice(label: &str, names: &[&str]) -> FormField {
    FormField {
        label: label.into(),
        kind: FormFieldKind::Choice {
            options: names.iter().map(|name| (*name).into()).collect(),
            selected: 0,
            layout: ChoiceLayout::Value,
        },
    }
}
fn value<'a>(form: &'a SurfaceForm, label: &str) -> &'a str {
    form.fields
        .iter()
        .find(|field| field.label == label)
        .map_or("", |field| match &field.kind {
            FormFieldKind::Choice {
                options, selected, ..
            } => &options[*selected],
            FormFieldKind::Text { value, .. } => value.as_str(),
            FormFieldKind::Toggle { .. } => "",
        })
}

pub(crate) fn sync_add_form(surface: &mut CommandSurface) {
    let SurfaceData::Mcp(data) = &mut surface.data else {
        return;
    };
    let Some(form) = &mut surface.form else {
        return;
    };
    data.form_error = None;
    let focused = form.fields.get(form.focus).map(|field| field.label.clone());
    let mut fields = vec![
        text("Name", "server name"),
        choice("Transport", &["stdio", "http"]),
    ];
    if value(form, "Transport") == "http" {
        fields.extend([
            text("URL", "https://"),
            choice("Sign-in", &["OAuth", "token from env"]),
        ]);
        if value(form, "Sign-in") == "token from env" {
            fields.push(text("Env var", "TOKEN"));
        }
    } else {
        fields.extend([
            text("Command", "program"),
            text(
                "Arguments",
                "optional · use environment variables for credentials",
            ),
        ]);
    }
    fields.push(choice("Tools", &["on demand", "all"]));
    for field in &mut fields {
        if let Some(old) = form.fields.iter_mut().find(|old| old.label == field.label) {
            std::mem::swap(field, old);
        }
    }
    form.focus = focused
        .and_then(|label| fields.iter().position(|field| field.label == label))
        .unwrap_or_default();
    form.fields = fields;
}

pub(crate) fn display_argument_input(input: &str) -> String {
    shlex::split(input).map_or_else(|| "<redacted>".into(), |args| display_arguments(&args))
}

fn display_arguments(args: &[String]) -> String {
    use orca_core::history_redaction::redact_sensitive_text;
    const REDACTED: &str = "<redacted>";

    fn credential_flag(flag: &str) -> bool {
        let Some(flag) = flag.strip_prefix("--") else {
            return false;
        };
        ["api-key", "token", "password", "secret", "auth"]
            .iter()
            .any(|name| {
                flag == *name
                    || flag
                        .strip_suffix(name)
                        .is_some_and(|prefix| prefix.ends_with('-'))
            })
    }

    fn authorization_header(value: &str) -> bool {
        value
            .split_once(':')
            .is_some_and(|(name, _)| name.trim().eq_ignore_ascii_case("authorization"))
    }

    let mut words = Vec::with_capacity(args.len());
    let mut mask_value = false;
    let mut header_value = false;
    for arg in args {
        let (flag, value) = arg.split_once('=').unwrap_or((arg, ""));
        let header_flag = matches!(flag, "-H" | "--header");
        let redact_next = credential_flag(&flag.to_ascii_lowercase());
        let word = if mask_value || (header_value && authorization_header(arg)) {
            REDACTED.into()
        } else if arg.contains('=') && (redact_next || (header_flag && authorization_header(value)))
        {
            format!("{flag}={REDACTED}")
        } else if arg.strip_prefix("-H").is_some_and(authorization_header) {
            format!("-H{REDACTED}")
        } else if let Some((name, value)) = arg.split_once('=') {
            redact_sensitive_text(&format!("{name}={}", redact_sensitive_text(value)))
        } else {
            redact_sensitive_text(arg)
        };
        words.push(word);
        mask_value = redact_next && !arg.contains('=');
        header_value = header_flag && !arg.contains('=');
    }
    words.join(" ")
}

fn server_from_form(form: &SurfaceForm) -> Result<McpServerConfig, (&'static str, String)> {
    let mut request = McpAddRequest {
        name: value(form, "Name").trim().into(),
        ..Default::default()
    };
    if value(form, "Transport") == "http" {
        request.url = Some(value(form, "URL").trim().into());
        if value(form, "Sign-in") == "token from env" {
            request.bearer_token_env_var = Some(value(form, "Env var").trim().into());
        }
    } else {
        request.command.push(value(form, "Command").trim().into());
        request.command.extend(
            shlex::split(value(form, "Arguments"))
                .ok_or_else(|| ("Arguments", "Close the quoted argument.".into()))?,
        );
    }
    let mut server = build_server(request)?;
    server.tool_loading = if value(form, "Tools") == "all" {
        McpToolLoading::Eager
    } else {
        McpToolLoading::OnDemand
    };
    Ok(server)
}

fn save_add(surface: &mut CommandSurface) -> SurfaceOutcome {
    let SurfaceData::Mcp(data) = &mut surface.data else {
        return SurfaceOutcome::Stay;
    };
    let Some(form) = &mut surface.form else {
        return SurfaceOutcome::Stay;
    };
    let result = server_from_form(form).and_then(|server| {
        let dir = data
            .config_dir
            .as_deref()
            .ok_or_else(|| ("Name", "User config directory is unavailable.".into()))?;
        add_user_mcp_server_in(dir, &server).map_err(|error| ("Name", error.to_string()))?;
        Ok(server)
    });
    match result {
        Ok(server) => {
            data.configured.push(server);
            data.form_error = None;
            surface.form = None;
            surface.reset_selection();
            SurfaceOutcome::Notice(NEW_SESSIONS.into())
        }
        Err((field, message)) => {
            form.focus = form
                .fields
                .iter()
                .position(|input| input.label == field)
                .unwrap_or(0);
            data.form_error = Some(message);
            SurfaceOutcome::Stay
        }
    }
}

fn busy(state: &AppState) -> bool {
    if state.conversation_target().task_id().is_some() {
        matches!(
            state.main_behind_child,
            Some(
                SideParentStatus::Running
                    | SideParentStatus::NeedsApproval
                    | SideParentStatus::NeedsInput
            )
        )
    } else {
        state.status != AppStatus::Idle
    }
}

pub(super) fn on_command(
    state: &mut AppState,
    surface: &mut CommandSurface,
    command: SurfaceCommand,
) -> SurfaceOutcome {
    if matches!(command, SurfaceCommand::SubmitForm) {
        return save_add(surface);
    }
    let SurfaceData::Mcp(data) = &surface.data else {
        return SurfaceOutcome::Stay;
    };
    let rows = rows(state, data, surface);
    let Some(item) = rows.get(surface.selected) else {
        return SurfaceOutcome::Stay;
    };
    if surface.tab == 2 && matches!(command, SurfaceCommand::Primary) {
        return SurfaceOutcome::CloseAndPrefill(format!("/{} ", item.id));
    }
    if surface.tab != 0 {
        return SurfaceOutcome::Stay;
    }
    if state.attached_session {
        return SurfaceOutcome::Notice(ATTACHED.into());
    }
    if item.id == ADD_ID {
        if matches!(command, SurfaceCommand::Primary) {
            surface.form = Some(SurfaceForm {
                title: "Add a server".into(),
                fields: vec![text("Name", "server name")],
                focus: 0,
            });
            surface.notice = Some(NEW_SESSIONS.into());
            sync_add_form(surface);
        }
        return SurfaceOutcome::Stay;
    }
    if item.id.starts_with(INVALID_ID) && !matches!(command, SurfaceCommand::Primary) {
        return SurfaceOutcome::Stay;
    }
    match command {
        SurfaceCommand::Primary => {
            let width = surface.input_width(state);
            if crate::surface_view::can_open_narrow_detail(
                width,
                state.external_surface_detail(),
                &view(state, surface, data),
                surface,
            ) {
                surface.detail_open = !surface.detail_open;
            }
            SurfaceOutcome::Stay
        }
        SurfaceCommand::Shortcut('r' | 'l' | 'x') => {
            if busy(state) {
                return SurfaceOutcome::Notice("Finish or stop the current turn first.".into());
            }
            let Some(server) = state
                .mcp_panel_servers()
                .into_iter()
                .find(|server| server.key == item.id)
            else {
                return SurfaceOutcome::Notice(NEW_SESSIONS.into());
            };
            let action = match command {
                SurfaceCommand::Shortcut('r') => McpServerAction::Reconnect,
                SurfaceCommand::Shortcut('l') => McpServerAction::LogIn,
                _ => McpServerAction::LogOut,
            };
            mcp_dialog_actions::start_action(state, &state.event_tx.clone(), server, action);
            SurfaceOutcome::Stay
        }
        SurfaceCommand::Shortcut('y') => {
            if let Some(crate::types::McpActionInFlight::LoggingIn {
                authorization_url: Some(url),
                ..
            }) = state.mcp_actions_in_flight.get(&item.id)
            {
                state.stage_clipboard_copy(url.clone(), std::time::Instant::now());
            }
            SurfaceOutcome::Stay
        }
        SurfaceCommand::Shortcut('d' | 'e' | 'g') => {
            let SurfaceData::Mcp(data) = &mut surface.data else {
                return SurfaceOutcome::Stay;
            };
            let Some(dir) = data.config_dir.clone() else {
                return SurfaceOutcome::Notice("User config directory is unavailable.".into());
            };
            let Some(config) = data
                .configured
                .iter_mut()
                .find(|config| config.name == item.title)
            else {
                return SurfaceOutcome::Notice(
                    "This server has no editable user configuration.".into(),
                );
            };
            if matches!(command, SurfaceCommand::Shortcut('d')) {
                return SurfaceOutcome::Confirm(ConfirmRequest {
                    title: "Remove MCP server?".into(),
                    body: vec![item.title.clone(), NEW_SESSIONS.into()],
                    confirm_label: "Remove".into(),
                    action: ConfirmAction::RemoveMcp {
                        dir,
                        name: item.title.clone(),
                    },
                });
            }
            if matches!(command, SurfaceCommand::Shortcut('g')) {
                let policy = match config.tool_loading {
                    McpToolLoading::Eager => McpToolLoading::OnDemand,
                    McpToolLoading::OnDemand => McpToolLoading::Eager,
                };
                return match set_user_mcp_server_tool_loading_in(&dir, &config.name, policy) {
                    Ok(_) => {
                        config.tool_loading = policy;
                        SurfaceOutcome::Notice(NEW_SESSIONS.into())
                    }
                    Err(error) => SurfaceOutcome::Notice(error.to_string()),
                };
            }
            match set_user_mcp_server_disabled_in(&dir, &config.name, !config.disabled) {
                Ok(_) => {
                    config.disabled = !config.disabled;
                    SurfaceOutcome::Notice(NEW_SESSIONS.into())
                }
                Err(error) => SurfaceOutcome::Notice(error.to_string()),
            }
        }
        _ => SurfaceOutcome::Stay,
    }
}

pub(crate) fn remove_confirmed(state: &mut AppState, dir: &std::path::Path, name: &str) {
    let Some(surface) = &mut state.command_surface else {
        return;
    };
    let SurfaceData::Mcp(data) = &mut surface.data else {
        return;
    };
    surface.notice = Some(match remove_user_mcp_server_in(dir, name) {
        Ok(_) => {
            data.configured.retain(|server| server.name != name);
            surface.reset_selection();
            NEW_SESSIONS.into()
        }
        Err(error) => error.to_string(),
    });
    state.surface_geometry = None;
}
