use crate::command_surface::{CommandSurface, ConfirmRequest};
use crate::surface_view::SurfaceGeometry;
use crossbeam_channel as mpsc;
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
#[cfg(test)]
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use orca_core::approval_types::ApprovalMode;
use orca_core::conversation::ConversationTarget;
#[cfg(test)]
use orca_core::cost_types::UsageTotals;
#[cfg(test)]
use orca_core::goal_types::ThreadGoal;
use orca_core::mcp_types::McpServerConfig;
#[cfg(test)]
use orca_core::plan_types::PlanItem;
use orca_core::proposed_plan::ProposedPlanStreamParser;
use orca_core::rewind::{RewindCheckpointView, RewindMode, RewindReport};
use orca_core::task_types::BackgroundTaskSummary;
use orca_file_search::{SearchPhase, SearchProgress};
use orca_mcp::oauth::McpLoginCancel;
use orca_runtime::mentions::{MentionBindings, MentionCandidate};
use orca_runtime::onboarding::FirstRunState;
use orca_runtime::runtime_permission::RuntimePermissionRequestKind;
use orca_runtime::surface::SurfaceOperationId;

use crate::agent_workspace::AgentWorkspaceState;
use crate::composer_images::{ComposerImageAttachment, ComposerImageState};
use crate::diagnostics::{DiagnosticContext, TuiDiagnostic};
use crate::edit_highlight::EditHighlightState;
#[cfg(test)]
use crate::edit_highlight::parsed_diff_structure_matches_target;
use crate::image_preview::{ImageHitArea, ImageRenderState, ImageViewerState};
use crate::input_history::load_input_history;
use crate::interaction_state::InteractionState;
use crate::plan_panel::PlanPanelState;
use crate::queued_input::{HeldSubmission, QueuedSubmissionState};
#[cfg(test)]
use crate::surface_projection::SurfaceProjectionState;
use crate::surface_projection::{
    McpCatalogView, McpServerStatusView, SurfaceGoalProjectionState, SurfaceMetricsState,
    SurfaceOperationProjectionState, SurfaceSessionProjectionState,
    SurfaceWorkflowTaskProjectionState,
};
use crate::transcript_hit::{CollapsibleHitArea, is_collapsible};
use crate::transcript_state::{ChatMessage, TranscriptState};
use crate::transcript_view::TranscriptRenderCache;
#[cfg(test)]
use crate::transcript_view::TranscriptRenderContext;
use crate::user_input_dialog::UserInputDialog;
use crate::viewport_state::{CopyNotice, ViewportState};
#[cfg(test)]
use crate::workflow_panel::sort_workflow_tasks_for_panel;
use crate::workflow_panel::{WorkflowPanelState, push_pending_workflow_notification_unique};
use crate::workspace_status::GitIdentity;

use crate::interaction_state::PendingInteractionSubmission;
use crate::protocol::{
    PendingWorkflowNotification, SessionAttachmentId, SubmitToken, TaskTranscriptRequest,
    TaskTranscriptResult, TuiInteractionKey, UserAction,
};

/// Local read-only state for the child transcript detail view. The runtime
/// remains the source of truth; this cache only remembers the latest request
/// and typed reply for rendering and stale-response handling.
#[derive(Debug, Clone)]
#[allow(dead_code)]
pub(crate) struct TaskTranscriptViewState {
    pub(crate) request: TaskTranscriptRequest,
    pub(crate) result: Option<TaskTranscriptResult>,
    pub(crate) scroll: u16,
}

/// What the recap strip under the transcript (and its detail panel) shows.
/// Display-only: none of it reaches the transcript, scrollback or runtime.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) enum RecapState {
    #[default]
    Hidden,
    /// `/recap` was sent and the controller has not started a request yet.
    Requested,
    Pending {
        request_id: orca_runtime::recap::RecapRequestId,
        attachment: SessionAttachmentId,
        source: orca_runtime::recap::RecapSourceFence,
        trigger: orca_runtime::recap::RecapTrigger,
    },
    Ready {
        attachment: SessionAttachmentId,
        source: orca_runtime::recap::RecapSourceFence,
        text: String,
        usage: orca_runtime::recap::RecapUsage,
        transcript_index: Option<usize>,
    },
    Failed {
        attachment: SessionAttachmentId,
        source: orca_runtime::recap::RecapSourceFence,
        message: String,
    },
    /// Why `/recap` could not run just now.
    Notice(String),
}
#[derive(Debug, Clone, Default)]
pub struct PendingWorkflowNotificationQueue {
    inner: Arc<Mutex<VecDeque<PendingWorkflowNotification>>>,
}

impl PendingWorkflowNotificationQueue {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn push_unique(&self, notification: PendingWorkflowNotification) -> bool {
        let Ok(mut queue) = self.inner.lock() else {
            return false;
        };
        push_pending_workflow_notification_unique(&mut queue, notification)
    }

    pub fn drain_into(&self, target: &mut VecDeque<PendingWorkflowNotification>) {
        let Ok(mut queue) = self.inner.lock() else {
            return;
        };
        while let Some(notification) = queue.pop_front() {
            target.push_back(notification);
        }
    }

    pub fn pop_notification(&self) -> Option<PendingWorkflowNotification> {
        self.inner.lock().ok()?.pop_front()
    }

    pub fn is_empty(&self) -> bool {
        self.inner
            .lock()
            .map(|queue| queue.is_empty())
            .unwrap_or(true)
    }

    pub fn clear(&self) {
        if let Ok(mut queue) = self.inner.lock() {
            queue.clear();
        }
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.inner
            .lock()
            .map(|queue| queue.len())
            .unwrap_or_default()
    }

    #[cfg(test)]
    pub fn pop_front(&self) -> Option<PendingWorkflowNotification> {
        self.inner.lock().ok()?.pop_front()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AppStatus {
    Setup,
    Idle,
    Running,
    Compacting,
    WaitingApproval,
    WaitingUserInput,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SideParentStatus {
    Idle,
    Running,
    NeedsApproval,
    NeedsInput,
    Finished,
    Failed,
    Interrupted,
    Closed,
}

impl SideParentStatus {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Idle => "main idle",
            Self::Running => "main running",
            Self::NeedsApproval => "main needs approval",
            Self::NeedsInput => "main needs input",
            Self::Finished => "main finished",
            Self::Failed => "main failed",
            Self::Interrupted => "main interrupted",
            Self::Closed => "main closed",
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SideConversationUiState {
    pub(crate) parent_thread_id: String,
    pub(crate) parent_title: String,
    pub(crate) parent_status: SideParentStatus,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanApprovalDialog {
    pub plan: String,
    pub selected: usize,
}

/// The entry of `configs` for the MCP server the catalog names `server`:
/// the one whose name is `server` once made canonical. `None` when no
/// entry, or more than one, is.
pub(crate) fn mcp_server_config_in<'a>(
    configs: &'a [McpServerConfig],
    server: &str,
) -> Option<&'a McpServerConfig> {
    let mut entries = configs
        .iter()
        .filter(|config| orca_mcp::canonical_server_name(&config.name) == server);
    let entry = entries.next()?;
    entries.next().is_none().then_some(entry)
}

/// What the user calls the MCP server the catalog names `server`: the name
/// its entry in `configs` gives it, as `orca mcp list` shows it, or else the
/// catalog's.
pub(crate) fn mcp_config_name<'a>(configs: &'a [McpServerConfig], server: &'a str) -> &'a str {
    mcp_server_config_in(configs, server).map_or(server, |config| config.name.as_str())
}

/// Centered confirmation for a file restore.
#[derive(Debug, Clone)]
pub(crate) struct RewindState {
    pub(crate) checkpoint: Option<RewindCheckpointView>,
    pub(crate) mode: RewindMode,
    pub(crate) report: RewindReport,
    pub(crate) selected: usize,
    pub(crate) show_preview: bool,
    pub(crate) preview_scroll: usize,
    pub(crate) pending: bool,
    pub(crate) error: Option<String>,
}

#[cfg(test)]
impl RewindState {
    pub(crate) fn new(checkpoint: Option<RewindCheckpointView>) -> Self {
        Self {
            checkpoint,
            mode: RewindMode::Both,
            report: RewindReport::default(),
            selected: 0,
            show_preview: false,
            preview_scroll: 0,
            pending: false,
            error: None,
        }
    }
}

/// A server as `/mcp` lists it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct McpPanelServer {
    /// The catalog's name for the server, which keys its tools, prompts,
    /// config entry and running action.
    pub(crate) key: String,
    /// What the panel calls it: the name its config entry gives it.
    pub(crate) name: String,
    pub(crate) status: McpServerStatusView,
}

/// A reconnect, login or logout `/mcp` runs for a server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum McpActionInFlight {
    Reconnecting,
    /// Logging in, with the authorization url once the login has asked the
    /// browser to open it. `l` again stops it with `cancel` until the browser
    /// comes back with a code; from then on it finishes, reconnect included.
    LoggingIn {
        authorization_url: Option<String>,
        cancel: McpLoginCancel,
    },
    LoggingOut,
}

/// An MCP prompt run in the conversation `attachment`, whose expansion has
/// not come back yet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PendingMcpPrompt {
    pub(crate) target: crate::protocol::SubmissionTarget,
    /// What its run and its expansion carry, to find each other by.
    pub(crate) token: u64,
    pub(crate) attachment: Option<crate::protocol::SessionAttachmentId>,
    /// `/mcp__{server}__{prompt}`.
    pub(crate) command: String,
    /// `Esc` cancelled it: its expansion is dropped when it comes.
    pub(crate) cancelled: bool,
}

impl McpActionInFlight {
    /// What `/mcp` shows as the server's status while the action runs.
    pub(crate) fn label(&self) -> &'static str {
        match self {
            Self::Reconnecting => "reconnecting…",
            Self::LoggingIn { cancel, .. } if cancel.is_cancelled() => "cancelling login…",
            Self::LoggingIn { cancel, .. } if cancel.is_finishing() => "finishing login…",
            Self::LoggingIn { .. } => "waiting for browser login… (l to cancel)",
            Self::LoggingOut => "logging out…",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FullAccessConfirmation {
    pub reply_id: Option<u64>,
    pub selected: usize,
    pub model: Option<String>,
    pub reasoning_effort: Option<orca_core::config::ReasoningEffort>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApprovalOption {
    /// Approve this single call.
    Once,
    /// Approve and remember this tool for the rest of the session.
    AlwaysTool,
    /// Approve and remember this tool + target for the rest of the session.
    AlwaysTarget,
    /// Approve, remember this tool + target for the session, and save an
    /// allow rule with the target as its pattern to the user config.
    AlwaysTargetSaved,
    /// MCP and computer tools: approve, remember this tool for the rest of
    /// the session, and save an allow rule to the user config so future
    /// sessions skip the prompt too. The computer rule covers every app
    /// with the pattern `*`, so password entry keeps its own approval.
    AlwaysToolSaved,
    /// MCP tools only: approve, remember every tool on this server for the
    /// rest of the session, and save a server-wide allow rule to the user
    /// config.
    AlwaysServerSaved,
    /// Reject this call.
    Deny,
}

impl ApprovalOption {
    pub fn key(self) -> char {
        match self {
            ApprovalOption::Once => '1',
            ApprovalOption::AlwaysTarget => '2',
            ApprovalOption::AlwaysTool => '3',
            ApprovalOption::Deny => '4',
            ApprovalOption::AlwaysToolSaved => '5',
            ApprovalOption::AlwaysServerSaved => '6',
            ApprovalOption::AlwaysTargetSaved => '7',
        }
    }

    pub fn legacy_key(self) -> char {
        match self {
            ApprovalOption::Once => 'y',
            ApprovalOption::AlwaysTool => 'a',
            ApprovalOption::AlwaysTarget => 'A',
            ApprovalOption::Deny => 'n',
            ApprovalOption::AlwaysToolSaved => '5',
            ApprovalOption::AlwaysServerSaved => '6',
            ApprovalOption::AlwaysTargetSaved => '7',
        }
    }

    pub fn matches_key(self, key: char) -> bool {
        key == self.key() || key == self.legacy_key()
    }

    pub fn label(self) -> &'static str {
        match self {
            ApprovalOption::Once => "allow this once",
            ApprovalOption::AlwaysTool => "allow for this session",
            ApprovalOption::AlwaysTarget => "always allow this exact call",
            ApprovalOption::AlwaysToolSaved => "always allow this tool (saved)",
            ApprovalOption::AlwaysServerSaved => "always allow this server (saved)",
            ApprovalOption::AlwaysTargetSaved => "always allow this target (saved)",
            ApprovalOption::Deny => "deny",
        }
    }

    /// Whether choosing this option lets the tool run.
    pub fn is_approve(self) -> bool {
        !matches!(self, ApprovalOption::Deny)
    }
}

#[derive(Debug, Clone)]
pub struct ApprovalDialog {
    pub id: String,
    pub interaction: Option<TuiInteractionKey>,
    pub tool: String,
    pub target: Option<String>,
    pub permission_kind: Option<RuntimePermissionRequestKind>,
    pub background_task_id: Option<String>,
    pub selected: usize,
    pub options: Vec<ApprovalOption>,
    pub diff: Option<String>,
    /// First diff line the preview shows: PgUp/PgDn page through a diff the
    /// panel can't hold at once.
    pub diff_scroll: usize,
}

impl ApprovalDialog {
    pub(crate) fn is_schedule_preview(tool: &str, preview: Option<&str>) -> bool {
        tool == "schedule" && preview.is_some()
    }

    pub(crate) fn is_schedule_card(&self) -> bool {
        Self::is_schedule_preview(&self.tool, self.diff.as_deref())
    }

    /// Tools whose target is inherently dynamic (e.g. search queries) —
    /// the "always allow this exact call" option would never match again,
    /// so we hide it to reduce noise.
    const DYNAMIC_TARGET_TOOLS: &[&str] = &["web_search", "search", "grep"];

    /// Returns the set of options to display. An MCP tool call (`mcp__<server>__<tool>`)
    /// always gets the same five options, in place of `AlwaysTarget`: an MCP
    /// call's target is its own tool name, so remembering it adds nothing to
    /// `AlwaysTool`, and the two saved options, persisted to the user config, take its place.
    /// Computer approvals offer session and saved grants for the app; grants
    /// for every app are only offered when the app cannot run commands.
    /// Missing app targets and secure-field input only offer a single approval
    /// or denial. One of the user's existing windows offers only this call or this session.
    /// For every other tool, `AlwaysTarget` is only shown when a target is
    /// present AND the tool is likely to be called again with the same
    /// target (e.g. reading a fixed file path).
    pub fn options_for(tool: &str, target: Option<&str>) -> Vec<ApprovalOption> {
        if tool == "computer" {
            let target = target.map(orca_core::computer_apps::ComputerTarget::parse);
            return match target {
                None => vec![ApprovalOption::Once, ApprovalOption::Deny],
                Some(target) if target.secure => vec![ApprovalOption::Once, ApprovalOption::Deny],
                // One of the user's own windows: this call or this session; a
                // window id does not outlive its app, so nothing is saved.
                Some(target) if target.window.is_some() => vec![
                    ApprovalOption::Once,
                    ApprovalOption::AlwaysTarget,
                    ApprovalOption::Deny,
                ],
                Some(target) if orca_core::computer_apps::runs_commands(&target.app) => vec![
                    ApprovalOption::Once,
                    ApprovalOption::AlwaysTarget,
                    ApprovalOption::AlwaysTargetSaved,
                    ApprovalOption::Deny,
                ],
                Some(_) => vec![
                    ApprovalOption::Once,
                    ApprovalOption::AlwaysTarget,
                    ApprovalOption::AlwaysTool,
                    ApprovalOption::AlwaysTargetSaved,
                    ApprovalOption::AlwaysToolSaved,
                    ApprovalOption::Deny,
                ],
            };
        }
        if orca_core::mcp_types::mcp_tool_server(tool).is_some() {
            return vec![
                ApprovalOption::Once,
                ApprovalOption::AlwaysTool,
                ApprovalOption::AlwaysToolSaved,
                ApprovalOption::AlwaysServerSaved,
                ApprovalOption::Deny,
            ];
        }

        let show_always_target =
            target.is_some() && !Self::DYNAMIC_TARGET_TOOLS.iter().any(|t| tool.contains(t));

        if show_always_target {
            vec![
                ApprovalOption::Once,
                ApprovalOption::AlwaysTarget,
                ApprovalOption::AlwaysTool,
                ApprovalOption::Deny,
            ]
        } else {
            vec![
                ApprovalOption::Once,
                ApprovalOption::AlwaysTool,
                ApprovalOption::Deny,
            ]
        }
    }

    pub fn current(&self) -> ApprovalOption {
        self.options
            .get(self.selected)
            .copied()
            .unwrap_or(ApprovalOption::Deny)
    }

    pub fn option_for_key(&self, key: char) -> Option<ApprovalOption> {
        self.options
            .iter()
            .copied()
            .find(|option| option.matches_key(key))
    }

    pub fn title(&self) -> &'static str {
        match self.permission_kind {
            Some(RuntimePermissionRequestKind::NetworkBlock) => " Network Permission Required ",
            Some(RuntimePermissionRequestKind::CapabilityBoundary) => " Capability Boundary ",
            None => " Approval Required ",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PanelMode {
    Conversation,
    Agents,
}

#[derive(Debug, Clone)]
pub struct SlashMenuItem {
    pub command: String,
    pub description: String,
}

#[derive(Debug, Clone)]
pub struct SlashMenu {
    pub items: Vec<SlashMenuItem>,
    pub selected: usize,
}

#[derive(Debug, Clone, Default)]
pub struct MentionPopupState {
    pub candidates: Vec<MentionCandidate>,
    pub selected: usize,
    pub selected_identity: Option<String>,
    pub manual_selection: bool,
    pub sigil: Option<orca_runtime::mentions::MentionSigil>,
    pub phase: Option<SearchPhase>,
    pub progress: SearchProgress,
    pub pending_query: Option<String>,
    pub dismissed_query: Option<String>,
}

impl MentionPopupState {
    pub(crate) fn clear_projection(&mut self) {
        self.candidates.clear();
        self.selected = 0;
        self.selected_identity = None;
        self.manual_selection = false;
        self.phase = None;
        self.progress = SearchProgress::default();
        self.pending_query = None;
    }
}

pub struct AppState {
    pub(crate) conversation_target: ConversationTarget,
    pub(crate) transcript: TranscriptState,
    pub(crate) image_viewer: Option<ImageViewerState>,
    pub(crate) pending_tool_image_call_id: Option<String>,
    pub(crate) image_renderer: ImageRenderState,
    pub(crate) image_hit_areas: Vec<ImageHitArea>,
    pub(crate) collapsible_hit_areas: Vec<CollapsibleHitArea>,
    pub(crate) agent_hit_areas: Vec<crate::agent_workspace::AgentHitArea>,
    pub status: AppStatus,
    pub running_started_at: Option<Instant>,
    pub(crate) viewport: ViewportState,
    pub app_version: String,
    pub model_name: String,
    pub reasoning_effort: orca_core::config::ReasoningEffort,
    pub approval_mode: ApprovalMode,
    pub pre_plan_approval_mode: Option<ApprovalMode>,
    pub(crate) settings_receipts:
        HashMap<u64, crate::full_access_confirmation_actions::SettingsReceipt>,
    pub cwd: String,
    /// The workspace's absolute path; `cwd` is how the status bar shows it.
    pub(crate) workspace_path: String,
    pub(crate) surface_session: SurfaceSessionProjectionState,
    pub(crate) main_session_behind_child: SurfaceSessionProjectionState,
    pub(crate) side_conversation: Option<SideConversationUiState>,
    pub(crate) side_conversation_visible: bool,
    pub(crate) active_session_attachment: Option<SessionAttachmentId>,
    pub(crate) lifecycle_cursor: Option<crate::protocol::LifecycleDelivery>,
    pub(crate) workspace_git: Option<GitIdentity>,
    #[allow(dead_code)]
    pub event_tx: mpsc::Sender<UserAction>,
    pub(crate) console_event_tx: Option<mpsc::Sender<crate::protocol::TuiEvent>>,
    pub approval_dialog: Option<ApprovalDialog>,
    pub plan_approval_dialog: Option<PlanApprovalDialog>,
    /// The `/rewind` picker, while it is open.
    pub(crate) rewind: Option<RewindState>,
    /// The MCP servers of the thread in view, with their tools and prompts,
    /// from its latest projection; before a thread, those that started with
    /// the TUI, as they stand.
    pub(crate) mcp_catalog: McpCatalogView,
    /// Whether a thread's catalog has been in view: from then on, it is the
    /// one `/mcp` shows.
    pub(crate) surface_mcp_catalog_applied: bool,
    /// The MCP server entries of the TUI's config when `/mcp` last opened:
    /// the panel names servers and shows tool filters from them, and logs
    /// in and out with them.
    pub(crate) mcp_server_configs: Vec<McpServerConfig>,
    /// The reconnect, login or logout `/mcp` still runs for a server, by the
    /// server's catalog name. Each worker's `McpActionFinished` clears its
    /// entry, however the action went.
    pub(crate) mcp_actions_in_flight: std::collections::HashMap<String, McpActionInFlight>,
    /// The MCP prompts run whose expansions have not come back, oldest
    /// first.
    pub(crate) pending_mcp_prompts: Vec<PendingMcpPrompt>,
    /// The token the next MCP prompt run gets.
    pub(crate) next_mcp_prompt_token: u64,
    /// The session belongs to a daemon this TUI attached to (`orca attach`),
    /// whose MCP servers it cannot manage.
    pub(crate) attached_session: bool,
    pub full_access_confirmation: Option<FullAccessConfirmation>,
    pub(crate) command_surface: Option<CommandSurface>,
    pub(crate) console: Option<crate::console::ConsoleState>,
    pub(crate) preview_load: Option<u64>,
    pub(crate) catalog_read: Option<u64>,
    pub(crate) review_work: Option<u64>,
    pub(crate) side_draft_projection: Option<(String, String)>,
    pub(crate) conversation_drafts:
        std::collections::HashMap<String, crate::queued_input::QueuedComposerState>,
    pub(crate) review_comment_waits_for_enter: bool,
    pub(crate) review_editor: Option<crate::console::review::EditorCommand>,
    pub(crate) review_write: Option<crate::console::review::PendingWrite>,
    pub(crate) confirm: Option<ConfirmRequest>,
    pub(crate) confirm_visible: bool,
    pub(crate) confirm_body_scroll: usize,
    pub(crate) surface_geometry: Option<SurfaceGeometry>,
    pub(crate) painted_surface_area: Option<ratatui::layout::Rect>,
    pub(crate) user_input_dialog: Option<UserInputDialog>,
    pub(crate) interaction: InteractionState,
    /// Tool / "tool\u{0}target" keys the user chose to always allow this
    /// session. Checked when a new approval arrives so the dialog is skipped.
    pub approval_allowlist: std::collections::HashSet<String>,
    /// Parked background tool calls already resumed on the session's policy.
    pub(crate) continued_background_approvals: std::collections::HashSet<String>,
    /// The user just denied an approval, so the turn's "approval required"
    /// stop is their answer, not a failure to ask.
    pub(crate) denied_approval_stops_turn: bool,
    /// The turn the runtime last started by itself, so its later tool rounds
    /// are not taken for a new turn.
    pub(crate) runtime_turn_id: Option<String>,
    /// The conversation `--resume` or `--continue` named has not loaded: its
    /// history, when it comes, takes the place of what the conversation
    /// shows, and the prompt given with it is sent then. What the user sends
    /// meanwhile is held in `held_submissions`.
    pub(crate) startup_history_pending: bool,
    /// A turn was started between turns, with a message sent then, the prompt
    /// given on the command line after the resumed history loaded, or the
    /// first message held, and it is not active yet; the token is the name
    /// the submit that started it carries. What the user sends is held,
    /// until the operation of that submit is active
    /// (`TuiEvent::OperationActive` with the token) and a message can be
    /// queued behind it, or until it is known that it will not be
    /// (`TuiEvent::TurnNotStarted` with the token). The events of any other
    /// submit or operation, which come in the controller's own order, change
    /// nothing. Sent at once, a message took the controller's line behind
    /// the whole turn, where nothing shows it, and one sent a moment later,
    /// once the turn was active, the runtime's queue ahead of it.
    pub(crate) awaited_turn: Option<SubmitToken>,
    pub(crate) optimistic_submit: Option<(SubmitToken, u64)>,
    pub(crate) returned_queue_entries: HashSet<orca_runtime::prompt_queue::QueuedSubmissionId>,
    pub(crate) returned_queue_notices: Vec<String>,
    /// Since when the TUI has sat idle with `awaited_turn` still set, for
    /// [`crate::idle_submit_actions::release_stale_turn_hold`].
    pub(crate) turn_hold_idle_since: Option<std::time::Instant>,
    /// How many tokens have been given to submits.
    pub(crate) next_submit_token: u64,
    /// What the user sent while the hold lasted, in order.
    pub(crate) held_submissions: Vec<HeldSubmission>,
    pub setup_step: u8,
    pub setup_selection: u8,
    /// Runtime-owned first-run disclosure state. The TUI may render and
    /// acknowledge it, but never mutates folder trust as a side effect.
    pub(crate) first_run: Option<FirstRunState>,
    pub(crate) first_run_error: Option<String>,
    pub input_history: Vec<String>,
    pub(crate) pending_pastes: Vec<(String, String)>,
    /// The draft Esc or Ctrl+U last cleared, with its pastes, images and
    /// mentions: ↑ on the empty composer brings it back, and sending a
    /// message forgets it.
    pub(crate) cleared_draft: Option<crate::queued_input::QueuedComposerState>,
    pub(crate) composer_images: ComposerImageState,
    pub(crate) queued_submission: QueuedSubmissionState,
    pub(crate) alarms: Option<orca_runtime::AlarmsView>,
    pub(crate) schedules: Option<orca_runtime::schedules::SchedulesView>,
    pub(crate) schedule_now_ms: Option<Box<dyn Fn() -> Option<i64> + Send>>,
    pub(crate) alarm_now_ms: Option<Box<dyn Fn() -> Option<i64> + Send>>,
    #[cfg(test)]
    pub(crate) alarm_time_zone: Option<chrono::FixedOffset>,
    pub history_cursor: Option<usize>,
    pub draft_before_history: Option<String>,
    pub last_ctrl_c: Option<Instant>,
    pub last_completed_at: Option<Instant>,
    pub(crate) surface_metrics: SurfaceMetricsState,
    pub(crate) provider_retry: Option<orca_core::provider_types::ProviderRetry>,
    pub(crate) workflow_provider_retries:
        BTreeMap<SurfaceOperationId, orca_core::provider_types::ProviderRetry>,
    pub slash_menu: Option<SlashMenu>,
    pub(crate) slash_menu_filter: String,
    pub mention: MentionPopupState,
    pub mention_bindings: MentionBindings,
    pub atomic_skill_tokens: MentionBindings,
    pub(crate) plan_panel: PlanPanelState,
    pub(crate) surface_goal: SurfaceGoalProjectionState,
    pub(crate) surface_operation: SurfaceOperationProjectionState,
    pub(crate) surface_workflow_tasks: SurfaceWorkflowTaskProjectionState,
    /// Parent/root task snapshot retained while a child conversation is
    /// visible. Child projections are merged into this list for the agent
    /// dock instead of replacing sibling activity.
    pub(crate) background_workflow_tasks: Vec<BackgroundTaskSummary>,
    /// Latest task snapshot from the focused child surface. This remains
    /// separate from the parent baseline so either attachment can refresh
    /// without resurrecting stale tasks from the other.
    pub(crate) focused_workflow_tasks: Vec<BackgroundTaskSummary>,
    /// How the shell commands that outlived their calls ended, and which of
    /// them this Orca saw running; the ends are written into the rows that
    /// still show them running.
    pub(crate) command_ends: crate::command_ends::CommandEnds,
    pub recovery_prompt_visible: bool,
    pub recovery_prompt_selected: usize,
    pub panel_mode: PanelMode,
    pub(crate) workflow_panel: WorkflowPanelState,
    pub(crate) agent_workspace: AgentWorkspaceState,
    pub(crate) agent_dock_selected_task_id: Option<String>,
    /// What the main conversation is doing while a child's is on screen;
    /// `None` when main itself is on screen.
    pub(crate) main_behind_child: Option<SideParentStatus>,
    pub(crate) pending_console_command: Option<(crate::protocol::OptimisticCommand, AppStatus)>,
    pub(crate) finished_child: bool,
    pub(crate) child_queue: QueuedSubmissionState,
    pub(crate) returned_child_edit: Option<crate::queued_input::QueuedComposerState>,
    pub(crate) child_input: Option<crate::protocol::ChildInputContext>,
    pub(crate) child_mcp_catalog: McpCatalogView,
    /// Whether `/tasks` has expanded the background-task dock in the
    /// activity area above the composer. Distinct from `panel_mode`: the
    /// dock stays layered above the transcript instead of replacing it.
    pub tasks_dock_expanded: bool,
    pub(crate) announced_startup_warnings: std::collections::HashSet<String>,
    pub(crate) announced_subagent_batches: std::collections::HashSet<String>,
    pub(crate) announced_subagent_terminals: std::collections::HashSet<String>,
    pub(crate) task_transcript: Option<TaskTranscriptViewState>,
    pub(crate) recap: RecapState,
    pub(crate) focus_cycle: u64,
    pub pending_workflow_notifications: VecDeque<PendingWorkflowNotification>,
    pub suppress_background_main_session_output: bool,
    /// The turn under way, or the one that just ended, has shown a diagnostic
    /// the runtime reported, or the notice shown for it after the user denied
    /// an approval, so its end needs no generic one (see
    /// `TuiEvent::SessionCompleted`). An error the TUI shows for something the
    /// user did (`ChatMessage::Error`) is not one. Cleared when a turn starts
    /// and when one ends.
    pub(crate) turn_diagnostic_seen: bool,
    /// Why the TUI exits on its own, printed once the terminal is restored.
    pub(crate) exit_message: Option<String>,
    /// The terminal hung up: nothing more is drawn on it, and no resume hint
    /// is printed to it.
    pub(crate) terminal_lost: bool,
    pub tick: u64,
    pub(crate) edit_highlights: EditHighlightState,
    /// Current vim mode label for the status bar (e.g. `"NORMAL"`), kept in
    /// sync with the composer's `VimState` by `sync_vim_mode_label`. `None`
    /// when vim mode is off.
    pub vim_mode_label: Option<&'static str>,
}

pub trait ScrollAmount {
    fn as_usize(self) -> usize;
}

impl ScrollAmount for usize {
    fn as_usize(self) -> usize {
        self
    }
}

impl ScrollAmount for u16 {
    fn as_usize(self) -> usize {
        self as usize
    }
}

impl ScrollAmount for u32 {
    fn as_usize(self) -> usize {
        self as usize
    }
}

impl ScrollAmount for i32 {
    fn as_usize(self) -> usize {
        self.max(0) as usize
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BlockingLayer {
    Setup,
    FullAccess,
    Approval,
    PlanApproval,
    Recovery,
    Questionnaire,
    ImageViewer,
    Confirm,
    CommandSurface,
}

impl AppState {
    const AUTO_RECAP_QUIET_PERIOD: std::time::Duration = std::time::Duration::from_secs(180);

    pub(crate) fn conversation_target(&self) -> &ConversationTarget {
        &self.conversation_target
    }

    pub(crate) fn main_can_take_action(&self) -> bool {
        let parent_status = if self.conversation_target.task_id().is_some() {
            self.main_behind_child
        } else if self.status != AppStatus::Idle {
            return false;
        } else if self.side_conversation_visible {
            self.side_conversation
                .as_ref()
                .map(|side| side.parent_status)
        } else {
            return true;
        };
        // A closed or unknown parent cannot accept an action from this view.
        matches!(
            parent_status,
            Some(
                SideParentStatus::Idle
                    | SideParentStatus::Finished
                    | SideParentStatus::Failed
                    | SideParentStatus::Interrupted
            )
        )
    }

    pub(crate) fn task_transcript(&self) -> Option<&TaskTranscriptViewState> {
        self.task_transcript.as_ref()
    }

    pub(crate) fn tracks_main_turn_usage(&self) -> bool {
        self.conversation_target == ConversationTarget::Main && !self.side_conversation_active()
    }

    pub(crate) fn main_alarm_view_visible(&self) -> bool {
        self.tracks_main_turn_usage()
            && self.panel_mode == PanelMode::Conversation
            && self.status != AppStatus::Setup
            && (self.console_layout() == crate::console::ConsoleLayout::Off
                || (!crate::ui::command_surface_visible(self)
                    && !self.details_overlay_visible()
                    && self
                        .console
                        .as_ref()
                        .is_some_and(|console| console.preview.active.is_none())))
    }

    pub(crate) fn set_conversation_target(&mut self, target: ConversationTarget) {
        if self.conversation_target != target {
            crate::console::review::conversation_changed(self);
            crate::console::overview::close_shell_output(self);
            self.surface_metrics.discard_turn();
        }
        self.finished_child = false;
        self.conversation_target = target;
        if !self.tracks_main_turn_usage() {
            self.alarms = None;
            self.schedules = None;
            self.refresh_agent_display_tasks();
        }
    }

    pub(crate) fn clear_task_transcript(&mut self) {
        self.task_transcript = None;
    }

    pub(crate) fn invalidate_recap(&mut self) {
        self.recap = RecapState::Hidden;
    }

    pub(crate) fn blocking_layer(&self) -> Option<BlockingLayer> {
        // Image viewer keys run in preflight. The remaining layers follow
        // status-key precedence.
        use BlockingLayer::*;
        [
            (self.image_viewer.is_some(), ImageViewer),
            (self.status == AppStatus::Setup, Setup),
            (self.full_access_confirmation.is_some(), FullAccess),
            (self.status == AppStatus::WaitingApproval, Approval),
            (
                self.status == AppStatus::Idle && self.plan_approval_dialog.is_some(),
                PlanApproval,
            ),
            (
                self.status == AppStatus::Idle && self.recovery_prompt_visible,
                Recovery,
            ),
            (self.user_input_dialog.is_some(), Questionnaire),
            (self.rewind.is_some() || self.confirm.is_some(), Confirm),
            (self.command_surface.is_some(), CommandSurface),
        ]
        .into_iter()
        .find_map(|(open, layer)| open.then_some(layer))
    }

    pub(crate) fn clear_command_surface(&mut self) {
        self.command_surface = None;
        self.confirm = None;
        self.confirm_visible = false;
        self.confirm_body_scroll = 0;
        self.surface_geometry = None;
    }

    /// Focus return is only an opportunity for automatic recap.  Keep the
    /// renderer-side gate conservative; the hosted controller still checks
    /// the runtime evidence count and content marker before starting a worker.
    pub(crate) fn can_request_auto_recap(&self, now: std::time::Instant) -> bool {
        self.status == AppStatus::Idle
            && self.recap == RecapState::Hidden
            && self.blocking_layer().is_none()
            && self.task_transcript.is_none()
            && !self.side_conversation_visible
            && self.conversation_target.task_id().is_none()
            && !self
                .workflow_tasks()
                .iter()
                .any(|task| task.status.is_active() || task.status.requires_attention())
            && self
                .last_completed_at
                .and_then(|completed| now.checked_duration_since(completed))
                .is_some_and(|elapsed| elapsed >= Self::AUTO_RECAP_QUIET_PERIOD)
    }

    pub(crate) fn mark_focus_cycle(&mut self) -> u64 {
        self.focus_cycle = self.focus_cycle.wrapping_add(1).max(1);
        self.focus_cycle
    }

    /// The recap to draw. One produced for another attachment -- a side
    /// conversation, a focused child, a session since replaced -- never shows.
    pub(crate) fn visible_recap(&self) -> &RecapState {
        static HIDDEN: RecapState = RecapState::Hidden;
        match &self.recap {
            RecapState::Pending { attachment, .. }
            | RecapState::Ready { attachment, .. }
            | RecapState::Failed { attachment, .. }
                if self.active_session_attachment != Some(*attachment) =>
            {
                &HIDDEN
            }
            recap => recap,
        }
    }

    pub(crate) fn show_recap_in_transcript(&mut self) {
        let RecapState::Ready {
            text,
            transcript_index,
            ..
        } = self.visible_recap()
        else {
            return;
        };
        let text = format!("{}{text}", crate::recap_view::TRANSCRIPT_HEADER);
        if let Some(index) = *transcript_index
            && let Some(ChatMessage::System {
                text: existing,
                expanded,
            }) = self.transcript.messages.get(index)
            && *existing == text
        {
            if !expanded {
                self.toggle_expandable_at(index);
            }
        } else {
            let index = self.transcript.messages.len();
            self.push_message(ChatMessage::System {
                text,
                expanded: true,
            });
            if let RecapState::Ready {
                transcript_index, ..
            } = &mut self.recap
            {
                *transcript_index = Some(index);
            }
        }
        self.scroll_to_bottom();
    }

    pub(crate) fn push_action_receipt(&mut self, text: &str) {
        self.push_message(ChatMessage::System {
            text: crate::command_surface::single_line(text),
            expanded: false,
        });
    }

    pub(crate) fn begin_recap(
        &mut self,
        request_id: orca_runtime::recap::RecapRequestId,
        attachment: SessionAttachmentId,
        source: orca_runtime::recap::RecapSourceFence,
        trigger: orca_runtime::recap::RecapTrigger,
    ) {
        self.recap = RecapState::Pending {
            request_id,
            attachment,
            source,
            trigger,
        };
    }

    pub(crate) fn begin_task_transcript_request(&mut self, request: TaskTranscriptRequest) {
        self.task_transcript = Some(TaskTranscriptViewState {
            request,
            result: None,
            scroll: 0,
        });
    }

    pub(crate) fn task_transcript_scroll(&self) -> u16 {
        self.task_transcript
            .as_ref()
            .map(|view| view.scroll)
            .unwrap_or_default()
    }

    pub(crate) fn scroll_task_transcript_up(&mut self) {
        if let Some(view) = self.task_transcript.as_mut() {
            view.scroll = view.scroll.saturating_sub(1);
        }
    }

    pub(crate) fn scroll_task_transcript_down(&mut self) {
        if let Some(view) = self.task_transcript.as_mut() {
            view.scroll = view.scroll.saturating_add(1);
        }
    }

    #[cfg(test)]
    pub(crate) fn stage_pending_interaction_submission(
        &mut self,
        visible_text: String,
    ) -> Option<TuiInteractionKey> {
        self.stage_pending_interaction_submission_with_composer(
            visible_text,
            self.mention_bindings.clone(),
            self.atomic_skill_tokens.clone(),
            self.pending_pastes.clone(),
        )
    }

    pub(crate) fn stage_pending_interaction_submission_with_composer(
        &mut self,
        visible_text: String,
        mention_bindings: MentionBindings,
        atomic_skill_tokens: MentionBindings,
        pending_pastes: Vec<(String, String)>,
    ) -> Option<TuiInteractionKey> {
        let pending_input = self.interaction.pending_input.clone()?;
        let key = pending_input.key().clone();
        self.interaction.pending_submission = Some(PendingInteractionSubmission {
            key: key.clone(),
            pending_input,
            mcp_mode: self.interaction.pending_mcp_elicitation_mode.clone(),
            visible_text,
            mention_bindings,
            atomic_skill_tokens,
            pending_pastes,
            user_input_dialog: self.user_input_dialog.clone(),
            response_summary: None,
        });
        Some(key)
    }

    pub(crate) fn discard_pending_interaction_submission(
        &mut self,
        key: &TuiInteractionKey,
    ) -> bool {
        if self
            .interaction
            .pending_submission
            .as_ref()
            .is_some_and(|submission| &submission.key == key)
        {
            self.interaction.pending_submission = None;
            true
        } else {
            false
        }
    }

    pub(crate) fn restore_pending_interaction_submission(
        &mut self,
        key: &TuiInteractionKey,
        message: String,
    ) -> Option<String> {
        let submission = self.interaction.pending_submission.take()?;
        if submission.key != *key {
            self.interaction.pending_submission = Some(submission);
            return None;
        }
        self.interaction.pending_input = Some(submission.pending_input);
        self.interaction.pending_mcp_elicitation_mode = submission.mcp_mode;
        self.mention_bindings = submission.mention_bindings;
        self.atomic_skill_tokens = submission.atomic_skill_tokens;
        self.pending_pastes = submission.pending_pastes;
        self.user_input_dialog = submission.user_input_dialog;
        self.reset_assistant_stream();
        self.clear_receiving_tool_progress();
        self.push_message(ChatMessage::Diagnostic(TuiDiagnostic::from_message(
            DiagnosticContext::Interaction,
            message,
        )));
        self.set_status(AppStatus::WaitingUserInput);
        Some(submission.visible_text)
    }

    pub(crate) fn side_conversation_active(&self) -> bool {
        self.side_conversation_visible
    }

    pub(crate) fn side_conversation_available(&self) -> bool {
        self.side_conversation.is_some()
    }

    /// The config entry of the MCP server the catalog names `server`: the
    /// one entry whose name is `server` once made canonical. `None` when no
    /// entry, or more than one, is.
    pub(crate) fn mcp_server_config(&self, server: &str) -> Option<&McpServerConfig> {
        mcp_server_config_in(&self.mcp_server_configs, server)
    }

    /// What `/mcp` calls the MCP server the catalog names `server`: the name
    /// its config entry gives it, as `orca mcp list` shows it, or else the
    /// catalog's.
    pub(crate) fn mcp_server_display_name<'a>(&'a self, server: &'a str) -> &'a str {
        mcp_config_name(&self.mcp_server_configs, server)
    }

    /// Whether no thread is in view yet, its catalog with it: before the
    /// first message, `/mcp` shows the MCP servers that started with the
    /// TUI.
    pub(crate) fn mcp_servers_before_start(&self) -> bool {
        !self.surface_mcp_catalog_applied
    }

    /// The servers `/mcp` lists: the catalog's, under the names their config
    /// entries give them.
    pub(crate) fn mcp_panel_servers(&self) -> Vec<McpPanelServer> {
        self.mcp_catalog
            .servers
            .iter()
            .map(|server| McpPanelServer {
                key: server.name.clone(),
                name: self.mcp_server_display_name(&server.name).to_string(),
                status: server.status.clone(),
            })
            .collect()
    }

    pub fn new(
        event_tx: mpsc::Sender<UserAction>,
        app_version: String,
        model_name: String,
        cwd: String,
    ) -> Self {
        Self {
            transcript: TranscriptState::new(),
            image_viewer: None,
            pending_tool_image_call_id: None,
            image_renderer: ImageRenderState::default(),
            image_hit_areas: Vec::new(),
            collapsible_hit_areas: Vec::new(),
            agent_hit_areas: Vec::new(),
            status: AppStatus::Idle,
            running_started_at: None,
            app_version,
            model_name,
            reasoning_effort: orca_core::config::ReasoningEffort::default(),
            approval_mode: ApprovalMode::default(),
            pre_plan_approval_mode: None,
            settings_receipts: HashMap::new(),
            workspace_path: cwd.clone(),
            cwd,
            surface_session: SurfaceSessionProjectionState::default(),
            main_session_behind_child: SurfaceSessionProjectionState::default(),
            side_conversation: None,
            side_conversation_visible: false,
            active_session_attachment: None,
            lifecycle_cursor: None,
            workspace_git: None,
            event_tx,
            console_event_tx: None,
            approval_dialog: None,
            plan_approval_dialog: None,
            rewind: None,
            mcp_catalog: McpCatalogView::default(),
            surface_mcp_catalog_applied: false,
            mcp_server_configs: Vec::new(),
            mcp_actions_in_flight: std::collections::HashMap::new(),
            pending_mcp_prompts: Vec::new(),
            next_mcp_prompt_token: 1,
            attached_session: false,
            full_access_confirmation: None,
            command_surface: None,
            console: None,
            preview_load: None,
            catalog_read: None,
            review_work: None,
            side_draft_projection: None,
            conversation_drafts: Default::default(),
            review_comment_waits_for_enter: false,
            review_editor: None,
            review_write: None,
            confirm: None,
            confirm_visible: false,
            confirm_body_scroll: 0,
            surface_geometry: None,
            painted_surface_area: None,
            user_input_dialog: None,
            interaction: InteractionState::default(),
            approval_allowlist: std::collections::HashSet::new(),
            continued_background_approvals: std::collections::HashSet::new(),
            denied_approval_stops_turn: false,
            runtime_turn_id: None,
            startup_history_pending: false,
            awaited_turn: None,
            optimistic_submit: None,
            returned_queue_entries: HashSet::new(),
            returned_queue_notices: Vec::new(),
            turn_hold_idle_since: None,
            next_submit_token: 0,
            held_submissions: Vec::new(),
            setup_step: 0,
            setup_selection: 0,
            first_run: None,
            first_run_error: None,
            input_history: load_input_history(),
            pending_pastes: Vec::new(),
            cleared_draft: None,
            composer_images: ComposerImageState::default(),
            queued_submission: QueuedSubmissionState::default(),
            alarms: None,
            schedules: None,
            schedule_now_ms: None,
            alarm_now_ms: None,
            #[cfg(test)]
            alarm_time_zone: None,
            history_cursor: None,
            draft_before_history: None,
            last_ctrl_c: None,
            last_completed_at: None,
            surface_metrics: SurfaceMetricsState::default(),
            provider_retry: None,
            workflow_provider_retries: BTreeMap::new(),
            slash_menu: None,
            slash_menu_filter: String::new(),
            mention: MentionPopupState::default(),
            mention_bindings: MentionBindings::default(),
            atomic_skill_tokens: MentionBindings::default(),
            plan_panel: PlanPanelState::default(),
            surface_goal: SurfaceGoalProjectionState::default(),
            surface_operation: SurfaceOperationProjectionState::default(),
            surface_workflow_tasks: SurfaceWorkflowTaskProjectionState::default(),
            background_workflow_tasks: Vec::new(),
            focused_workflow_tasks: Vec::new(),
            command_ends: Default::default(),
            conversation_target: ConversationTarget::Main,
            recovery_prompt_visible: false,
            recovery_prompt_selected: 0,
            panel_mode: PanelMode::Conversation,
            workflow_panel: WorkflowPanelState::default(),
            agent_workspace: AgentWorkspaceState::default(),
            agent_dock_selected_task_id: None,
            main_behind_child: None,
            pending_console_command: None,
            finished_child: false,
            child_input: None,
            child_queue: QueuedSubmissionState::default(),
            returned_child_edit: None,
            child_mcp_catalog: McpCatalogView::default(),
            tasks_dock_expanded: false,
            announced_startup_warnings: std::collections::HashSet::new(),
            announced_subagent_batches: std::collections::HashSet::new(),
            announced_subagent_terminals: std::collections::HashSet::new(),
            task_transcript: None,
            recap: RecapState::Hidden,
            focus_cycle: 0,
            pending_workflow_notifications: VecDeque::new(),
            suppress_background_main_session_output: false,
            turn_diagnostic_seen: false,
            exit_message: None,
            terminal_lost: false,
            tick: 0,
            viewport: ViewportState::default(),
            edit_highlights: EditHighlightState::default(),
            vim_mode_label: None,
        }
    }

    /// Map a mouse position to transcript content space; `None` outside the
    /// transcript area (or before the first frame rendered it).
    pub(crate) fn transcript_pos_at(
        &self,
        column: u16,
        row: u16,
    ) -> Option<crate::selection::SelectionPos> {
        let area = self.viewport.transcript_area?;
        crate::selection::screen_to_selection_pos(
            area,
            self.viewport.viewport_base_row,
            column,
            row,
        )
    }

    /// Like [`Self::transcript_pos_at`] but clamps to the nearest transcript
    /// cell, so drags that leave the area keep tracking.
    pub(crate) fn transcript_pos_at_clamped(
        &self,
        column: u16,
        row: u16,
    ) -> Option<crate::selection::SelectionPos> {
        let area = self.viewport.transcript_area?;
        crate::selection::screen_to_selection_pos_clamped(
            area,
            self.viewport.viewport_base_row,
            column,
            row,
        )
    }

    /// The transcript cache mouse interaction should read from: the welcome
    /// cache while no messages exist, the live transcript cache afterwards.
    pub(crate) fn active_transcript_cache(&self) -> &TranscriptRenderCache {
        if self.transcript.messages.is_empty() {
            &self.transcript.welcome_render_cache
        } else {
            &self.transcript.render_cache
        }
    }

    pub(crate) fn extract_selection_text(
        &self,
        selection: &crate::selection::TranscriptSelection,
    ) -> String {
        self.active_transcript_cache().extract_text(selection)
    }

    pub(crate) fn selection_word_bounds(
        &self,
        pos: crate::selection::SelectionPos,
    ) -> Option<(
        crate::selection::SelectionPos,
        crate::selection::SelectionPos,
    )> {
        self.active_transcript_cache().word_bounds_at(pos)
    }

    pub(crate) fn selection_line_bounds(
        &self,
        pos: crate::selection::SelectionPos,
    ) -> Option<(
        crate::selection::SelectionPos,
        crate::selection::SelectionPos,
    )> {
        self.active_transcript_cache().line_bounds_at(pos)
    }

    /// How long the "copied N chars" notice stays on the status line.
    pub(crate) const COPY_NOTICE_TTL: std::time::Duration = std::time::Duration::from_secs(4);

    /// Stage `text` for the clipboard and start the status-line notice.
    pub(crate) fn stage_clipboard_copy(&mut self, text: String, now: Instant) {
        self.viewport.copy_notice = Some(CopyNotice {
            chars: text.chars().count(),
            at: now,
            // Terminals cap OSC 52 length; the app loop will skip the remote
            // write for oversized text, so the notice must not overclaim.
            local_only: text.len() > crate::clipboard::OSC52_MAX_TEXT_BYTES,
        });
        self.viewport.pending_clipboard_copy = Some(text);
    }

    pub(crate) fn finish_response_copy(&mut self) -> bool {
        let Some((position, result)) = self.viewport.response_copies.take_result() else {
            return false;
        };
        match result {
            Ok(()) => self.push_action_receipt(&format!("Copied response {position}.")),
            Err(error) => self.push_message(ChatMessage::Error(format!("Copy failed: {error}"))),
        }
        true
    }

    /// The staged copy notice while it is still fresh.
    pub fn copy_notice_at(&self, now: Instant) -> Option<CopyNotice> {
        self.viewport
            .copy_notice
            .filter(|notice| now.duration_since(notice.at) < Self::COPY_NOTICE_TTL)
    }

    /// One animation-tick step of edge-drag auto-scroll: scroll a line and
    /// grow the selection head one content row in the drag direction. The
    /// head moves in content space, so it stays glued to what it selected.
    pub(crate) fn apply_drag_edge_scroll(&mut self) {
        let Some((direction, column)) = self.viewport.drag_edge_scroll else {
            return;
        };
        let col = self
            .viewport
            .transcript_area
            .map(|area| column.saturating_sub(area.x) as usize)
            .unwrap_or(0);
        let Some(mut selection) = self
            .viewport
            .selection
            .filter(|selection| selection.dragging)
        else {
            return;
        };
        if direction < 0 {
            self.scroll_up(1usize);
            selection.head.row = selection.head.row.saturating_sub(1);
        } else {
            self.scroll_down(1usize);
            let last_row = self.viewport.total_lines.saturating_sub(1);
            selection.head.row = selection.head.row.saturating_add(1).min(last_row);
        }
        selection.head.col = col;
        self.viewport.selection = Some(selection);
    }

    /// Drop the mouse selection (and any armed edge auto-scroll).
    ///
    /// Called whenever the transcript's visual row space changes shape —
    /// terminal resize (re-wrap), message removal/replacement, or an in-place
    /// rewrite of a non-tail message. Positions kept from the old row space
    /// would highlight and copy unrelated content.
    pub(crate) fn invalidate_selection(&mut self) {
        self.viewport.selection = None;
        self.viewport.drag_edge_scroll = None;
    }

    fn allocate_message_revision(&mut self) -> u64 {
        let revision = self.transcript.next_message_revision;
        self.transcript.next_message_revision =
            self.transcript.next_message_revision.wrapping_add(1).max(1);
        revision
    }

    pub(crate) fn reconcile_message_tracking(&mut self) {
        let structure_changed =
            self.transcript.message_revisions.len() != self.transcript.messages.len();
        if self.transcript.message_revisions.len() > self.transcript.messages.len() {
            self.transcript
                .message_revisions
                .truncate(self.transcript.messages.len());
            self.transcript
                .render_cache
                .truncate(self.transcript.messages.len());
            self.invalidate_selection();
        }
        while self.transcript.message_revisions.len() < self.transcript.messages.len() {
            let revision = self.allocate_message_revision();
            self.transcript.message_revisions.push(revision);
        }
        self.transcript
            .render_cache
            .reconcile_len(self.transcript.messages.len());
        if structure_changed {
            self.rebuild_tool_call_indices();
            self.assert_tool_call_index_consistent();
        }
    }

    fn reset_message_tracking(&mut self) {
        self.transcript.message_revisions.clear();
        self.transcript.render_cache.clear();
        while self.transcript.message_revisions.len() < self.transcript.messages.len() {
            let revision = self.allocate_message_revision();
            self.transcript.message_revisions.push(revision);
        }
        self.transcript
            .render_cache
            .reconcile_len(self.transcript.messages.len());
        self.rebuild_tool_call_indices();
        self.assert_tool_call_index_consistent();
    }

    fn rebuild_tool_call_indices(&mut self) {
        self.transcript.tool_call_indices.clear();
        for (index, message) in self.transcript.messages.iter().enumerate() {
            if let ChatMessage::ToolCall { id, .. } = message {
                self.transcript
                    .tool_call_indices
                    .entry(id.clone())
                    .or_insert(index);
            }
        }
        // A run belongs to its row: once the row is gone, so is the run.
        let indices = &self.transcript.tool_call_indices;
        self.transcript
            .script_runs
            .retain(|id, _| indices.contains_key(id));
    }

    pub(crate) fn tool_call_message_index(&self, id: &str) -> Option<usize> {
        self.transcript.tool_call_indices.get(id).copied()
    }

    #[cfg(any(test, debug_assertions))]
    fn assert_tool_call_index_consistent(&self) {
        let mut canonical = HashMap::new();
        for (index, message) in self.transcript.messages.iter().enumerate() {
            if let ChatMessage::ToolCall { id, .. } = message {
                canonical.entry(id.clone()).or_insert(index);
            }
        }
        debug_assert_eq!(self.transcript.tool_call_indices, canonical);
    }

    #[cfg(not(any(test, debug_assertions)))]
    fn assert_tool_call_index_consistent(&self) {}

    #[cfg(test)]
    fn assert_surface_projection_consistent(&self, projection: &SurfaceProjectionState) {
        self.surface_session.assert_matches_projection(projection);
        self.surface_metrics.assert_matches_projection(projection);
        self.surface_workflow_tasks
            .assert_matches_projection(projection);
        debug_assert_eq!(
            self.workflow_tasks(),
            sort_workflow_tasks_for_panel(
                projection
                    .workflow_tasks
                    .iter()
                    .filter(|task| task.task_type != orca_core::task_types::TaskType::Shell)
                    .cloned()
                    .collect()
            )
        );
        self.surface_goal.assert_matches_projection(projection);
        self.surface_operation.assert_matches_projection(projection);
    }

    pub(crate) fn push_message(&mut self, message: ChatMessage) {
        self.reconcile_message_tracking();
        if matches!(&message, ChatMessage::Diagnostic(_)) {
            self.turn_diagnostic_seen = true;
        }
        if let ChatMessage::ToolCall { id, .. } = &message {
            let reused_tool_id = self.tool_call_message_index(id).is_some();
            self.remove_applied_highlights_for_tool_id(id);
            if reused_tool_id {
                self.clear_pending_edit_highlights();
            }
        }
        let revision = self.allocate_message_revision();
        if let ChatMessage::ToolCall { id, .. } = &message {
            self.transcript
                .tool_call_indices
                .entry(id.clone())
                .or_insert(self.transcript.messages.len());
        }
        self.transcript.messages.push(message);
        self.transcript.message_revisions.push(revision);
        self.transcript
            .render_cache
            .reconcile_len(self.transcript.messages.len());
        // A message landed below the viewport while the user was scrolled
        // up: feed the jump pill's unread count.
        if !self.viewport.auto_scroll {
            self.viewport.unseen_messages = self.viewport.unseen_messages.saturating_add(1);
        }
    }

    pub(crate) fn current_turn_has_diagnostic(&self) -> bool {
        self.turn_diagnostic_seen
    }

    pub(crate) fn push_user_message_with_images(
        &mut self,
        text: String,
        images: &[ComposerImageAttachment],
    ) {
        self.push_message(ChatMessage::User(text));
        for image in images {
            self.push_message(ChatMessage::Image(image.preview()));
        }
    }

    pub(crate) fn begin_image_render_frame(&mut self) {
        self.image_hit_areas = Vec::new();
    }

    pub(crate) fn replace_messages(&mut self, messages: impl IntoIterator<Item = ChatMessage>) {
        self.reset_assistant_stream();
        self.transcript.pending_deliveries.clear();
        self.reset_queued_user_messages();
        self.transcript.messages = messages.into_iter().collect();
        self.turn_diagnostic_seen = self
            .transcript
            .messages
            .iter()
            .rev()
            .take_while(|message| !matches!(message, ChatMessage::User(_)))
            .any(|message| matches!(message, ChatMessage::Diagnostic(_) | ChatMessage::Error(_)));
        self.clear_applied_edit_highlights();
        self.clear_pending_edit_highlights();
        self.reset_message_tracking();
        self.transcript.finalized_count = 0;
        self.transcript.flushed_count = 0;
        self.transcript.call_start = self.transcript.messages.len();
        self.viewport.unseen_messages = 0;
        self.invalidate_selection();
    }

    pub(crate) fn clear_messages(&mut self) {
        self.reset_assistant_stream();
        self.transcript.pending_deliveries.clear();
        self.reset_queued_user_messages();
        self.transcript.search.reset();
        self.transcript.messages.clear();
        self.turn_diagnostic_seen = false;
        self.transcript.message_revisions.clear();
        self.transcript.tool_call_indices.clear();
        self.transcript.script_runs.clear();
        self.transcript.recorded_output_without_row = None;
        self.transcript.render_cache.clear();
        self.clear_applied_edit_highlights();
        self.clear_pending_edit_highlights();
        self.transcript.finalized_count = 0;
        self.transcript.flushed_count = 0;
        self.transcript.call_start = 0;
        self.viewport.unseen_messages = 0;
        self.invalidate_selection();
    }

    pub(crate) fn reset_session_projection(&mut self) {
        self.surface_metrics.reset_turns();
        self.reset_view_projection();
    }

    pub(crate) fn reset_view_projection(&mut self) {
        crate::console::review::conversation_changed(self);
        crate::console::overview::close_shell_output(self);
        self.clear_command_surface();
        self.settings_receipts.clear();
        self.pending_tool_image_call_id = None;
        // Queue revisions and queued turn identities belong to the thread
        // being projected, and start afresh when its session is replaced.
        self.queued_submission = QueuedSubmissionState::default();
        self.alarms = None;
        self.schedules = None;
        self.refresh_agent_display_tasks();
        self.runtime_turn_id = None;
        self.surface_session.reset();
        self.lifecycle_cursor = None;
        self.task_transcript = None;
        self.clear_messages();
        self.clear_plan_panel();
        self.transcript.proposed_plan_parser = ProposedPlanStreamParser::default();
        self.surface_goal.reset();
        self.surface_operation.reset();
        self.surface_workflow_tasks.reset();
        self.background_workflow_tasks.clear();
        self.focused_workflow_tasks.clear();
        self.recovery_prompt_visible = false;
        self.recovery_prompt_selected = 0;
        self.surface_metrics.reset_view();
        self.approval_dialog = None;
        self.interaction.pending_input = None;
        self.interaction.pending_mcp_elicitation_mode = None;
        self.interaction.pending_submission = None;
        self.approval_allowlist.clear();
        self.slash_menu = None;
        self.mention = MentionPopupState::default();
        self.plan_approval_dialog = None;
        self.rewind = None;
        self.full_access_confirmation = None;
        self.user_input_dialog = None;
        self.pre_plan_approval_mode = None;
        self.reset_history_navigation();
        self.last_ctrl_c = None;
        self.panel_mode = PanelMode::Conversation;
        self.reset_workflow_panel();
        self.agent_dock_selected_task_id = None;
        self.child_input = None;
        if let Some(composer) = self.child_queue.take_pending_edit() {
            self.returned_child_edit = Some(composer);
        }
        self.child_queue = QueuedSubmissionState::default();
        self.child_mcp_catalog = McpCatalogView::default();
        self.set_conversation_target(ConversationTarget::Main);
        self.announced_startup_warnings.clear();
        self.announced_subagent_batches.clear();
        self.announced_subagent_terminals.clear();
        self.pending_workflow_notifications.clear();
        self.suppress_background_main_session_output = false;
        self.provider_retry = None;
        self.workflow_provider_retries.clear();
        self.last_completed_at = None;
        self.viewport.pending_clipboard_copy = None;
        self.viewport.response_copies = crate::clipboard::ResponseCopies::new();
        self.viewport.last_left_click = None;
        self.viewport.copy_notice = None;
        self.viewport.composer_mouse_selecting = false;
        self.viewport.scroll_offset = 0;
        self.viewport.auto_scroll = true;
        self.set_status(AppStatus::Idle);
    }

    pub(crate) fn truncate_messages(&mut self, len: usize) {
        if self
            .transcript
            .assistant_stream_tail
            .is_none_or(|tail_index| tail_index >= len)
        {
            self.reset_assistant_stream();
        }
        self.reconcile_message_tracking();
        let did_truncate = len < self.transcript.messages.len();
        if did_truncate {
            self.invalidate_selection();
            self.clear_pending_edit_highlights();
        }
        self.transcript.messages.truncate(len);
        self.transcript.message_revisions.truncate(len);
        self.transcript.render_cache.truncate(len);
        self.transcript.finalized_count = self.transcript.finalized_count.min(len);
        self.transcript.flushed_count = self.transcript.flushed_count.min(len);
        self.transcript.call_start = self.transcript.call_start.min(len);
        self.prune_applied_diff_highlights();
        if did_truncate {
            self.rebuild_tool_call_indices();
        }
    }

    pub(crate) fn replace_message(&mut self, index: usize, message: ChatMessage) -> bool {
        self.reconcile_message_tracking();
        if index >= self.transcript.messages.len() {
            return false;
        }
        self.remove_applied_highlight_for_message(index);
        let previous_tool_id =
            self.transcript
                .messages
                .get(index)
                .and_then(|message| match message {
                    ChatMessage::ToolCall { id, .. } => Some(id.clone()),
                    _ => None,
                });
        let next_tool_id = match &message {
            ChatMessage::ToolCall { id, .. } => Some(id.clone()),
            _ => None,
        };
        self.transcript.messages[index] = message;
        if previous_tool_id != next_tool_id {
            self.rebuild_tool_call_indices();
        }
        self.touch_message(index);
        true
    }

    pub(crate) fn mutate_message<R>(
        &mut self,
        index: usize,
        mutate: impl FnOnce(&mut ChatMessage) -> R,
    ) -> Option<R> {
        self.reconcile_message_tracking();
        self.remove_applied_highlight_for_message(index);
        let previous_tool_id =
            self.transcript
                .messages
                .get(index)
                .and_then(|message| match message {
                    ChatMessage::ToolCall { id, .. } => Some(id.clone()),
                    _ => None,
                });
        let result = mutate(self.transcript.messages.get_mut(index)?);
        let current_tool_id =
            self.transcript
                .messages
                .get(index)
                .and_then(|message| match message {
                    ChatMessage::ToolCall { id, .. } => Some(id.clone()),
                    _ => None,
                });
        if previous_tool_id != current_tool_id {
            self.rebuild_tool_call_indices();
        }
        self.touch_message(index);
        Some(result)
    }

    pub(crate) fn touch_message(&mut self, index: usize) -> bool {
        self.reconcile_message_tracking();
        if index >= self.transcript.message_revisions.len() {
            return false;
        }
        let old_revision = self.transcript.message_revisions[index];
        self.cancel_pending_edit_highlight_for_message(index, old_revision);
        self.remove_applied_highlight_for_message(index);
        // Rewriting any message but the tail can change its height and shift
        // every row below it. Tail rewrites (streaming deltas) leave earlier
        // rows in place, so a selection above the stream stays valid.
        if index + 1 != self.transcript.messages.len() {
            self.invalidate_selection();
        }
        let revision = self.allocate_message_revision();
        self.transcript.message_revisions[index] = revision;
        self.transcript.render_cache.invalidate(index);
        true
    }

    pub(crate) fn retain_messages(&mut self, mut keep: impl FnMut(&ChatMessage) -> bool) {
        self.reconcile_message_tracking();
        let messages = std::mem::take(&mut self.transcript.messages);
        let revisions = std::mem::take(&mut self.transcript.message_revisions);
        let active_tail = self.transcript.assistant_stream_tail;
        let mut retained_tail = None;
        let finalized_count = self.transcript.finalized_count.min(messages.len());
        let flushed_count = self.transcript.flushed_count.min(messages.len());
        let call_start = self.transcript.call_start.min(messages.len());
        let mut retained_finalized = 0;
        let mut retained_flushed = 0;
        let mut retained_before_call = 0;
        let mut retained_mask = Vec::with_capacity(messages.len());
        let mut removed_tool_revisions = Vec::new();
        for (index, (message, revision)) in messages.into_iter().zip(revisions).enumerate() {
            let retain = keep(&message);
            retained_mask.push(retain);
            if retain {
                if active_tail == Some(index) {
                    retained_tail = Some(self.transcript.messages.len());
                }
                retained_finalized += usize::from(index < finalized_count);
                retained_flushed += usize::from(index < flushed_count);
                retained_before_call += usize::from(index < call_start);
                self.transcript.messages.push(message);
                self.transcript.message_revisions.push(revision);
            } else if matches!(message, ChatMessage::ToolCall { .. }) {
                removed_tool_revisions.push(revision);
            }
        }
        self.transcript.render_cache.retain(&retained_mask);
        self.rebuild_tool_call_indices();
        if active_tail.is_some() {
            if retained_tail.is_some() {
                self.transcript.assistant_stream_tail = retained_tail;
            } else {
                self.reset_assistant_stream();
            }
        }
        self.transcript.finalized_count = retained_finalized;
        self.transcript.flushed_count = retained_flushed;
        self.transcript.call_start = retained_before_call;
        if retained_mask.iter().any(|retain| !retain) {
            for revision in removed_tool_revisions {
                self.remove_applied_highlight_revision(revision);
            }
            self.clear_pending_edit_highlights();
            self.prune_applied_diff_highlights();
            self.invalidate_selection();
        }
        self.assert_tool_call_index_consistent();
    }

    pub fn enter_running(&mut self) {
        self.enter_running_at(None);
    }

    pub(crate) fn enter_running_for_command(&mut self, action: &UserAction) {
        let previous_status = self.status;
        let pending = self.pending_console_command.take();
        self.enter_running();
        self.pending_console_command =
            if self.console.is_some() && previous_status != AppStatus::Running {
                action
                    .optimistic_command()
                    .map(|kind| (kind, previous_status))
            } else {
                pending
            };
    }

    pub(crate) fn enter_running_at(&mut self, started_at_ms: Option<u64>) {
        self.pending_console_command = None;
        self.plan_approval_dialog = None;
        self.rewind = None;
        if self.running_started_at.is_none() {
            self.turn_diagnostic_seen = false;
        }
        if self.running_started_at.is_none() || started_at_ms.is_some() {
            let now = Instant::now();
            let elapsed = started_at_ms.map_or(0, |start| {
                (chrono::Utc::now().timestamp_millis().max(0) as u64).saturating_sub(start)
            });
            self.running_started_at = Some(
                now.checked_sub(std::time::Duration::from_millis(elapsed))
                    .unwrap_or(now),
            );
        }
        self.status = AppStatus::Running;
    }

    pub fn set_status(&mut self, status: AppStatus) {
        self.pending_console_command = None;
        let became_idle = self.status != AppStatus::Idle && status == AppStatus::Idle;
        if status == AppStatus::Running {
            self.enter_running();
        } else if matches!(
            status,
            AppStatus::Compacting | AppStatus::WaitingApproval | AppStatus::WaitingUserInput
        ) {
            self.status = status;
        } else {
            self.status = status;
            self.running_started_at = None;
            self.turn_diagnostic_seen = false;
        }
        if matches!(
            status,
            AppStatus::WaitingApproval | AppStatus::WaitingUserInput
        ) && let Some(console) = self.console.as_mut()
        {
            console.focus = crate::console::ConsoleFocus::Center;
            crate::console::preview::sync_preview(self);
        }
        if became_idle {
            crate::surfaces::rewind::request_list_when_idle(self);
        }
    }

    pub fn scroll_up(&mut self, lines: impl ScrollAmount) {
        let lines = lines.as_usize();
        // With everything already on screen there is nothing to scroll: a wheel tick
        // here (trackpad inertia, an accidental touch) must not silently unpin
        // auto-follow — the view wouldn't move, so the user gets no feedback that
        // follow was disarmed, and the transcript then stops tracking new content
        // the moment it grows past one screen.
        if self.viewport.total_lines <= self.viewport.visible_height {
            return;
        }
        self.viewport.scroll_offset = self.viewport.scroll_offset.saturating_sub(lines);
        self.viewport.auto_scroll = false;
    }

    pub fn scroll_down(&mut self, lines: impl ScrollAmount) {
        let lines = lines.as_usize();
        let max_scroll = self
            .viewport
            .total_lines
            .saturating_sub(self.viewport.visible_height);
        self.viewport.scroll_offset = self
            .viewport
            .scroll_offset
            .saturating_add(lines)
            .min(max_scroll);
        if self.viewport.scroll_offset >= max_scroll {
            self.viewport.auto_scroll = true;
            // Back at the tail: nothing below is unseen any more.
            self.viewport.unseen_messages = 0;
        }
    }

    pub fn scroll_to_bottom(&mut self) {
        let max_scroll = self
            .viewport
            .total_lines
            .saturating_sub(self.viewport.visible_height);
        self.viewport.scroll_offset = max_scroll;
        self.viewport.auto_scroll = true;
        self.viewport.unseen_messages = 0;
    }

    pub fn scroll_to_top(&mut self) {
        self.viewport.scroll_offset = 0;
        self.viewport.auto_scroll = false;
    }

    pub fn accepts_mouse_scroll_at(&self, now: Instant) -> bool {
        const COMPLETION_MOUSE_SCROLL_GRACE: std::time::Duration =
            std::time::Duration::from_millis(800);
        self.last_completed_at.is_none_or(|completed_at| {
            now.duration_since(completed_at) >= COMPLETION_MOUSE_SCROLL_GRACE
        })
    }

    pub fn advance_tick(&mut self) {
        if self.status == AppStatus::Running
            || self
                .agent_display_tasks()
                .iter()
                .any(|task| task.status.is_active())
        {
            self.tick = self.tick.wrapping_add(1);
        }
    }

    /// The width the transcript last drew at. Whether a long notice collapses
    /// depends on how many rows it wraps into, so the toggles must ask at the
    /// width the renderer used. Before the first frame nothing has wrapped.
    fn transcript_width(&self) -> usize {
        self.viewport
            .transcript_area
            .map_or(usize::MAX, |area| usize::from(area.width.max(1)))
    }

    pub fn toggle_latest_expandable(&mut self) -> bool {
        // Only the live pane is mutable and re-renderable. Anything below `flushed_count`
        // has been committed to the terminal's immutable scrollback (in fully-expanded
        // form), so `e` can only toggle a live tool/subagent/reasoning message.
        let live_start = self
            .transcript
            .flushed_count
            .min(self.transcript.messages.len());
        let width = self.transcript_width();
        let live = &self.transcript.messages[live_start..];
        let changes = |message: &ChatMessage| {
            is_collapsible(message, width) && crate::ui::expanding_changes_view(message, width)
        };
        let is_thinking = |message: &ChatMessage| matches!(message, ChatMessage::Reasoning { .. });
        // `e` is "expand the latest tool output": a thinking row, which shows
        // no hint, only when no tool output or notice would change.
        let Some(index) = live
            .iter()
            .rposition(|message| !is_thinking(message) && changes(message))
            .or_else(|| {
                live.iter()
                    .rposition(|message| is_thinking(message) && changes(message))
            })
        else {
            return false;
        };
        self.mutate_message(live_start + index, |message| match message {
            ChatMessage::ToolCall { expanded, .. } => {
                *expanded = !*expanded;
            }
            ChatMessage::Reasoning { expanded, .. } => {
                *expanded = !*expanded;
            }
            ChatMessage::System { expanded, .. } => {
                *expanded = !*expanded;
            }
            _ => unreachable!(),
        });
        true
    }

    /// Expands or collapses the message at `index` — the click counterpart
    /// to `toggle_latest_expandable`. Returns `false` without touching
    /// anything when `index` is before `flushed_count` (already committed to
    /// the terminal's immutable scrollback), out of range, or not a
    /// collapsible message.
    pub fn toggle_expandable_at(&mut self, index: usize) -> bool {
        if index < self.transcript.flushed_count {
            return false;
        }
        let Some(message) = self.transcript.messages.get(index) else {
            return false;
        };
        if !is_collapsible(message, self.transcript_width()) {
            return false;
        }
        self.mutate_message(index, |message| match message {
            ChatMessage::ToolCall { expanded, .. } => {
                *expanded = !*expanded;
            }
            ChatMessage::Reasoning { expanded, .. } => {
                *expanded = !*expanded;
            }
            ChatMessage::System { expanded, .. } => {
                *expanded = !*expanded;
            }
            _ => unreachable!(),
        });
        true
    }

    /// `Shift+E`: one target state for every collapsible live message rather
    /// than flipping each row independently. If any of them is collapsed,
    /// expands them all; if they are all already expanded, collapses them
    /// all. Live == not yet flushed to the terminal's immutable scrollback
    /// (see `toggle_latest_expandable`). Returns whether anything changed —
    /// always `true` when the live pane has at least one collapsible
    /// message, since the target is by construction the opposite of the
    /// current uniform state.
    pub fn toggle_all_expandable(&mut self) -> bool {
        let live_start = self
            .transcript
            .flushed_count
            .min(self.transcript.messages.len());
        let width = self.transcript_width();
        let collapsible_indices: Vec<usize> = self.transcript.messages[live_start..]
            .iter()
            .enumerate()
            .filter(|(_, message)| is_collapsible(message, width))
            .map(|(offset, _)| live_start + offset)
            .collect();
        if collapsible_indices.is_empty() {
            return false;
        }
        let all_expanded = collapsible_indices.iter().all(|&index| {
            matches!(
                self.transcript.messages[index],
                ChatMessage::ToolCall { expanded: true, .. }
                    | ChatMessage::Reasoning { expanded: true, .. }
                    | ChatMessage::System { expanded: true, .. }
            )
        });
        let target = !all_expanded;
        for index in collapsible_indices {
            self.mutate_message(index, |message| match message {
                ChatMessage::ToolCall { expanded, .. } => *expanded = target,
                ChatMessage::Reasoning { expanded, .. } => *expanded = target,
                ChatMessage::System { expanded, .. } => *expanded = target,
                _ => unreachable!(),
            });
        }
        true
    }
}

impl AppState {
    pub fn nth_final_assistant_response(&self, position: usize) -> Option<&str> {
        if position == 0 {
            return None;
        }
        self.transcript
            .messages
            .iter()
            .rev()
            .filter_map(|message| match message {
                ChatMessage::Assistant(text) => Some(text.as_str()),
                _ => None,
            })
            .nth(position - 1)
    }

    /// Allowlist key for a tool alone.
    pub fn approval_key_tool(tool: &str) -> String {
        tool.to_string()
    }

    /// Allowlist key for a tool scoped to a specific target.
    pub fn approval_key_target(tool: &str, target: &str) -> String {
        format!("{tool}\u{0}{target}")
    }

    /// Allowlist key for every tool on an MCP server (a saved or
    /// session-only "always allow this server" grant).
    pub fn approval_key_mcp_server(server: &str) -> String {
        format!("mcp__{server}__*")
    }

    /// True if a pending approval for this tool/target was already granted an
    /// "always allow" this session, whether by tool, by target, or (for an
    /// MCP tool) by its whole server. A grant for every app never covers
    /// command-running apps, password entry, one of the user's existing windows,
    /// or a computer call without an app; command-running apps and windows can
    /// still be granted by their exact target.
    pub fn approval_is_allowlisted(&self, tool: &str, target: Option<&str>) -> bool {
        let tool_grant_applies = tool != "computer"
            || target.is_some_and(|target| {
                let target = orca_core::computer_apps::ComputerTarget::parse(target);
                !target.secure
                    && target.window.is_none()
                    && !orca_core::computer_apps::runs_commands(&target.app)
            });
        if tool_grant_applies
            && self
                .approval_allowlist
                .contains(&Self::approval_key_tool(tool))
        {
            return true;
        }
        if let Some(server) = orca_core::mcp_types::mcp_tool_server(tool)
            && self
                .approval_allowlist
                .contains(&Self::approval_key_mcp_server(server))
        {
            return true;
        }
        if let Some(target) = target {
            return self
                .approval_allowlist
                .contains(&Self::approval_key_target(tool, target));
        }
        false
    }

    /// Whether the message at `index` will never change again, so it is safe to flush
    /// into the append-only scrollback.
    ///
    /// - A finalized message (`index < finalized_count`) is frozen by definition.
    /// - A `ToolCall`/`Subagent` is settled once it leaves the `running` status; its
    ///   output/diff are then complete.
    /// - A `Reasoning`/`Assistant`/`ProposedPlan` block grows via streaming deltas only
    ///   while it is the last message, so it is settled once a newer message follows it,
    ///   or once the turn ends (`turn_ended`).
    /// - Everything else (`User`/`Diagnostic`/`Error`/`System`/`PlanUpdate`) is immutable on
    ///   arrival.
    fn message_is_settled(&self, index: usize, turn_ended: bool) -> bool {
        if index < self.transcript.finalized_count {
            return true;
        }
        let is_last = index + 1 == self.transcript.messages.len();
        match &self.transcript.messages[index] {
            ChatMessage::ToolCall { status, .. } => {
                !matches!(status.as_str(), "running" | "receiving")
            }
            ChatMessage::Reasoning { .. }
            | ChatMessage::Assistant(_)
            | ChatMessage::ProposedPlan(_) => turn_ended || !is_last,
            ChatMessage::AssistantChunk { .. }
            | ChatMessage::AssistantCutShort(_)
            | ChatMessage::User(_)
            | ChatMessage::Image(_)
            | ChatMessage::Diagnostic(_)
            | ChatMessage::Error(_)
            | ChatMessage::Delivery(_)
            | ChatMessage::System { .. }
            | ChatMessage::PlanUpdate { .. } => true,
        }
    }

    /// The new value `flushed_count` may advance to: the end of the longest run of
    /// settled messages starting at the current `flushed_count`. Scrollback is
    /// append-only, so a single unsettled message (e.g. a still-running tool call)
    /// blocks everything after it from flushing, even if those later messages are
    /// themselves settled — flushing them now would print them out of order.
    pub fn flushable_prefix_end(&self, turn_ended: bool) -> usize {
        let mut end = self.transcript.flushed_count;
        while end < self.transcript.messages.len() && self.message_is_settled(end, turn_ended) {
            end += 1;
        }
        end
    }

    pub fn remove_after_last_user(&mut self) {
        if let Some(index) = self
            .transcript
            .messages
            .iter()
            .rposition(|message| matches!(message, ChatMessage::User(_)))
        {
            self.truncate_messages(index);
        }
    }
}

#[cfg(test)]
#[path = "state_integration_tests.rs"]
mod tests;

impl AppState {
    pub(crate) fn submission_target(&self, steer: bool) -> crate::protocol::SubmissionTarget {
        use crate::protocol::{MessageTarget, SubmissionTarget};

        let thread_id = self.surface_session.thread_id();
        let mut target = SubmissionTarget {
            attachment: self.active_session_attachment,
            ..SubmissionTarget::default()
        };
        if let Some(task_id) = self.conversation_target.task_id() {
            target.destination = MessageTarget::ReadOnly;
            if let Some(context) = self.child_input.as_ref()
                && let Some(thread) = thread_id
                && !self.finished_child
                && context.thread_id == thread
            {
                target.destination = MessageTarget::Agent {
                    owner: context.owner.clone(),
                    task_id: task_id.to_owned(),
                    thread,
                };
                if steer {
                    target.operation = self.foreground_operation_id().cloned();
                }
            }
        } else if self.side_conversation_active()
            && let Some(thread) = thread_id
        {
            target.destination = MessageTarget::Side { thread };
        } else {
            target.main_thread = thread_id;
        }
        target
    }

    pub(crate) fn composer_mcp_catalog(&self) -> &McpCatalogView {
        if self.conversation_target.task_id().is_some() {
            &self.child_mcp_catalog
        } else {
            &self.mcp_catalog
        }
    }
}
