use crossbeam_channel as mpsc;
use std::sync::{Arc, Mutex};

use crate::commands::{self, GoalSlashCommand, QueueSlashCommand, SlashCommand, TrustSlashCommand};
use crate::display_text::path_for_display;
use crate::full_access_confirmation_actions::{SettingsReceipt, request_settings_receipt};
use crate::protocol::TuiMemoryScope;
use crate::protocol::{GoalDraft, MessageTarget, SubmissionTarget, UserAction};
use crate::surface_actions::TuiHostActions;
use crate::transcript_state::ChatMessage;
use crate::types::{AppState, AppStatus, RecapState};
use orca_core::approval_types::ApprovalMode;
use orca_core::config::RunConfig;

pub(crate) enum SlashOutcome {
    Continue,
    Prefill(String),
}

/// `/recap`: the recap on screen opens in full; otherwise one is requested
/// for the conversation on screen. Recaps are only made between turns, and
/// nothing about them goes into the transcript.
fn request_recap(state: &mut AppState, action_tx: &mpsc::Sender<UserAction>) {
    if state.status != AppStatus::Idle {
        state.recap = RecapState::Notice("available once the current turn finishes".to_string());
        return;
    }
    match state.visible_recap() {
        RecapState::Ready { .. } => state.show_recap_in_transcript(),
        RecapState::Requested => {}
        // One is already on its way (maybe an automatic one): let it open in
        // full when it lands instead of asking again.
        RecapState::Pending { .. } => {
            if let RecapState::Pending { trigger, .. } = &mut state.recap {
                *trigger = orca_runtime::recap::RecapTrigger::Manual;
            }
        }
        RecapState::Hidden | RecapState::Failed { .. } | RecapState::Notice(_) => {
            state.recap = RecapState::Requested;
            let _ = action_tx.send(UserAction::RequestRecap);
        }
    }
}

/// `/mcp__{server}__{prompt} args…`: the MCP server expands its catalog
/// prompt with the arguments `args` gives it, off the UI thread;
/// `McpPromptExpanded` brings the expansion back to be sent as the user's
/// message in this conversation, which starts its thread when it is the
/// first. Until it comes, `Esc` cancels the run. Arguments that do not fit
/// the prompt show its usage instead. A run is kept in the input history,
/// as a skill's is.
fn run_mcp_prompt(
    state: &mut AppState,
    action_tx: &mpsc::Sender<UserAction>,
    server: String,
    prompt: String,
    args: &str,
) {
    let command = commands::mcp_prompt_command(&server, &prompt);
    let view = state
        .composer_mcp_catalog()
        .prompts
        .iter()
        .find(|view| view.server == server && view.name == prompt);
    // The command was just parsed from this same catalog.
    debug_assert!(view.is_some(), "{command} names no catalog prompt");
    let Some(view) = view else {
        state.push_message(ChatMessage::Error(format!(
            "MCP prompt {command} was not run: the MCP catalog no longer lists it"
        )));
        return;
    };
    match commands::map_prompt_arguments(view, args) {
        Ok(arguments) => {
            state.record_prompt(if args.is_empty() {
                command.clone()
            } else {
                format!("{command} {args}")
            });
            state.push_message(ChatMessage::System {
                text: format!("running MCP prompt {command}…"),
                expanded: false,
            });
            let token = state.start_mcp_prompt(command);
            let _ = action_tx.send(UserAction::RunMcpPrompt {
                server,
                prompt,
                arguments,
                attachment: state.active_session_attachment,
                token,
                target: state.submission_target(false),
            });
        }
        Err(usage) => state.push_message(ChatMessage::Error(usage)),
    }
}

/// `/mcp__{server}__…` names no prompt the catalog has. While `server` is
/// still connecting and has listed none yet, its prompts may be coming,
/// which is said here. Otherwise, and in an attached daemon session, whose
/// servers this TUI does not run, it is an unknown command, for the caller
/// to report.
fn mcp_prompt_server_connecting(
    text: &str,
    config: &RunConfig,
    state: &mut AppState,
) -> Option<SlashOutcome> {
    if state.attached_session {
        return None;
    }
    let command = text.split_whitespace().next()?.strip_prefix("/mcp__")?;
    let catalog = state.composer_mcp_catalog();
    let server = catalog.servers.iter().find(|server| {
        server.status == crate::surface_projection::McpServerStatusView::Starting
            && command
                .strip_prefix(server.name.as_str())
                .is_some_and(|rest| rest.starts_with("__"))
            && catalog.server_prompts(&server.name).next().is_none()
    })?;
    let text = format!(
        "MCP server {} is still connecting; try again in a moment.",
        crate::types::mcp_config_name(&config.mcp_servers, &server.name)
    );
    state.push_message(ChatMessage::System {
        text,
        expanded: false,
    });
    state.scroll_to_bottom();
    Some(SlashOutcome::Continue)
}

pub(crate) fn handle_conversation_stop(
    text: &str,
    target: &SubmissionTarget,
    state: &mut AppState,
    action_tx: &mpsc::Sender<UserAction>,
) -> Option<SlashOutcome> {
    let mut words = text.split_whitespace();
    if words.next() != Some(commands::STOP_COMMAND.0) {
        return None;
    }
    let error = match &target.destination {
        MessageTarget::Agent { .. } if words.next().is_some() => {
            "/stop takes no arguments.".to_owned()
        }
        MessageTarget::Agent { task_id, .. } => {
            if action_tx
                .send(UserAction::StopTask {
                    task_id: task_id.clone(),
                    origin: orca_runtime::surface::StopOrigin::AgentConversation,
                    target: Some(target.clone()),
                })
                .is_err()
            {
                state.push_message(ChatMessage::Error(
                    "stop action channel is closed".to_owned(),
                ));
            }
            return Some(SlashOutcome::Continue);
        }
        MessageTarget::ReadOnly => {
            state.push_message(ChatMessage::System {
                text: crate::hosted_child::READ_ONLY.to_owned(),
                expanded: false,
            });
            return Some(SlashOutcome::Continue);
        }
        MessageTarget::Main | MessageTarget::Side { .. } => {
            commands::invalid_slash_command_message(text)
        }
    };
    state.push_message(ChatMessage::Diagnostic(
        crate::diagnostics::TuiDiagnostic::invalid_input(error),
    ));
    Some(SlashOutcome::Continue)
}

pub(crate) fn handle_slash_command(
    text: &str,
    config: &mut RunConfig,
    shared_config: &Arc<Mutex<RunConfig>>,
    state: &mut AppState,
    action_tx: &mpsc::Sender<UserAction>,
) -> Option<SlashOutcome> {
    let cwd = config
        .cwd
        .as_deref()
        .map(std::path::Path::to_path_buf)
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_default());
    let Some(command) = commands::parse_with_cwd(text, &cwd, &state.composer_mcp_catalog().prompts)
    else {
        return mcp_prompt_server_connecting(text, config, state);
    };
    dispatch_slash_command(command, None, config, shared_config, state, action_tx)
}

pub(crate) fn handle_composer_slash_command(
    visible_text: &str,
    expanded_text: &str,
    pending_pastes: &[(String, String)],
    config: &mut RunConfig,
    shared_config: &Arc<Mutex<RunConfig>>,
    state: &mut AppState,
    action_tx: &mpsc::Sender<UserAction>,
) -> Option<SlashOutcome> {
    let cwd = config
        .cwd
        .as_deref()
        .map(std::path::Path::to_path_buf)
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_default());
    match commands::parse_with_cwd(visible_text, &cwd, &state.composer_mcp_catalog().prompts) {
        Some(SlashCommand::Goal(GoalSlashCommand::Set(objective))) => {
            let draft = GoalDraft {
                objective: objective.clone(),
                pending_pastes: pending_pastes.to_vec(),
            };
            dispatch_slash_command(
                SlashCommand::Goal(GoalSlashCommand::Set(objective)),
                Some(draft),
                config,
                shared_config,
                state,
                action_tx,
            )
        }
        Some(SlashCommand::Goal(GoalSlashCommand::Edit(objective))) => {
            let draft = GoalDraft {
                objective: objective.clone(),
                pending_pastes: pending_pastes.to_vec(),
            };
            dispatch_slash_command(
                SlashCommand::Goal(GoalSlashCommand::Edit(objective)),
                Some(draft),
                config,
                shared_config,
                state,
                action_tx,
            )
        }
        _ => {
            let Some(command) = commands::parse_with_cwd(
                expanded_text,
                &cwd,
                &state.composer_mcp_catalog().prompts,
            ) else {
                return mcp_prompt_server_connecting(expanded_text, config, state);
            };
            dispatch_slash_command(command, None, config, shared_config, state, action_tx)
        }
    }
}

fn dispatch_slash_command(
    command: SlashCommand,
    goal_draft: Option<GoalDraft>,
    config: &mut RunConfig,
    shared_config: &Arc<Mutex<RunConfig>>,
    state: &mut AppState,
    action_tx: &mpsc::Sender<UserAction>,
) -> Option<SlashOutcome> {
    let cwd = config
        .cwd
        .as_deref()
        .map(std::path::Path::to_path_buf)
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_default());
    let mut pending_settings_action = None;
    match command {
        SlashCommand::New => {
            if state.status == AppStatus::Idle {
                state.enter_running_for_command(&UserAction::NewSession);
                let _ = action_tx.send(UserAction::NewSession);
            } else {
                state.push_message(ChatMessage::Error(
                    "finish or cancel the current work before starting a new conversation"
                        .to_string(),
                ));
            }
        }
        SlashCommand::Model(Some(model)) => match commands::validate_model(&model) {
            Ok(()) => {
                request_settings_receipt(
                    state,
                    action_tx,
                    SettingsReceipt::Model(orca_core::model::canonical_model_name(&model).into()),
                );
            }
            Err(error) => state.push_message(ChatMessage::Error(error)),
        },
        SlashCommand::Model(None) | SlashCommand::Config => {
            crate::surfaces::model_mode::open(state, 0)
        }
        SlashCommand::BaseUrl(argument) => match argument.as_deref() {
            None => state.push_action_receipt(&format!(
                "Current base URL: {}",
                crate::diagnostics::base_url_summary(config.base_url.as_deref())
            )),
            Some("reset") => {
                set_session_base_url(config, shared_config, None);
                state.push_action_receipt(&format!(
                    "Base URL reset to the default: {}",
                    crate::diagnostics::DEFAULT_BASE_URL
                ));
            }
            Some(value) => match normalize_base_url_argument(value) {
                Ok(url) => {
                    set_session_base_url(config, shared_config, Some(url.clone()));
                    state.push_action_receipt(&format!("Base URL set to {url} for this session."));
                }
                Err(error) => state.push_message(ChatMessage::Error(error)),
            },
        },
        SlashCommand::Cost if state.console_layout() != crate::console::ConsoleLayout::Off => {
            crate::console::actions::focus_usage(state);
        }
        SlashCommand::Cost => crate::surfaces::usage_status::open(state, config, 0),
        SlashCommand::Mcp => {
            if !state.attached_session
                && state.mcp_servers_before_start()
                && state.mcp_server_configs.is_empty()
            {
                state.mcp_server_configs = shared_config.lock().unwrap().mcp_servers.clone();
            }
            #[cfg(not(test))]
            let dir = orca_core::config::file::config_dir();
            #[cfg(test)]
            let dir = None;
            crate::surfaces::mcp::open(state, dir, state.mcp_server_configs.clone());
        }
        SlashCommand::McpPrompt {
            server,
            prompt,
            args,
        } => run_mcp_prompt(state, action_tx, server, prompt, &args),
        SlashCommand::Mode(Some(mode)) => match parse_approval_mode(&mode) {
            Some(approval_mode) => {
                request_settings_receipt(state, action_tx, SettingsReceipt::Mode(approval_mode));
            }
            None => state.push_message(ChatMessage::Error(
                "unsupported mode. Use suggest, auto-edit, full-auto, or plan.".to_string(),
            )),
        },
        SlashCommand::Mode(None) => crate::surfaces::model_mode::open(state, 2),
        SlashCommand::Plan(arg) => match arg.as_deref() {
            Some("off") => {
                pending_settings_action = Some(UserAction::SetModel(encode_settings_intent(
                    None,
                    None,
                    Some(ApprovalMode::default()),
                )));
            }
            None => {
                pending_settings_action = Some(UserAction::SetModel(encode_settings_intent(
                    None,
                    None,
                    Some(ApprovalMode::Plan),
                )));
            }
            Some(_) => state.push_message(ChatMessage::Error(
                "unsupported plan command. Use /plan or /plan off.".to_string(),
            )),
        },
        SlashCommand::Goal(GoalSlashCommand::Show) => {
            use crate::surfaces::goals_workflows::{GOAL, open};
            open(state, config, &cwd, GOAL);
        }
        SlashCommand::Goal(goal_command) => {
            let action = match goal_command {
                GoalSlashCommand::Show => unreachable!("bare /goal opens the surface"),
                GoalSlashCommand::Set(objective) => {
                    UserAction::GoalSet(goal_draft.unwrap_or_else(|| GoalDraft {
                        objective,
                        pending_pastes: Vec::new(),
                    }))
                }
                GoalSlashCommand::Edit(objective) => {
                    UserAction::GoalEdit(goal_draft.unwrap_or_else(|| GoalDraft {
                        objective,
                        pending_pastes: Vec::new(),
                    }))
                }
                GoalSlashCommand::Clear => UserAction::GoalClear,
                GoalSlashCommand::Pause => UserAction::GoalPause,
                GoalSlashCommand::Resume => UserAction::GoalResume,
            };
            state.enter_running_for_command(&action);
            let _ = action_tx.send(action);
        }
        SlashCommand::Queue(queue_command) => {
            let revision = state.runtime_queue_revision();
            let action = match queue_command {
                QueueSlashCommand::List => orca_runtime::prompt_queue::PromptQueueAction::List,
                QueueSlashCommand::Pause => orca_runtime::prompt_queue::PromptQueueAction::Pause {
                    expected_revision: revision,
                },
                QueueSlashCommand::Start => orca_runtime::prompt_queue::PromptQueueAction::Start {
                    expected_revision: revision,
                },
            };
            let _ = action_tx.send(UserAction::PromptQueueControl(
                action,
                state.submission_target(false),
            ));
        }
        SlashCommand::SkillRun { id, args } => {
            let prompt = match args {
                Some(a) => format!("${id}:{a}"),
                None => format!("${id}"),
            };
            state.record_prompt(prompt.clone());
            // Sent as a message from the composer is: held while the
            // conversation resumed at launch still loads.
            let bindings = orca_runtime::mentions::MentionBindings::new(&prompt);
            crate::idle_submit_actions::submit_user_message(
                state,
                action_tx,
                crate::idle_submit_actions::ComposerSubmission {
                    visible_text: prompt.clone(),
                    prompt,
                    bindings,
                    images: Vec::new(),
                },
                Vec::new(),
                state.submission_target(false),
            );
        }
        SlashCommand::WorkflowList => {
            use crate::surfaces::goals_workflows::{WORKFLOWS, open};
            open(state, config, &cwd, WORKFLOWS);
        }
        SlashCommand::SkillList => crate::surfaces::skills::open(state, config),
        SlashCommand::Schedule => crate::surfaces::schedule::open(state),
        SlashCommand::WorkflowRun { name, args } => {
            let action = UserAction::RunWorkflow { name, args };
            state.enter_running_for_command(&action);
            let _ = action_tx.send(action);
        }
        SlashCommand::AgentDashboard => {
            state.show_agents();
        }
        SlashCommand::TaskWorkspace => {
            if state.conversation_includes_dock() {
                state.toggle_tasks_dock();
            } else {
                crate::console::actions::focus_tasks(state);
            }
        }
        SlashCommand::TaskFollowUp { task_id, prompt } => {
            let _ = action_tx.send(UserAction::FollowUpTask { task_id, prompt });
        }
        SlashCommand::Remember(note) => {
            let (scope, note) = if let Some(project_note) = note.strip_prefix("project:") {
                (TuiMemoryScope::Project, project_note.trim().to_string())
            } else {
                (TuiMemoryScope::User, note)
            };
            let _ = action_tx.send(UserAction::Remember { scope, note });
        }
        SlashCommand::Compact => {
            state.enter_running_for_command(&UserAction::Compact);
            let _ = action_tx.send(UserAction::Compact);
        }
        SlashCommand::Recap => request_recap(state, action_tx),
        SlashCommand::Rewind => {
            // A rewind restores the workspace as the target turn began, so it
            // needs the turn to be over: mid-turn files are still changing.
            if state.status != AppStatus::Idle {
                use crate::surfaces::rewind::{CheckpointList, open};
                open(state, CheckpointList::WaitingForTurn);
            } else {
                // The runtime supplies the checkpoints for the surface.
                let _ = action_tx.send(UserAction::ListRewindCheckpoints);
            }
        }
        SlashCommand::Resume(query)
            if state.console_layout() != crate::console::ConsoleLayout::Off =>
        {
            state.console.as_mut().unwrap().focus = crate::console::ConsoleFocus::Threads;
            crate::console::actions::start_resume_search(
                state,
                crate::command_surface::single_line(&query),
            );
        }
        SlashCommand::Resume(query) => crate::surfaces::sessions::open(state, &query),
        SlashCommand::Fork(title) => {
            if state.status == AppStatus::Idle {
                let action = UserAction::ForkCurrentSession { title };
                state.enter_running_for_command(&action);
                let _ = action_tx.send(action);
            } else {
                state.push_message(ChatMessage::Error(
                    "finish or cancel the current work before forking this conversation"
                        .to_string(),
                ));
            }
        }
        SlashCommand::Side(prompt) => {
            if state.side_conversation_available() && !state.side_conversation_active() {
                let _ = action_tx.send(UserAction::ToggleSideConversation);
            } else if state.side_conversation_active() {
                state.push_message(ChatMessage::Error(
                    "already in a side conversation; use Ctrl+C to close it".to_string(),
                ));
            } else if matches!(state.status, AppStatus::Setup) {
                state.push_message(ChatMessage::Error(
                    "start the main conversation before opening a side conversation".to_string(),
                ));
            } else {
                if prompt.is_some() {
                    state.enter_running();
                }
                let _ = action_tx.send(UserAction::StartSideConversation { prompt });
            }
        }
        SlashCommand::Rename(None) => return Some(SlashOutcome::Prefill("/rename ".to_string())),
        SlashCommand::Rename(Some(title)) => {
            let action = UserAction::RenameCurrentSession { title };
            state.enter_running_for_command(&action);
            let _ = action_tx.send(action);
        }
        SlashCommand::Status => crate::surfaces::usage_status::open(state, config, 1),
        SlashCommand::Scripts => {
            use crate::surfaces::goals_workflows::{SCRIPTS, open};
            open(state, config, &cwd, SCRIPTS);
        }
        SlashCommand::Copy(argument) => {
            let position = match argument.as_deref() {
                None => Some(1),
                Some(value) => value.parse::<usize>().ok().filter(|value| *value > 0),
            };
            match position.and_then(|position| {
                state
                    .nth_final_assistant_response(position)
                    .map(str::to_string)
            }) {
                Some(text) => {
                    state.viewport.response_copies.pending.push_back((position.unwrap_or(1), text));
                }
                None => state.push_message(ChatMessage::Error(
                    "usage: /copy [N], where N selects a completed assistant response from newest to oldest"
                        .to_string(),
                )),
            }
        }
        SlashCommand::CancelOperation => {
            if let Some(operation_id) = state.recoverable_operation_id().cloned() {
                state.enter_running();
                let _ = action_tx.send(UserAction::CancelOperation { operation_id });
            } else {
                state.push_message(ChatMessage::Error(
                    "no recoverable operation is available".to_string(),
                ));
            }
        }
        SlashCommand::Trust(trust_command) => match trust_command {
            TrustSlashCommand::Show => {
                let path = path_for_display(&cwd);
                let text = if TuiHostActions::folder_is_trusted(&cwd) {
                    format!("{path} is trusted and uses the configured write and network policy.")
                } else {
                    format!(
                        "{path} is untrusted. Commands run read-only with no network. Use /trust add to trust it."
                    )
                };
                state.push_action_receipt(&text);
            }
            TrustSlashCommand::Add => match TuiHostActions::set_folder_trust(&cwd, true) {
                Ok(()) => state.push_action_receipt(&format!(
                    "Trusted {}. Restart Orca to load project config.",
                    path_for_display(&cwd)
                )),
                Err(error) => state.push_message(ChatMessage::Error(format!(
                    "failed to trust folder: {error}"
                ))),
            },
            TrustSlashCommand::Remove => match TuiHostActions::set_folder_trust(&cwd, false) {
                Ok(()) => state.push_action_receipt(&format!(
                    "Removed trust for {}. Commands run read-only with no network.",
                    path_for_display(&cwd)
                )),
                Err(error) => state.push_message(ChatMessage::Error(format!(
                    "failed to update trust: {error}"
                ))),
            },
        },
    }
    if let Some(action) = pending_settings_action {
        let _ = action_tx.send(action);
    }
    state.scroll_to_bottom();
    Some(SlashOutcome::Continue)
}

fn set_session_base_url(
    config: &mut RunConfig,
    shared_config: &Arc<Mutex<RunConfig>>,
    base_url: Option<String>,
) {
    config.base_url = base_url.clone();
    if let Ok(mut shared) = shared_config.lock() {
        shared.base_url = base_url;
    }
}

/// A user-typed endpoint without a trailing slash. `/base-url reset` is the
/// way to go back to the default, so an empty value is refused here.
fn normalize_base_url_argument(value: &str) -> Result<String, String> {
    let value = value.trim().trim_end_matches('/');
    if value.is_empty() {
        return Err(
            "usage: /base-url <url>, or /base-url reset to restore the default".to_string(),
        );
    }
    if !(value.starts_with("http://") || value.starts_with("https://")) {
        return Err("base URL must start with http:// or https://".to_string());
    }
    Ok(value.to_string())
}

pub(crate) fn parse_approval_mode(mode: &str) -> Option<ApprovalMode> {
    match mode {
        "suggest" => Some(ApprovalMode::Suggest),
        "auto-edit" => Some(ApprovalMode::AutoEdit),
        "full-auto" => Some(ApprovalMode::FullAuto),
        "plan" => Some(ApprovalMode::Plan),
        _ => None,
    }
}

const SETTINGS_INTENT_PREFIX: &str = "__orca_runtime_settings__:";

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct SettingsIntent {
    pub model: Option<String>,
    pub reasoning_effort: Option<orca_core::config::ReasoningEffort>,
    pub approval_mode: Option<ApprovalMode>,
    pub full_access_confirmed: bool,
    pub reply_id: Option<u64>,
}

pub(crate) fn encode_settings_intent(
    model: Option<&str>,
    reasoning_effort: Option<orca_core::config::ReasoningEffort>,
    approval_mode: Option<ApprovalMode>,
) -> String {
    encode_settings_intent_inner(model, reasoning_effort, approval_mode, false)
}

pub(crate) fn encode_confirmed_full_access_intent(
    model: Option<&str>,
    reasoning_effort: Option<orca_core::config::ReasoningEffort>,
) -> String {
    encode_settings_intent_inner(model, reasoning_effort, Some(ApprovalMode::FullAuto), true)
}

fn encode_settings_intent_inner(
    model: Option<&str>,
    reasoning_effort: Option<orca_core::config::ReasoningEffort>,
    approval_mode: Option<ApprovalMode>,
    full_access_confirmed: bool,
) -> String {
    if !full_access_confirmed {
        return format!(
            "{SETTINGS_INTENT_PREFIX}{}|{}|{}",
            model.unwrap_or("-"),
            reasoning_effort.map_or("-", orca_core::config::ReasoningEffort::as_str),
            approval_mode.map_or("-", ApprovalMode::as_str),
        );
    }
    format!(
        "{SETTINGS_INTENT_PREFIX}{}|{}|{}|{}",
        model.unwrap_or("-"),
        reasoning_effort.map_or("-", orca_core::config::ReasoningEffort::as_str),
        approval_mode.map_or("-", ApprovalMode::as_str),
        if full_access_confirmed {
            "full-access-confirmed"
        } else {
            "-"
        },
    )
}

pub(crate) fn decode_settings_intent(value: &str) -> Option<SettingsIntent> {
    let fields = value
        .strip_prefix(SETTINGS_INTENT_PREFIX)?
        .split('|')
        .collect::<Vec<_>>();
    if !matches!(fields.len(), 3..=5) {
        return None;
    }
    let model = match fields[0] {
        "-" => None,
        model if orca_core::model::validate_model(model).is_ok() => {
            Some(orca_core::model::canonical_model_name(model).to_string())
        }
        _ => return None,
    };
    let reasoning_effort = match fields[1] {
        "-" => None,
        "low" => Some(orca_core::config::ReasoningEffort::Low),
        "high" => Some(orca_core::config::ReasoningEffort::High),
        "max" => Some(orca_core::config::ReasoningEffort::Max),
        _ => return None,
    };
    let approval_mode = match fields[2] {
        "-" => None,
        "suggest" => Some(ApprovalMode::Suggest),
        "auto-edit" => Some(ApprovalMode::AutoEdit),
        "full-auto" => Some(ApprovalMode::FullAuto),
        "plan" => Some(ApprovalMode::Plan),
        _ => return None,
    };
    let full_access_confirmed = match fields.get(3).copied().unwrap_or("-") {
        "-" => false,
        "full-access-confirmed" => true,
        _ => return None,
    };
    let reply_id = fields.get(4).map(|id| id.parse().ok()).unwrap_or(Some(0))?;
    if full_access_confirmed && approval_mode != Some(ApprovalMode::FullAuto) {
        return None;
    }
    (model.is_some() || reasoning_effort.is_some() || approval_mode.is_some()).then_some(
        SettingsIntent {
            model,
            reasoning_effort,
            approval_mode,
            full_access_confirmed,
            reply_id: (reply_id != 0).then_some(reply_id),
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::TuiEvent;
    use crate::surface_projection::SurfaceProjectionState;
    use crate::test_support::test_run_config;
    use crate::types::PanelMode;

    fn state() -> AppState {
        let (action_tx, _) = mpsc::unbounded();
        AppState::new(
            action_tx,
            "test".to_string(),
            "deepseek-v4-pro".to_string(),
            "/tmp/project".to_string(),
        )
    }

    #[test]
    fn tasks_toggles_the_dock_and_agents_still_opens_the_panel() {
        let mut config = test_run_config();
        let shared = Arc::new(Mutex::new(config.clone()));
        let (action_tx, _) = mpsc::unbounded();

        let mut dock_state = state();
        handle_slash_command("/tasks", &mut config, &shared, &mut dock_state, &action_tx);

        assert!(dock_state.tasks_dock_expanded);
        assert_eq!(dock_state.panel_mode, PanelMode::Conversation);

        handle_slash_command("/tasks", &mut config, &shared, &mut dock_state, &action_tx);

        assert!(!dock_state.tasks_dock_expanded);

        let mut panel_state = state();
        handle_slash_command(
            "/agents",
            &mut config,
            &shared,
            &mut panel_state,
            &action_tx,
        );

        assert_eq!(panel_state.panel_mode, PanelMode::Agents);
    }

    #[test]
    fn low_reasoning_effort_round_trips_through_settings_intent() {
        let encoded = encode_settings_intent(
            Some("deepseek-flash"),
            Some(orca_core::config::ReasoningEffort::Low),
            None,
        );

        let decoded = decode_settings_intent(&encoded).expect("decode low effort intent");

        assert_eq!(
            decoded.reasoning_effort,
            Some(orca_core::config::ReasoningEffort::Low)
        );
    }

    #[test]
    fn settings_intent_keeps_legacy_payloads_and_scopes_confirmation_to_full_access() {
        let legacy = decode_settings_intent("__orca_runtime_settings__:-|-|auto-edit")
            .expect("legacy settings intent");
        assert_eq!(legacy.approval_mode, Some(ApprovalMode::AutoEdit));
        assert!(!legacy.full_access_confirmed);
        assert!(
            decode_settings_intent("__orca_runtime_settings__:-|-|auto-edit|full-access-confirmed")
                .is_none()
        );
    }

    #[test]
    fn retired_model_aliases_decode_to_canonical_flash() {
        for alias in [
            orca_core::model::LEGACY_FLASH_MODEL,
            orca_core::model::LEGACY_VISION_MODEL,
        ] {
            let encoded = encode_settings_intent(Some(alias), None, None);
            let decoded = decode_settings_intent(&encoded).expect("decode model alias");
            assert_eq!(
                decoded.model.as_deref(),
                Some(orca_core::model::FLASH_MODEL)
            );
        }
    }

    #[test]
    fn copy_slash_command_stages_nth_final_response() {
        let mut state = state();
        state.push_message(ChatMessage::Assistant("older".to_string()));
        state.push_message(ChatMessage::AssistantChunk {
            text: "unfinished".to_string(),
            trailing_blank: false,
        });
        state.push_message(ChatMessage::Assistant("latest".to_string()));
        let mut config = test_run_config();
        let shared = Arc::new(Mutex::new(config.clone()));
        let (action_tx, _) = mpsc::unbounded();

        handle_slash_command("/copy 2", &mut config, &shared, &mut state, &action_tx);

        assert!(!state.transcript.messages.iter().any(
            |message| matches!(message, ChatMessage::System { text, .. } if text.contains("Copied"))
        ));
        assert_eq!(
            state
                .viewport
                .response_copies
                .pending
                .front()
                .map(|(position, text)| (*position, text.as_str())),
            Some((2, "older"))
        );
    }

    #[test]
    fn copy_slash_command_rejects_invalid_or_missing_indices() {
        for command in ["/copy 0", "/copy nope", "/copy 2"] {
            let mut state = state();
            state.push_message(ChatMessage::Assistant("only".to_string()));
            let mut config = test_run_config();
            let shared = Arc::new(Mutex::new(config.clone()));
            let (action_tx, _) = mpsc::unbounded();

            handle_slash_command(command, &mut config, &shared, &mut state, &action_tx);

            assert!(
                state.viewport.pending_clipboard_copy.is_none(),
                "accepted {command}"
            );
            assert!(matches!(
                state.transcript.messages.last(),
                Some(ChatMessage::Error(_))
            ));
        }
    }

    #[test]
    fn status_slash_command_reports_session_snapshot() {
        let _home = crate::test_support::isolate_orca_home();
        let mut state = state();
        let recoverable_operation_id = orca_runtime::surface::SurfaceOperationId::try_from_bytes([
            0x01, 0x8f, 0, 0, 0, 0, 0x70, 0, 0x80, 0, 0, 0, 0, 0, 0, 3,
        ])
        .unwrap();
        state.update(TuiEvent::SurfaceProjectionSynced(Box::new(
            SurfaceProjectionState {
                cursor: crate::surface_projection::test_surface_cursor(1),
                session_id: Some("session-1".to_string()),
                title: "Release triage".to_string(),
                usage_revision: 1,
                usage: orca_core::cost_types::UsageTotals {
                    input_tokens: 100,
                    output_tokens: 50,
                    cache_tokens: 25,
                    estimated_cost_usd: 0.125,
                    service: Default::default(),
                },
                context_revision: 1,
                context_used_tokens: 250,
                context_limit_tokens: 1_000,
                workflow_tasks: Vec::new(),
                current_goal: None,
                foreground_operation_id: Some(recoverable_operation_id.clone()),
                recoverable_operation_id: Some(recoverable_operation_id),
                goal_presentation: None,
                session_presentation: None,
                mcp_catalog: Default::default(),
            },
        )));
        let mut config = test_run_config();
        config.approval_mode = ApprovalMode::Plan;
        config.execution_profile = orca_core::capability::ExecutionProfile::ReadOnly;
        state.approval_mode = ApprovalMode::Plan;
        let shared = Arc::new(Mutex::new(config.clone()));
        let (action_tx, _) = mpsc::unbounded();

        handle_slash_command("/status", &mut config, &shared, &mut state, &action_tx);

        let surface = state.command_surface.as_ref().unwrap();
        let view = crate::surfaces::view(&state, surface, 120);
        for (label, value) in [
            ("Title", "Release triage"),
            ("ID", "session-1"),
            ("Model", "deepseek-v4-pro"),
            ("Endpoint", "https://api.deepseek.com"),
            ("Mode", "plan"),
            ("Capability profile", "read-only"),
            ("Shell sandbox", "read-only"),
            ("Working directory", "/tmp/project"),
            (
                "Context left",
                "750 tokens left before compaction (compacts at 1,000)",
            ),
            ("Recoverable", "yes"),
        ] {
            let item = view.items.iter().find(|item| item.title == label).unwrap();
            assert!(
                item.meta[0].text.contains(value),
                "{label}: {}",
                item.meta[0].text
            );
        }
    }

    #[test]
    fn base_url_command_reads_sets_and_resets_the_session_endpoint() {
        let mut state = state();
        let mut config = test_run_config();
        config.base_url = None;
        let shared = Arc::new(Mutex::new(config.clone()));
        let (action_tx, action_rx) = mpsc::unbounded();

        handle_slash_command("/base-url", &mut config, &shared, &mut state, &action_tx);
        assert!(matches!(
            state.transcript.messages.last(),
            Some(ChatMessage::System { text, .. })
                if text == "Current base URL: default: https://api.deepseek.com"
        ));

        handle_slash_command(
            "/base-url https://api.siliconflow.cn/v1///",
            &mut config,
            &shared,
            &mut state,
            &action_tx,
        );
        assert_eq!(
            config.base_url.as_deref(),
            Some("https://api.siliconflow.cn/v1")
        );
        assert_eq!(
            shared.lock().unwrap().base_url.as_deref(),
            Some("https://api.siliconflow.cn/v1")
        );

        handle_slash_command("/base-url", &mut config, &shared, &mut state, &action_tx);
        assert!(matches!(
            state.transcript.messages.last(),
            Some(ChatMessage::System { text, .. })
                if text == "Current base URL: https://api.siliconflow.cn/v1 (custom)"
        ));

        handle_slash_command(
            "/base-url reset",
            &mut config,
            &shared,
            &mut state,
            &action_tx,
        );
        assert_eq!(config.base_url, None);
        assert_eq!(shared.lock().unwrap().base_url, None);
        assert!(action_rx.try_recv().is_err());
    }

    #[test]
    fn base_url_command_rejects_values_that_are_not_http_endpoints() {
        let mut state = state();
        let mut config = test_run_config();
        let shared = Arc::new(Mutex::new(config.clone()));
        let (action_tx, _) = mpsc::unbounded();

        for command in ["/base-url ftp://example.test", "/base-url https://"] {
            handle_slash_command(command, &mut config, &shared, &mut state, &action_tx);
            assert_eq!(config.base_url, None, "accepted {command}");
            assert!(matches!(
                state.transcript.messages.last(),
                Some(ChatMessage::Error(_))
            ));
        }
    }

    #[test]
    fn mode_and_plan_commands_use_committed_state_and_current_default() {
        let mut state = state();
        state.approval_mode = ApprovalMode::FullAuto;
        let mut config = test_run_config();
        config.approval_mode = ApprovalMode::Suggest;
        let shared = Arc::new(Mutex::new(config.clone()));
        let (action_tx, action_rx) = mpsc::unbounded();

        handle_slash_command("/mode", &mut config, &shared, &mut state, &action_tx);

        assert!(matches!(
            state.command_surface.as_ref(),
            Some(surface) if surface.kind == crate::command_surface::SurfaceKind::ModelMode
        ));

        handle_slash_command("/plan off", &mut config, &shared, &mut state, &action_tx);
        let UserAction::SetModel(intent) = action_rx.try_recv().expect("plan settings action")
        else {
            panic!("expected settings action");
        };
        assert_eq!(
            decode_settings_intent(&intent)
                .expect("settings intent")
                .approval_mode,
            Some(ApprovalMode::default())
        );
    }

    #[test]
    fn full_auto_mode_command_opens_confirmation_without_dispatching() {
        let mut state = state();
        state.approval_mode = ApprovalMode::AutoEdit;
        let mut config = test_run_config();
        config.approval_mode = ApprovalMode::AutoEdit;
        let shared = Arc::new(Mutex::new(config.clone()));
        let (action_tx, action_rx) = mpsc::unbounded();

        handle_slash_command(
            "/mode full-auto",
            &mut config,
            &shared,
            &mut state,
            &action_tx,
        );

        assert!(state.full_access_confirmation.is_some());
        assert!(action_rx.try_recv().is_err());
    }

    #[test]
    fn status_reports_confirmed_full_access_execution_policy() {
        let _home = crate::test_support::isolate_orca_home();
        let mut state = state();
        state.approval_mode = ApprovalMode::FullAuto;
        let mut config = test_run_config();
        config.approval_mode = ApprovalMode::FullAuto;
        config.execution_profile = orca_core::capability::ExecutionProfile::TrustedHost;
        config.active_permission_profile = None;
        let shared = Arc::new(Mutex::new(config.clone()));
        let (action_tx, _) = mpsc::unbounded();

        handle_slash_command("/status", &mut config, &shared, &mut state, &action_tx);

        let surface = state.command_surface.as_ref().unwrap();
        let view = crate::surfaces::view(&state, surface, 120);
        for (label, value) in [
            ("Mode", "full-auto"),
            ("Capability profile", "trusted-host"),
            (
                "Shell sandbox",
                "danger-full-access (full-auto bypasses the folder-trust gate)",
            ),
            ("Permission profile", "None"),
        ] {
            assert_eq!(
                view.items
                    .iter()
                    .find(|item| item.title == label)
                    .unwrap()
                    .meta[0]
                    .text,
                value
            );
        }
    }

    #[test]
    fn fork_slash_command_dispatches_typed_action_only_while_idle() {
        for (status, should_dispatch) in [(AppStatus::Idle, true), (AppStatus::Running, false)] {
            let mut state = state();
            state.status = status;
            let mut config = test_run_config();
            let shared = Arc::new(Mutex::new(config.clone()));
            let (action_tx, action_rx) = mpsc::unbounded();

            handle_slash_command(
                "/fork auth experiment",
                &mut config,
                &shared,
                &mut state,
                &action_tx,
            );

            if should_dispatch {
                assert!(matches!(
                    action_rx.try_recv(),
                    Ok(UserAction::ForkCurrentSession { title: Some(title) })
                        if title == "auth experiment"
                ));
                assert_eq!(state.status, AppStatus::Running);
            } else {
                assert!(action_rx.try_recv().is_err());
                assert!(matches!(
                    state.transcript.messages.last(),
                    Some(ChatMessage::Error(_))
                ));
            }
        }
    }

    #[test]
    fn skills_slash_command_opens_the_surface_without_writing_transcript() {
        let _home = crate::test_support::isolate_orca_home();
        let mut state = state();
        let mut config = test_run_config();
        let shared = Arc::new(Mutex::new(config.clone()));
        let (action_tx, action_rx) = mpsc::unbounded();

        let outcome = handle_slash_command("/skills", &mut config, &shared, &mut state, &action_tx);

        assert!(matches!(outcome, Some(SlashOutcome::Continue)));
        assert_eq!(
            state.command_surface.unwrap().kind,
            crate::command_surface::SurfaceKind::Skills
        );
        assert!(state.transcript.messages.is_empty());
        assert!(action_rx.try_recv().is_err());
    }

    fn mcp_state(servers: &[&str]) -> AppState {
        let mut state = state();
        state.mcp_catalog = crate::surface_projection::McpCatalogView {
            servers: servers
                .iter()
                .map(|name| crate::surface_projection::McpServerView {
                    name: (*name).to_string(),
                    status: crate::surface_projection::McpServerStatusView::Connected,
                    prompts_error: None,
                })
                .collect(),
            ..Default::default()
        };
        state
    }

    fn remote_mcp_server(name: &str) -> orca_core::mcp_types::McpServerConfig {
        orca_core::mcp_types::McpServerConfig {
            name: name.to_string(),
            transport: orca_core::mcp_types::McpTransportKind::Http,
            url: Some("https://docs.example/mcp".to_string()),
            ..Default::default()
        }
    }

    /// The daemon connects a session's MCP servers when it opens the
    /// session, reading the saved logins then (`SharedSessions::open` starts
    /// a thread, whose registry connects the servers). A new daemon session
    /// so uses a new login, while reattaching reuses the live session's
    /// servers until the daemon restarts and reopens it.
    #[test]
    fn attached_sessions_explain_mcp_is_unavailable() {
        let mut state = mcp_state(&["docs"]);
        state.attached_session = true;
        let mut config = test_run_config();
        config.mcp_servers = vec![remote_mcp_server("docs")];
        let shared = Arc::new(Mutex::new(config.clone()));
        let (action_tx, action_rx) = mpsc::unbounded();

        handle_slash_command("/mcp", &mut config, &shared, &mut state, &action_tx);

        assert!(action_rx.is_empty());
        let surface = state.command_surface.as_ref().expect("MCP surface");
        assert!(
            surface
                .notice
                .as_deref()
                .unwrap()
                .starts_with("MCP management is not available in an attached daemon session")
        );
    }

    /// A conversation whose runtime has started, with the MCP server
    /// `github` and its prompts `review_pr <pr> [branch]` and `status`.
    fn mcp_prompt_state() -> AppState {
        let mut state = mcp_state(&["github"]);
        state.mcp_catalog.prompts = vec![
            crate::surface_projection::McpPromptView {
                server: "github".to_string(),
                name: "review_pr".to_string(),
                description: Some("Review a pull request".to_string()),
                arguments: vec![("pr".to_string(), true), ("branch".to_string(), false)],
            },
            crate::surface_projection::McpPromptView {
                server: "github".to_string(),
                name: "status".to_string(),
                description: None,
                arguments: Vec::new(),
            },
        ];
        state
    }

    #[test]
    fn a_missing_required_argument_shows_usage() {
        let mut state = mcp_prompt_state();
        let mut config = test_run_config();
        let shared = Arc::new(Mutex::new(config.clone()));
        let (action_tx, action_rx) = mpsc::unbounded();

        for (command, usage) in [
            (
                "/mcp__github__review_pr",
                "usage: /mcp__github__review_pr <pr> [branch]",
            ),
            (
                "/mcp__github__review_pr   ",
                "usage: /mcp__github__review_pr <pr> [branch]",
            ),
            // A prompt that takes no arguments runs only without any.
            ("/mcp__github__status now", "usage: /mcp__github__status"),
        ] {
            let outcome =
                handle_slash_command(command, &mut config, &shared, &mut state, &action_tx);

            assert!(matches!(outcome, Some(SlashOutcome::Continue)), "{command}");
            assert!(action_rx.try_recv().is_err(), "{command} ran");
            assert!(
                matches!(
                    state.transcript.messages.last(),
                    Some(ChatMessage::Error(text)) if text == usage
                ),
                "{command}: {:?}",
                state.transcript.messages.last()
            );
        }
    }

    #[test]
    fn a_prompt_for_a_server_still_connecting_says_so() {
        use crate::surface_projection::{McpPromptView, McpServerStatusView, McpServerView};

        const STILL_CONNECTING: &str =
            "MCP server GitHub is still connecting; try again in a moment.";
        let (action_tx, action_rx) = mpsc::unbounded();
        let mut config = test_run_config();
        config.mcp_servers = vec![remote_mcp_server("GitHub")];
        let shared = Arc::new(Mutex::new(config.clone()));
        let listed = |status| McpServerView {
            name: "github".to_string(),
            status,
            prompts_error: None,
        };

        // The server is connecting, and has listed no prompt yet: the
        // command is the server's, under the name its config gives it.
        let mut state = mcp_state(&[]);
        state.mcp_catalog.servers = vec![listed(McpServerStatusView::Starting)];
        for command in ["/mcp__github__review_pr 12", "/mcp__github__"] {
            let outcome =
                handle_slash_command(command, &mut config, &shared, &mut state, &action_tx);
            assert!(matches!(outcome, Some(SlashOutcome::Continue)), "{command}");
            assert!(
                matches!(
                    state.transcript.messages.last(),
                    Some(ChatMessage::System { text, .. }) if text == STILL_CONNECTING
                ),
                "{command}: {:?}",
                state.transcript.messages.last()
            );
        }
        assert!(action_rx.try_recv().is_err());

        // Otherwise it is an unknown command, which the caller reports: a
        // server that has connected, one that failed, one still connecting
        // that lists prompts already (a stdio server being reconnected keeps
        // them), another server's name, and an attached daemon session.
        let review_pr = McpPromptView {
            server: "github".to_string(),
            name: "review_pr".to_string(),
            description: None,
            arguments: Vec::new(),
        };
        let mut connected = mcp_state(&["github"]);
        let mut failed = mcp_state(&[]);
        failed.mcp_catalog.servers = vec![listed(McpServerStatusView::Failed(
            "MCP server closed stdout".to_string(),
        ))];
        let mut reconnecting = mcp_state(&[]);
        reconnecting.mcp_catalog.servers = vec![listed(McpServerStatusView::Starting)];
        reconnecting.mcp_catalog.prompts = vec![review_pr];
        let mut other = mcp_state(&[]);
        other.mcp_catalog.servers = vec![McpServerView {
            name: "github_enterprise".to_string(),
            status: McpServerStatusView::Starting,
            prompts_error: None,
        }];
        let mut attached = mcp_state(&[]);
        attached.mcp_catalog.servers = vec![listed(McpServerStatusView::Starting)];
        attached.attached_session = true;
        for state in [
            &mut connected,
            &mut failed,
            &mut reconnecting,
            &mut other,
            &mut attached,
        ] {
            let before = state.transcript.messages.len();
            let outcome = handle_slash_command(
                "/mcp__github__nope 12",
                &mut config,
                &shared,
                state,
                &action_tx,
            );
            assert!(outcome.is_none());
            assert_eq!(state.transcript.messages.len(), before);
        }
        assert!(action_rx.try_recv().is_err());
    }

    #[test]
    fn a_child_mcp_prompt_for_a_server_still_connecting_says_so() {
        use orca_core::conversation::ConversationTarget;

        let mut state = mcp_state(&[]);
        state.set_conversation_target(ConversationTarget::subagent("child"));
        state.child_mcp_catalog.servers = vec![crate::surface_projection::McpServerView {
            name: "srv".into(),
            status: crate::surface_projection::McpServerStatusView::Starting,
            prompts_error: None,
        }];
        let mut config = test_run_config();
        let shared = Arc::new(Mutex::new(config.clone()));
        let (action_tx, action_rx) = mpsc::unbounded();
        let mut run = |state: &mut AppState| {
            handle_slash_command("/mcp__srv__x", &mut config, &shared, state, &action_tx)
        };

        assert!(matches!(run(&mut state), Some(SlashOutcome::Continue)));
        assert!(matches!(
            state.transcript.messages.last(),
            Some(ChatMessage::System { text, .. })
                if text == "MCP server srv is still connecting; try again in a moment."
        ));

        state.child_mcp_catalog.prompts = vec![crate::surface_projection::McpPromptView {
            server: "srv".into(),
            name: "other".into(),
            description: None,
            arguments: Vec::new(),
        }];
        assert!(
            run(&mut state).is_none(),
            "child server already listed prompts"
        );
        state.child_mcp_catalog.prompts.clear();
        state.set_conversation_target(ConversationTarget::Main);
        assert!(run(&mut state).is_none(), "main has no such server");
        assert_eq!(state.transcript.messages.len(), 1);
        assert!(action_rx.try_recv().is_err());
    }

    #[test]
    fn rename_slash_command_prefills_or_dispatches_typed_action() {
        let mut state = state();
        let mut config = test_run_config();
        let shared = Arc::new(Mutex::new(config.clone()));
        let (action_tx, action_rx) = mpsc::unbounded();

        assert!(matches!(
            handle_slash_command(
                "/rename",
                &mut config,
                &shared,
                &mut state,
                &action_tx,
            ),
            Some(SlashOutcome::Prefill(value)) if value == "/rename "
        ));
        assert!(action_rx.try_recv().is_err());

        handle_slash_command(
            "/rename release triage",
            &mut config,
            &shared,
            &mut state,
            &action_tx,
        );
        assert!(matches!(
            action_rx.try_recv(),
            Ok(UserAction::RenameCurrentSession { title }) if title == "release triage"
        ));
        assert_eq!(state.status, AppStatus::Running);
    }

    #[test]
    fn composer_goal_commands_preserve_visible_paste_bindings() {
        for (visible, is_edit) in [
            ("/goal [Pasted Content 1001 chars]", false),
            ("/goal edit [Pasted Content 1001 chars]", true),
        ] {
            let mut state = state();
            let mut config = test_run_config();
            let shared = Arc::new(Mutex::new(config.clone()));
            let (action_tx, action_rx) = mpsc::unbounded();
            let pending = vec![("[Pasted Content 1001 chars]".to_string(), "x".repeat(1001))];
            let expanded = visible.replace(&pending[0].0, &pending[0].1);

            let outcome = handle_composer_slash_command(
                visible,
                &expanded,
                &pending,
                &mut config,
                &shared,
                &mut state,
                &action_tx,
            );

            assert!(matches!(outcome, Some(SlashOutcome::Continue)));
            let action = action_rx.try_recv().expect("Goal action");
            let draft = match action {
                UserAction::GoalSet(draft) if !is_edit => draft,
                UserAction::GoalEdit(draft) if is_edit => draft,
                other => panic!("unexpected Goal action: {other:?}"),
            };
            assert_eq!(draft.objective, pending[0].0);
            assert_eq!(draft.pending_pastes, pending);
        }
    }
}
