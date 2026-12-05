#![allow(dead_code)]

use std::collections::BTreeMap;

use orca_core::approval_types::ActionKind;
use orca_core::cost_types::UsageTotals;
use orca_core::goal_types::ThreadGoal;
use orca_core::plan_types::{PlanItem, PlanStatus};
use orca_core::task_types::{
    BackgroundTaskSummary, PendingToolCallSummary, TaskLifetime, TaskStatus, TaskType,
    WorkflowAgentTaskSummary, WorkflowPhaseTaskSummary, WorkflowTaskProgress,
};
use orca_core::workflow_types::{WorkflowAgentStatus, WorkflowRunStatus};
use orca_runtime::surface::{
    AssistantChannel, AssistantPatch, ByteOffset, ItemPatch, OperationPatch, OperationTerminal,
    SurfaceAssistantStream, SurfaceAssistantStreamState, SurfaceCommitBatch,
    SurfaceCompletedModelResponse, SurfaceCursor, SurfaceEvent, SurfaceFileChange, SurfaceGoal,
    SurfaceGoalPauseReason, SurfaceGoalReceiptState, SurfaceGoalState, SurfaceInputPresentation,
    SurfaceItem, SurfaceMcpCatalogSnapshot, SurfaceMcpServerStatus, SurfaceOperationFence,
    SurfaceOperationId, SurfaceReduceMode, SurfaceReduceResult, SurfaceReducerErrorCode,
    SurfaceReducerState, SurfaceStreamId, SurfaceTaskStatus, SurfaceToolRequest,
    SurfaceToolResultKind, SurfaceUserInputState, SurfaceWorkflow, SurfaceWorkflowAgentStatus,
    SurfaceWorkflowStatus, ThreadPersistence, ToolPatch, UnixMillis,
};

use crate::protocol::{TuiEvent, TuiTaskLifecycle};
use crate::types::AppState;

/// Runtime-derived values that the TUI must keep in lockstep with the
/// authoritative surface reducer after each projected batch.
#[derive(Clone, Debug, PartialEq)]
#[doc(hidden)]
pub struct SurfaceProjectionState {
    pub(crate) cursor: SurfaceCursor,
    pub(crate) session_id: Option<String>,
    pub(crate) title: String,
    pub(crate) usage_revision: u64,
    pub(crate) usage: UsageTotals,
    pub(crate) context_revision: u64,
    pub(crate) context_used_tokens: usize,
    pub(crate) context_limit_tokens: usize,
    pub(crate) workflow_tasks: Vec<BackgroundTaskSummary>,
    pub(crate) current_goal: Option<ThreadGoal>,
    pub(crate) foreground_operation_id: Option<SurfaceOperationId>,
    pub(crate) recoverable_operation_id: Option<SurfaceOperationId>,
    pub(crate) goal_presentation: Option<GoalProjectionPresentation>,
    pub(crate) session_presentation: Option<SessionProjectionPresentation>,
    pub(crate) mcp_catalog: McpCatalogView,
}

/// The thread's MCP servers as `/mcp` shows them, with the tools and prompts
/// of the connected ones. Servers, tools and prompts are all keyed by the
/// catalog's server name, which is canonical (`My-Server` is `my_server`).
#[derive(Clone, Debug, Default, Eq, PartialEq)]
#[doc(hidden)]
pub struct McpCatalogView {
    pub(crate) servers: Vec<McpServerView>,
    pub(crate) tools: Vec<McpToolView>,
    pub(crate) prompts: Vec<McpPromptView>,
    pub(crate) attachment_configs: Option<crate::protocol::McpAttachmentConfigs>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct McpServerView {
    pub(crate) name: String,
    pub(crate) status: McpServerStatusView,
    /// Why its prompts could not be listed, when it connected but
    /// `prompts/list` failed.
    pub(crate) prompts_error: Option<String>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum McpServerStatusView {
    Connected,
    Failed(String),
    NeedsLogin,
    Disabled,
    Starting,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct McpToolView {
    pub(crate) server: String,
    /// The server's own name for the tool, which `enabled_tools` and
    /// `disabled_tools` take.
    pub(crate) name: String,
    /// The tool's name in Orca (`mcp__<server>__<tool>`, canonical), which
    /// a permission rule names it by.
    pub(crate) rule_name: String,
    pub(crate) read_only: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct McpPromptView {
    pub(crate) server: String,
    pub(crate) name: String,
    pub(crate) description: Option<String>,
    /// Each argument's name and whether it is required, in the order the
    /// server declared them.
    pub(crate) arguments: Vec<(String, bool)>,
}

impl McpCatalogView {
    pub(crate) fn from_surface(catalog: &SurfaceMcpCatalogSnapshot) -> Self {
        Self {
            attachment_configs: None,
            servers: catalog
                .servers
                .iter()
                .map(|server| McpServerView {
                    name: server.name.as_str().to_string(),
                    status: McpServerStatusView::from_surface(&server.status),
                    prompts_error: server
                        .prompts_error
                        .as_ref()
                        .map(|reason| reason.as_str().to_string()),
                })
                .collect(),
            tools: catalog
                .tools
                .iter()
                .map(|tool| McpToolView {
                    server: tool.server.as_str().to_string(),
                    name: tool.name.as_str().to_string(),
                    rule_name: tool.schema_name.as_str().to_string(),
                    read_only: tool.read_only,
                })
                .collect(),
            prompts: catalog
                .prompts
                .iter()
                .map(|prompt| McpPromptView {
                    server: prompt.server.as_str().to_string(),
                    name: prompt.name.as_str().to_string(),
                    description: prompt
                        .description
                        .as_ref()
                        .map(|description| description.as_str().to_string()),
                    arguments: prompt
                        .arguments
                        .iter()
                        .map(|argument| (argument.name.as_str().to_string(), argument.required))
                        .collect(),
                })
                .collect(),
        }
    }

    /// The catalog of `registry`, the MCP servers that started with the
    /// TUI, before a thread has taken them: as the thread that takes them
    /// will list them.
    pub(crate) fn from_registry(registry: &orca_mcp::McpRegistry) -> Self {
        Self::from_surface(&orca_runtime::mcp_catalog_snapshot(registry))
    }

    /// The tools of the server the catalog names `server`.
    pub(crate) fn server_tools<'a>(
        &'a self,
        server: &'a str,
    ) -> impl Iterator<Item = &'a McpToolView> + 'a {
        self.tools.iter().filter(move |tool| tool.server == server)
    }

    /// The prompts of the server the catalog names `server`.
    pub(crate) fn server_prompts<'a>(
        &'a self,
        server: &'a str,
    ) -> impl Iterator<Item = &'a McpPromptView> + 'a {
        self.prompts
            .iter()
            .filter(move |prompt| prompt.server == server)
    }
}

impl McpServerStatusView {
    pub(crate) fn from_surface(status: &SurfaceMcpServerStatus) -> Self {
        match status {
            SurfaceMcpServerStatus::Ready => Self::Connected,
            SurfaceMcpServerStatus::Failed { message } => {
                Self::Failed(message.as_str().to_string())
            }
            SurfaceMcpServerStatus::NeedsLogin => Self::NeedsLogin,
            SurfaceMcpServerStatus::Disabled => Self::Disabled,
            SurfaceMcpServerStatus::Starting => Self::Starting,
        }
    }

    /// How `/mcp`'s list words the status of a server with `tools` tools:
    /// `connected · 2 tools` for a connected one, or else as [`Self::label`]
    /// does. With `tools` unknown, a connected one is just `connected`.
    pub(crate) fn summary(&self, tools: Option<usize>) -> String {
        match (self, tools) {
            (Self::Connected, Some(tools)) => {
                let noun = if tools == 1 { "tool" } else { "tools" };
                format!("{} · {tools} {noun}", self.label())
            }
            _ => self.label(),
        }
    }

    /// How `/mcp` words the status: `connected`, `failed: {message}`,
    /// `needs login`, `disabled` or `starting`.
    pub(crate) fn label(&self) -> String {
        match self {
            Self::Connected => "connected".to_string(),
            Self::Failed(message) => format!("failed: {message}"),
            Self::NeedsLogin => "needs login".to_string(),
            Self::Disabled => "disabled".to_string(),
            Self::Starting => "starting".to_string(),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum SessionProjectionPresentation {
    Renamed,
    Forked,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum SurfaceSessionProjectionEffect {
    Renamed { title: String },
    Forked { title: String },
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum SurfaceSessionProjectionApply {
    Rejected,
    Accepted(Option<SurfaceSessionProjectionEffect>),
}

#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct SurfaceSessionProjectionState {
    session_id: Option<String>,
    title: Option<String>,
    cursor: Option<SurfaceCursor>,
    presented_cursor: Option<SurfaceCursor>,
}

impl SurfaceSessionProjectionState {
    pub(crate) fn accepts_reset(projection: &SurfaceProjectionState) -> bool {
        projection.session_presentation.is_none() || projection.session_id.is_some()
    }

    pub(crate) fn reset(&mut self) {
        *self = Self::default();
    }

    pub(crate) fn thread_id(&self) -> Option<String> {
        self.cursor
            .as_ref()
            .map(|cursor| uuid::Uuid::from_bytes(*cursor.thread_id.as_bytes()).to_string())
    }

    pub(crate) fn session_id(&self) -> Option<&str> {
        self.session_id.as_deref()
    }

    pub(crate) fn title(&self) -> Option<&str> {
        self.title.as_deref()
    }

    pub(crate) fn apply_projection(
        &mut self,
        projection: &SurfaceProjectionState,
    ) -> SurfaceSessionProjectionApply {
        if projection.session_presentation.is_some() && projection.session_id.is_none() {
            return SurfaceSessionProjectionApply::Rejected;
        }

        match self.cursor.as_ref() {
            None => {}
            Some(current)
                if current.thread_id != projection.cursor.thread_id
                    || current.incarnation != projection.cursor.incarnation =>
            {
                return SurfaceSessionProjectionApply::Rejected;
            }
            Some(current) if projection.cursor.next_seq < current.next_seq => {
                return SurfaceSessionProjectionApply::Rejected;
            }
            Some(current) if projection.cursor.next_seq == current.next_seq => {
                if current != &projection.cursor
                    || self.session_id != projection.session_id
                    || self.title.as_deref() != Some(projection.title.as_str())
                {
                    return SurfaceSessionProjectionApply::Rejected;
                }
            }
            Some(_) => {}
        }

        if self.cursor.as_ref() != Some(&projection.cursor) {
            self.session_id.clone_from(&projection.session_id);
            self.title = Some(projection.title.clone());
            self.cursor = Some(projection.cursor.clone());
        }

        let effect = projection.session_presentation.and_then(|presentation| {
            if self.presented_cursor.as_ref() == Some(&projection.cursor) {
                return None;
            }
            let title = self.title.clone()?;
            self.presented_cursor = Some(projection.cursor.clone());
            Some(match presentation {
                SessionProjectionPresentation::Renamed => {
                    SurfaceSessionProjectionEffect::Renamed { title }
                }
                SessionProjectionPresentation::Forked => {
                    SurfaceSessionProjectionEffect::Forked { title }
                }
            })
        });
        SurfaceSessionProjectionApply::Accepted(effect)
    }

    pub(crate) fn assert_matches_projection(&self, projection: &SurfaceProjectionState) {
        #[cfg(any(test, debug_assertions))]
        {
            debug_assert_eq!(self.cursor.as_ref(), Some(&projection.cursor));
            debug_assert_eq!(self.session_id, projection.session_id);
            debug_assert_eq!(self.title.as_deref(), Some(projection.title.as_str()));
        }
        #[cfg(not(any(test, debug_assertions)))]
        let _ = projection;
    }

    #[cfg(test)]
    pub(crate) fn replace_for_test(&mut self, session_id: Option<String>, title: Option<String>) {
        self.session_id = session_id;
        self.title = title;
        self.cursor = None;
        self.presented_cursor = None;
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum GoalProjectionPresentation {
    Updated,
    Cleared,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum SurfaceGoalProjectionEffect {
    Updated(ThreadGoal),
    Cleared,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct SurfaceGoalProjectionState {
    current: Option<ThreadGoal>,
    cursor: Option<SurfaceCursor>,
    presented_cursor: Option<SurfaceCursor>,
}

impl SurfaceGoalProjectionState {
    pub(crate) fn reset(&mut self) {
        *self = Self::default();
    }

    pub(crate) fn current(&self) -> Option<&ThreadGoal> {
        self.current.as_ref()
    }

    pub(crate) fn apply_projection(
        &mut self,
        projection: &SurfaceProjectionState,
    ) -> Option<SurfaceGoalProjectionEffect> {
        let accepts_projection = match self.cursor.as_ref() {
            None => true,
            Some(current)
                if current.thread_id != projection.cursor.thread_id
                    || current.incarnation != projection.cursor.incarnation =>
            {
                false
            }
            Some(current) if projection.cursor.next_seq < current.next_seq => false,
            Some(current) if projection.cursor.next_seq == current.next_seq => {
                self.current == projection.current_goal
            }
            Some(_) => true,
        };
        if !accepts_projection {
            return None;
        }

        if self.cursor.as_ref() != Some(&projection.cursor) {
            self.current = projection.current_goal.clone();
            self.cursor = Some(projection.cursor.clone());
        }

        let presentation = projection.goal_presentation?;
        if self.cursor.as_ref() != Some(&projection.cursor)
            || self.presented_cursor.as_ref() == Some(&projection.cursor)
        {
            return None;
        }
        let effect = match (presentation, self.current.as_ref()) {
            (GoalProjectionPresentation::Updated, Some(goal)) => {
                SurfaceGoalProjectionEffect::Updated(goal.clone())
            }
            (GoalProjectionPresentation::Cleared, None) => SurfaceGoalProjectionEffect::Cleared,
            _ => return None,
        };
        self.presented_cursor = Some(projection.cursor.clone());
        Some(effect)
    }

    pub(crate) fn assert_matches_projection(&self, projection: &SurfaceProjectionState) {
        #[cfg(any(test, debug_assertions))]
        {
            debug_assert_eq!(self.cursor.as_ref(), Some(&projection.cursor));
            debug_assert_eq!(self.current, projection.current_goal);
        }
        #[cfg(not(any(test, debug_assertions)))]
        let _ = projection;
    }

    #[cfg(test)]
    pub(crate) fn replace_for_test(&mut self, goal: Option<ThreadGoal>) {
        self.current = goal;
        self.cursor = None;
        self.presented_cursor = None;
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum SurfaceOperationProjectionEffect {
    RecoveryPromptShown,
    RecoveryPromptCleared,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum SurfaceOperationProjectionApply {
    Rejected,
    Accepted(Option<SurfaceOperationProjectionEffect>),
}

#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct SurfaceOperationProjectionState {
    foreground_operation_id: Option<SurfaceOperationId>,
    recoverable_operation_id: Option<SurfaceOperationId>,
    cursor: Option<SurfaceCursor>,
}

impl SurfaceOperationProjectionState {
    pub(crate) fn accepts_reset(projection: &SurfaceProjectionState) -> bool {
        projection
            .recoverable_operation_id
            .as_ref()
            .is_none_or(|recovery| projection.foreground_operation_id.as_ref() == Some(recovery))
    }

    pub(crate) fn reset(&mut self) {
        *self = Self::default();
    }

    pub(crate) fn foreground_operation_id(&self) -> Option<&SurfaceOperationId> {
        self.foreground_operation_id.as_ref()
    }

    pub(crate) fn recoverable_operation_id(&self) -> Option<&SurfaceOperationId> {
        self.recoverable_operation_id.as_ref()
    }

    pub(crate) fn apply_projection(
        &mut self,
        projection: &SurfaceProjectionState,
    ) -> SurfaceOperationProjectionApply {
        if !Self::accepts_reset(projection) {
            return SurfaceOperationProjectionApply::Rejected;
        }
        match self.cursor.as_ref() {
            None => {}
            Some(current)
                if current.thread_id != projection.cursor.thread_id
                    || current.incarnation != projection.cursor.incarnation
                    || projection.cursor.next_seq < current.next_seq =>
            {
                return SurfaceOperationProjectionApply::Rejected;
            }
            Some(current) if projection.cursor.next_seq == current.next_seq => {
                if current != &projection.cursor
                    || self.foreground_operation_id != projection.foreground_operation_id
                    || self.recoverable_operation_id != projection.recoverable_operation_id
                {
                    return SurfaceOperationProjectionApply::Rejected;
                }
                return SurfaceOperationProjectionApply::Accepted(None);
            }
            Some(_) => {}
        }

        let recovery_changed = self.recoverable_operation_id != projection.recoverable_operation_id;
        self.foreground_operation_id
            .clone_from(&projection.foreground_operation_id);
        self.recoverable_operation_id
            .clone_from(&projection.recoverable_operation_id);
        self.cursor = Some(projection.cursor.clone());
        let effect = recovery_changed.then(|| {
            if self.recoverable_operation_id.is_some() {
                SurfaceOperationProjectionEffect::RecoveryPromptShown
            } else {
                SurfaceOperationProjectionEffect::RecoveryPromptCleared
            }
        });
        SurfaceOperationProjectionApply::Accepted(effect)
    }

    pub(crate) fn assert_matches_projection(&self, projection: &SurfaceProjectionState) {
        #[cfg(any(test, debug_assertions))]
        {
            debug_assert_eq!(self.cursor.as_ref(), Some(&projection.cursor));
            debug_assert_eq!(
                self.foreground_operation_id,
                projection.foreground_operation_id
            );
            debug_assert_eq!(
                self.recoverable_operation_id,
                projection.recoverable_operation_id
            );
        }
        #[cfg(not(any(test, debug_assertions)))]
        let _ = projection;
    }

    #[cfg(test)]
    pub(crate) fn replace_for_test(
        &mut self,
        foreground_operation_id: Option<SurfaceOperationId>,
        recoverable_operation_id: Option<SurfaceOperationId>,
    ) {
        self.foreground_operation_id = foreground_operation_id;
        self.recoverable_operation_id = recoverable_operation_id;
        self.cursor = None;
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct SurfaceWorkflowTaskProjectionState {
    tasks: Vec<BackgroundTaskSummary>,
    cursor: Option<SurfaceCursor>,
}

impl SurfaceWorkflowTaskProjectionState {
    pub(crate) fn reset(&mut self) {
        *self = Self::default();
    }

    pub(crate) fn apply_projection(&mut self, projection: &SurfaceProjectionState) -> bool {
        match self.cursor.as_ref() {
            None => {}
            Some(current)
                if current.thread_id != projection.cursor.thread_id
                    || current.incarnation != projection.cursor.incarnation
                    || projection.cursor.next_seq < current.next_seq =>
            {
                return false;
            }
            Some(current) if projection.cursor.next_seq == current.next_seq => {
                return current == &projection.cursor && self.tasks == projection.workflow_tasks;
            }
            Some(_) => {}
        }

        self.tasks.clone_from(&projection.workflow_tasks);
        self.cursor = Some(projection.cursor.clone());
        true
    }

    pub(crate) fn assert_matches_projection(&self, projection: &SurfaceProjectionState) {
        #[cfg(any(test, debug_assertions))]
        {
            debug_assert_eq!(self.cursor.as_ref(), Some(&projection.cursor));
            debug_assert_eq!(self.tasks, projection.workflow_tasks);
        }
        #[cfg(not(any(test, debug_assertions)))]
        let _ = projection;
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct TurnUsage {
    pub index: usize,
    pub cost_usd: f64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_tokens: u64,
    pub peak: bool,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct SurfaceMetricsState {
    usage: UsageTotals,
    turn_peak: Option<bool>,
    terminal_usage: Option<UsageTotals>,
    turns: std::collections::VecDeque<TurnUsage>,
    usage_revision: Option<u64>,
    context_revision: Option<u64>,
    context_used_tokens: usize,
    context_limit_tokens: usize,
}

impl SurfaceMetricsState {
    pub(crate) fn reset_view(&mut self) {
        *self = Self {
            turns: std::mem::take(&mut self.turns),
            ..Self::default()
        };
    }

    pub(crate) fn begin_turn(&mut self, peak: bool) {
        self.turn_peak.get_or_insert(peak);
    }

    pub(crate) fn discard_turn(&mut self) {
        self.turn_peak = None;
        self.terminal_usage = None;
    }

    pub(crate) fn reset_turns(&mut self) {
        self.discard_turn();
        self.turns = Default::default();
    }

    pub(crate) fn set_terminal_usage(&mut self, usage: UsageTotals) {
        if self.turn_peak.is_some() {
            self.terminal_usage = Some(usage);
        }
    }

    pub(crate) fn finish_turn(&mut self) {
        let (Some(peak), Some(usage)) = (self.turn_peak.take(), self.terminal_usage.take()) else {
            return;
        };
        let index = self.turns.back().map_or(1, |previous| previous.index + 1);
        if self.turns.len() == 100 {
            self.turns.pop_front();
        }
        self.turns.push_back(TurnUsage {
            index,
            cost_usd: usage.estimated_cost_usd,
            input_tokens: usage.input_tokens,
            output_tokens: usage.output_tokens,
            cache_tokens: usage.cache_tokens,
            peak,
        });
    }

    pub(crate) fn turns(&self) -> &std::collections::VecDeque<TurnUsage> {
        &self.turns
    }

    pub(crate) fn rejects_usage_revision(&self, revision: u64) -> bool {
        self.usage_revision
            .is_some_and(|current| revision < current)
    }

    pub(crate) fn apply_projection(&mut self, projection: &SurfaceProjectionState) {
        self.usage = projection.usage.clone();
        self.usage_revision = Some(projection.usage_revision);
        if self
            .context_revision
            .is_none_or(|current| projection.context_revision > current)
        {
            self.context_revision = Some(projection.context_revision);
            self.context_used_tokens = projection.context_used_tokens;
            self.context_limit_tokens = projection.context_limit_tokens;
        }
    }

    pub(crate) fn apply_acp_metrics(&mut self, metrics: crate::protocol::AcpMetricsSnapshot) {
        self.usage = metrics.usage;
        self.context_used_tokens = metrics.context_used_tokens;
        self.context_limit_tokens = metrics.context_limit_tokens;
        self.usage_revision = None;
        self.context_revision = None;
    }

    pub(crate) fn usage(&self) -> &UsageTotals {
        &self.usage
    }

    pub(crate) fn context_used_tokens(&self) -> usize {
        self.context_used_tokens
    }

    pub(crate) fn context_limit_tokens(&self) -> usize {
        self.context_limit_tokens
    }

    pub(crate) fn assert_matches_projection(&self, projection: &SurfaceProjectionState) {
        #[cfg(any(test, debug_assertions))]
        {
            debug_assert_eq!(self.usage, projection.usage);
            debug_assert_eq!(self.usage_revision, Some(projection.usage_revision));
            debug_assert_eq!(self.context_revision, Some(projection.context_revision));
            debug_assert_eq!(self.context_used_tokens, projection.context_used_tokens);
            debug_assert_eq!(self.context_limit_tokens, projection.context_limit_tokens);
        }
        #[cfg(not(any(test, debug_assertions)))]
        let _ = projection;
    }
}

impl AppState {
    /// Returns the recorded session id from the latest accepted surface snapshot.
    pub fn current_session_id(&self) -> Option<&str> {
        self.surface_session.session_id()
    }

    /// Returns the title from the latest accepted surface snapshot.
    pub fn current_session_title(&self) -> Option<&str> {
        self.surface_session.title()
    }

    /// Returns usage from the latest committed runtime surface snapshot.
    pub fn usage(&self) -> &UsageTotals {
        self.surface_metrics.usage()
    }

    /// Returns context usage from the latest committed context revision.
    pub fn context_used_tokens(&self) -> usize {
        self.surface_metrics.context_used_tokens()
    }

    /// Returns the context limit from the latest committed context revision.
    pub fn context_limit_tokens(&self) -> usize {
        self.surface_metrics.context_limit_tokens()
    }

    /// Returns the latest Goal from an accepted runtime surface snapshot.
    pub fn current_goal(&self) -> Option<&ThreadGoal> {
        self.surface_goal.current()
    }

    /// Returns the foreground operation from the latest accepted surface snapshot.
    pub fn foreground_operation_id(&self) -> Option<&SurfaceOperationId> {
        self.surface_operation.foreground_operation_id()
    }

    /// Returns the recoverable operation from the latest accepted surface snapshot.
    pub fn recoverable_operation_id(&self) -> Option<&SurfaceOperationId> {
        self.surface_operation.recoverable_operation_id()
    }

    #[cfg(test)]
    pub(crate) fn replace_current_goal_for_test(&mut self, goal: Option<ThreadGoal>) {
        self.surface_goal.replace_for_test(goal);
    }

    #[cfg(test)]
    pub(crate) fn replace_surface_operation_for_test(
        &mut self,
        foreground_operation_id: Option<SurfaceOperationId>,
        recoverable_operation_id: Option<SurfaceOperationId>,
    ) {
        self.surface_operation
            .replace_for_test(foreground_operation_id, recoverable_operation_id);
    }

    #[cfg(test)]
    pub(crate) fn replace_session_identity_for_test(
        &mut self,
        session_id: Option<String>,
        title: Option<String>,
    ) {
        self.surface_session.replace_for_test(session_id, title);
    }
}

fn tool_row_target(request: &SurfaceToolRequest) -> Option<String> {
    crate::hosted_session::alarm_or_schedule_row_target(
        request.name.as_str(),
        request.raw_arguments.as_str(),
    )
    .or_else(|| {
        request
            .target
            .as_ref()
            .map(|target| target.as_str().to_string())
    })
}

pub(crate) fn history_messages_from_surface_snapshot(
    snapshot: &orca_runtime::surface::SurfaceSnapshot,
) -> Vec<crate::transcript_state::ChatMessage> {
    positioned_history_from_surface_snapshot(snapshot)
        .into_iter()
        .map(|row| row.message)
        .collect()
}

pub(crate) struct PositionedHistoryRow<'a> {
    pub(crate) message: crate::transcript_state::ChatMessage,
    pub(crate) position: Option<u64>,
    pub(crate) system_text: Option<&'a str>,
}

pub(crate) fn positioned_history_from_surface_snapshot(
    snapshot: &orca_runtime::surface::SurfaceSnapshot,
) -> Vec<PositionedHistoryRow<'_>> {
    let mut rows = Vec::new();
    let mut start = 0;
    let project_items = |items| {
        history_rows_from_surface_items(items, &snapshot.tools)
            .into_iter()
            .map(|(item, message)| {
                let id = match item {
                    SurfaceItem::UserMessage { id, .. }
                    | SurfaceItem::SystemMessage { id, .. }
                    | SurfaceItem::AssistantMessage { id, .. }
                    | SurfaceItem::AssistantReasoning { id, .. }
                    | SurfaceItem::AssistantPlan { id, .. }
                    | SurfaceItem::ToolResultMessage { id, .. } => id,
                };
                let position = snapshot
                    .transcript_positions
                    .get(&format!("item:{}", id.as_str()))
                    .map(|position| position.get());
                let system_text = match item {
                    SurfaceItem::SystemMessage { content, .. } => Some(content.as_str()),
                    _ => None,
                };
                PositionedHistoryRow {
                    message,
                    position,
                    system_text,
                }
            })
    };
    for (boundary, position, text) in crate::subagent_lines::positioned_lines(snapshot) {
        rows.extend(project_items(&snapshot.items[start..boundary]));
        rows.push(PositionedHistoryRow {
            message: crate::transcript_state::ChatMessage::System {
                text,
                expanded: false,
            },
            position: position.map(|position| position.get()),
            system_text: None,
        });
        start = boundary;
    }
    rows.extend(project_items(&snapshot.items[start..]));
    rows
}

#[cfg(test)]
pub(crate) fn test_surface_cursor(next_seq: u64) -> SurfaceCursor {
    let mut thread_bytes = [1; 16];
    thread_bytes[6] = 0x71;
    thread_bytes[8] = 0x81;
    let mut incarnation_bytes = [2; 16];
    incarnation_bytes[6] = 0x72;
    incarnation_bytes[8] = 0x82;
    SurfaceCursor {
        thread_id: orca_runtime::surface::SurfaceThreadId::try_from_bytes(thread_bytes)
            .expect("test surface thread id"),
        incarnation: orca_runtime::surface::SurfaceIncarnation::try_from_bytes(incarnation_bytes)
            .expect("test surface incarnation"),
        next_seq: orca_runtime::surface::SequenceNumber::new(next_seq),
        source_revision: orca_runtime::surface::CursorSourceRevision::Recorded {
            durable_revision: orca_runtime::surface::DurableRevision::try_new(next_seq.max(1))
                .expect("test durable revision"),
        },
    }
}

pub(crate) fn history_messages_from_surface_items(
    items: &[SurfaceItem],
    tools: &[orca_runtime::surface::SurfaceToolView],
) -> Vec<crate::transcript_state::ChatMessage> {
    history_rows_from_surface_items(items, tools)
        .into_iter()
        .map(|(_, message)| message)
        .collect()
}

fn history_rows_from_surface_items<'a>(
    items: &'a [SurfaceItem],
    tools: &[orca_runtime::surface::SurfaceToolView],
) -> Vec<(&'a SurfaceItem, crate::transcript_state::ChatMessage)> {
    let mut messages = Vec::new();
    let mut index = 0;
    while index < items.len() {
        let Some(turn_id) = assistant_item_turn_id(&items[index]) else {
            if let Some(message) = history_message_from_surface_item(&items[index], tools) {
                messages.push((&items[index], message));
            }
            index += 1;
            continue;
        };
        let start = index;
        while index < items.len()
            && assistant_item_turn_id(&items[index]).is_some_and(|candidate| candidate == turn_id)
        {
            index += 1;
        }
        for assistant_items in assistant_responses(&items[start..index]) {
            let of_kind = |kind: fn(&SurfaceItem) -> bool| {
                assistant_items
                    .iter()
                    .filter(move |item| kind(item))
                    .collect::<Vec<_>>()
            };
            let reasoning = of_kind(|item| matches!(item, SurfaceItem::AssistantReasoning { .. }));
            let replies = of_kind(|item| matches!(item, SurfaceItem::AssistantMessage { .. }));
            let plans = of_kind(|item| matches!(item, SurfaceItem::AssistantPlan { .. }));
            // A plan that recorded where it sat in its reply goes back there;
            // otherwise it follows the message.
            let placed = match (replies.as_slice(), plans.as_slice()) {
                (
                    [SurfaceItem::AssistantMessage { text, .. }],
                    [
                        SurfaceItem::AssistantPlan {
                            message_offset: Some(offset),
                            ..
                        },
                    ],
                ) => usize::try_from(offset.get())
                    .ok()
                    .filter(|offset| text.as_str().is_char_boundary(*offset))
                    .map(|offset| text.as_str().split_at(offset)),
                _ => None,
            };
            // Each entry is an item to show, or with `Some`, part of a reply.
            let mut ordered: Vec<(&SurfaceItem, Option<&str>)> =
                reasoning.iter().map(|item| (*item, None)).collect();
            match placed {
                Some((before, after)) => ordered.extend([
                    (replies[0], Some(before)),
                    (plans[0], None),
                    (replies[0], Some(after)),
                ]),
                None => ordered.extend(replies.iter().chain(&plans).map(|item| (*item, None))),
            }
            for (item, part) in ordered {
                let message = match part {
                    Some(text) => (!text.trim().is_empty())
                        .then(|| crate::transcript_state::ChatMessage::Assistant(text.to_string())),
                    None => history_message_from_surface_item(item, tools),
                };
                if let Some(message) = message {
                    messages.push((item, message));
                }
            }
            for item in replies.into_iter().chain(plans) {
                if let SurfaceItem::AssistantMessage {
                    cut_short: Some(reason),
                    ..
                }
                | SurfaceItem::AssistantPlan {
                    cut_short: Some(reason),
                    ..
                } = item
                {
                    messages.push((
                        item,
                        crate::transcript_state::ChatMessage::AssistantCutShort(*reason),
                    ));
                }
            }
        }
    }
    messages
}

/// Splits one turn's consecutive assistant items into the responses that
/// made them. A response records its reply before its reasoning and its plan
/// and holds one reply at most, so a second reply starts the next response.
/// Two responses follow each other with nothing between them when the turn
/// went on after a reply: a background agent's result reached the model and
/// it answered again.
fn assistant_responses(items: &[SurfaceItem]) -> Vec<&[SurfaceItem]> {
    let mut responses = Vec::new();
    let mut start = 0;
    let mut has_reply = false;
    for (index, item) in items.iter().enumerate() {
        if matches!(item, SurfaceItem::AssistantMessage { .. }) {
            if has_reply {
                responses.push(&items[start..index]);
                start = index;
            }
            has_reply = true;
        }
    }
    responses.push(&items[start..]);
    responses
}

fn assistant_item_turn_id(item: &SurfaceItem) -> Option<&orca_runtime::surface::SurfaceTurnId> {
    match item {
        SurfaceItem::AssistantMessage { turn_id, .. }
        | SurfaceItem::AssistantReasoning { turn_id, .. }
        | SurfaceItem::AssistantPlan { turn_id, .. } => Some(turn_id),
        SurfaceItem::UserMessage { .. }
        | SurfaceItem::SystemMessage { .. }
        | SurfaceItem::ToolResultMessage { .. } => None,
    }
}

fn history_message_from_surface_item(
    item: &SurfaceItem,
    tools: &[orca_runtime::surface::SurfaceToolView],
) -> Option<crate::transcript_state::ChatMessage> {
    match item {
        SurfaceItem::UserMessage { input, .. } => match input {
            SurfaceUserInputState::Pending { presentation, .. }
            | SurfaceUserInputState::ResolutionFailed { presentation, .. } => {
                visible_input_text(presentation)
            }
            SurfaceUserInputState::Resolved { fact } => match fact {
                orca_runtime::surface::SurfaceResolvedInputFact::Replayable { input, .. } => {
                    Some(input.canonical_text.as_str().to_string())
                }
                orca_runtime::surface::SurfaceResolvedInputFact::NonReplayable {
                    presentation,
                    ..
                } => visible_input_text(presentation),
            },
        }
        .map(|text| {
            // Nobody typed the prompt of a turn the thread woke for: it is
            // shown as the note the turn was announced with while it ran.
            if let Some(wake) = orca_runtime::runtime_host::runtime_wake_for_prompt(&text) {
                crate::state_reducer::runtime_wake_message(wake)
            } else {
                crate::transcript_state::ChatMessage::User(text)
            }
        }),
        SurfaceItem::SystemMessage { content, .. }
            if content
                .as_str()
                .starts_with(orca_core::conversation::IMAGE_ANALYSIS_MESSAGE_PREFIX) =>
        {
            None
        }
        SurfaceItem::SystemMessage { content, .. } => {
            Some(crate::transcript_state::ChatMessage::System {
                text: content.as_str().to_string(),
                expanded: false,
            })
        }
        SurfaceItem::AssistantMessage { text, .. } => (!text.as_str().trim().is_empty())
            .then(|| crate::transcript_state::ChatMessage::Assistant(text.as_str().to_string())),
        SurfaceItem::AssistantReasoning {
            content, summary, ..
        } => {
            let text = if content.as_str().trim().is_empty() {
                summary.as_str()
            } else {
                content.as_str()
            };
            (!text.trim().is_empty()).then(|| crate::transcript_state::ChatMessage::Reasoning {
                text: text.to_string(),
                expanded: false,
            })
        }
        SurfaceItem::AssistantPlan { text, .. } => (!text.as_str().trim().is_empty())
            .then(|| crate::transcript_state::ChatMessage::ProposedPlan(text.as_str().to_string())),
        SurfaceItem::ToolResultMessage {
            tool_call_id,
            content,
            terminal,
            ..
        } => {
            let output = (!content.as_str().is_empty()).then(|| content.as_str().to_string());
            // The item holds only the result; the tool's name, target,
            // arguments and diff live on its tool view, which a resumed
            // thread still has.
            let tool = tools
                .iter()
                .find(|tool| &tool.request.tool_call_id == tool_call_id);
            let (diff, kind) = file_change_diff(
                tool.and_then(|tool| tool.result.as_ref())
                    .and_then(|result| result.file_change.as_ref()),
            );
            let status = tool_result_status(terminal.kind).to_string();
            let mut target = tool.and_then(|tool| tool_row_target(&tool.request));
            let mut output = output;
            // A script's row is arranged from its tool view: the script from
            // the request, its calls from what the runtime recorded with the
            // result, what went back from the result.
            if let Some(tool) =
                tool.filter(|tool| tool.request.name.as_str() == crate::script_run::SCRIPT_TOOL)
            {
                let text = if content.as_str().is_empty() {
                    tool.result
                        .as_ref()
                        .and_then(|result| result.error.as_ref())
                        .map_or_else(String::new, |error| error.as_str().to_string())
                } else {
                    content.as_str().to_string()
                };
                let run = crate::script_run::ScriptRun::saved(
                    crate::script_run::script_from_arguments(tool.request.raw_arguments.as_str()),
                    tool.streamed_output.as_str(),
                    crate::script_run::ScriptEnd::from_status(&status, text),
                );
                let body = run.body();
                output = (!body.is_empty()).then_some(body);
                target = run.summary().map(str::to_string);
            }
            Some(crate::transcript_state::ChatMessage::ToolCall {
                id: tool_call_id.as_str().to_string(),
                name: tool.map_or_else(
                    || format!("tool:{}", tool_call_id.as_str()),
                    |tool| tool.request.name.as_str().to_string(),
                ),
                target,
                status,
                output,
                diff,
                kind,
                expanded: false,
            })
        }
    }
}

fn visible_input_text(presentation: &SurfaceInputPresentation) -> Option<String> {
    match presentation {
        SurfaceInputPresentation::Visible { text } => Some(text.as_str().to_string()),
        SurfaceInputPresentation::Redacted => None,
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum SurfaceProjectionError {
    CursorGap {
        expected: SurfaceCursor,
        observed: SurfaceCursor,
    },
    UnknownAssistantStream {
        stream_id: SurfaceStreamId,
    },
    ReducerRejected {
        code: SurfaceReducerErrorCode,
    },
    MissingReducerSnapshot,
    InvalidDeliveryWatermark {
        stream_id: SurfaceStreamId,
        offset: ByteOffset,
    },
}

pub(crate) type TuiStreamDeliveryWatermark = BTreeMap<SurfaceStreamId, ByteOffset>;

impl SurfaceProjectionState {
    pub(crate) fn from_surface_snapshot(snapshot: &orca_runtime::surface::SurfaceSnapshot) -> Self {
        Self {
            cursor: snapshot.cursor.clone(),
            session_id: matches!(
                snapshot.thread.persistence,
                ThreadPersistence::RecordedCatalogued
            )
            .then(|| surface_thread_id_text(&snapshot.thread.thread_id)),
            title: snapshot.thread.title.as_str().to_string(),
            usage_revision: snapshot.usage.revision.get(),
            usage: core_usage_totals(&snapshot.usage.thread_total),
            context_revision: snapshot.context.revision.get(),
            context_used_tokens: usize::try_from(snapshot.context.used_tokens)
                .unwrap_or(usize::MAX),
            context_limit_tokens: usize::try_from(snapshot.context.limit_tokens)
                .unwrap_or(usize::MAX),
            workflow_tasks: workflow_task_summaries(snapshot),
            current_goal: snapshot.goal.as_ref().map(|goal| {
                thread_goal_from_surface(
                    goal,
                    snapshot.thread.created_at,
                    snapshot.thread.updated_at,
                )
            }),
            foreground_operation_id: snapshot
                .foreground_operation
                .as_ref()
                .map(|operation| operation.operation_id.clone()),
            recoverable_operation_id: snapshot
                .recoverable_user_operation()
                .map(|operation| operation.operation_id().clone()),
            goal_presentation: None,
            session_presentation: None,
            mcp_catalog: McpCatalogView::from_surface(&snapshot.mcp_catalog),
        }
    }

    pub(crate) fn with_local_mcp_configs(mut self, registry: &orca_mcp::McpRegistry) -> Self {
        self.mcp_catalog.attachment_configs = Some(crate::protocol::McpAttachmentConfigs(
            registry.server_configs(),
        ));
        self
    }

    pub(crate) fn with_goal_presentation(
        mut self,
        presentation: GoalProjectionPresentation,
    ) -> Self {
        self.goal_presentation = Some(presentation);
        self
    }

    pub(crate) fn with_session_presentation(
        mut self,
        presentation: SessionProjectionPresentation,
    ) -> Self {
        self.session_presentation = Some(presentation);
        self
    }
}

struct PendingTurnStart {
    task: Option<TuiTaskLifecycle>,
    started_at_ms: Option<u64>,
}

pub(crate) struct TuiSurfaceProjection {
    cursor: SurfaceCursor,
    assistant_streams: BTreeMap<SurfaceStreamId, SurfaceAssistantStream>,
    assistant_stream_order: Vec<SurfaceStreamId>,
    completed_items: Vec<SurfaceItem>,
    project_user_messages: bool,
    operation_turn_ids: BTreeMap<SurfaceOperationId, Vec<orca_runtime::surface::SurfaceTurnId>>,
    focused_operation: Option<SurfaceOperationId>,
    pending_turn_started: Option<PendingTurnStart>,
    goal: Option<SurfaceGoal>,
    reducer_state: Option<SurfaceReducerState>,
}

impl TuiSurfaceProjection {
    pub(crate) fn from_snapshot(cursor: SurfaceCursor, streams: &[SurfaceAssistantStream]) -> Self {
        Self {
            cursor,
            assistant_stream_order: streams
                .iter()
                .map(|stream| stream.stream_id.clone())
                .collect(),
            assistant_streams: streams
                .iter()
                .map(|stream| (stream.stream_id.clone(), stream.clone()))
                .collect(),
            completed_items: Vec::new(),
            project_user_messages: false,
            operation_turn_ids: BTreeMap::new(),
            focused_operation: None,
            pending_turn_started: None,
            goal: None,
            reducer_state: None,
        }
    }

    pub(crate) fn from_surface_snapshot(snapshot: &orca_runtime::surface::SurfaceSnapshot) -> Self {
        Self::from_surface_snapshot_with_clock(snapshot, None, false)
    }

    pub(crate) fn for_conversation(
        snapshot: &orca_runtime::surface::SurfaceSnapshot,
        started_at_ms: Option<u64>,
    ) -> Self {
        Self::from_surface_snapshot_with_clock(snapshot, started_at_ms, true)
    }

    pub(crate) fn for_child(
        snapshot: &orca_runtime::surface::SurfaceSnapshot,
        started_at_ms: Option<u64>,
    ) -> Self {
        let mut projection = Self::for_conversation(snapshot, started_at_ms);
        projection.project_user_messages = true;
        projection
    }

    fn from_surface_snapshot_with_clock(
        snapshot: &orca_runtime::surface::SurfaceSnapshot,
        started_at_ms: Option<u64>,
        include_unadmitted: bool,
    ) -> Self {
        let mut projection = Self::from_snapshot(
            snapshot.cursor.clone(),
            snapshot.assistant_streams.as_slice(),
        );
        projection.focused_operation = snapshot
            .foreground_operation
            .as_ref()
            .map(|operation| operation.operation_id.clone());
        projection.pending_turn_started = snapshot
            .foreground_operation
            .as_ref()
            .filter(|operation| operation.terminal.is_none())
            .and_then(|operation| {
                let task = operation
                    .agent_loop_turns
                    .last()
                    .map(|turn| TuiTaskLifecycle {
                        id: turn.task_id.as_str().to_string(),
                        kind: "agent".to_string(),
                        status: "running".to_string(),
                        turn: turn.ordinal,
                    });
                (include_unadmitted || task.is_some()).then_some(PendingTurnStart {
                    task,
                    started_at_ms,
                })
            });
        projection.goal = snapshot.goal.clone();
        projection.completed_items = snapshot.items.clone();
        projection.operation_turn_ids = snapshot
            .operation_history
            .iter()
            .map(|operation| {
                let mut turn_ids = operation
                    .generations
                    .iter()
                    .map(|generation| generation.logical_turn_id.clone())
                    .chain(
                        operation
                            .agent_loop_turns
                            .iter()
                            .map(|turn| turn.turn_id.clone()),
                    )
                    .collect::<Vec<_>>();
                if let Some(turn_id) = operation.initial_logical_turn_id.clone() {
                    turn_ids.push(turn_id);
                }
                turn_ids.sort();
                turn_ids.dedup();
                (operation.operation_id.clone(), turn_ids)
            })
            .collect();
        projection.reducer_state = Some(SurfaceReducerState::new(snapshot.clone()));
        projection
    }

    pub(crate) fn hydrate_open_streams(&mut self) -> Vec<TuiEvent> {
        self.hydrate_streams(TuiEvent::MessageDelta)
    }

    pub(crate) fn hydrate_conversation(&mut self) -> Vec<TuiEvent> {
        self.hydrate_streams(TuiEvent::OpenMessageRestored)
    }

    fn hydrate_streams(&mut self, message: fn(String) -> TuiEvent) -> Vec<TuiEvent> {
        let mut projected = Vec::new();
        if let Some(start) = self.pending_turn_started.take() {
            projected.push(TuiEvent::TurnStarted {
                turn: start.task.as_ref().map_or(0, |task| task.turn),
                task: start.task,
                started_at_ms: start.started_at_ms,
            });
        }
        projected.extend(
            self.assistant_stream_order
                .iter()
                .filter_map(|stream_id| self.assistant_streams.get(stream_id))
                .filter(|stream| {
                    stream.state == SurfaceAssistantStreamState::Open
                        && !stream.text.as_str().is_empty()
                })
                .map(|stream| match stream.channel {
                    AssistantChannel::Message => message(stream.text.as_str().to_string()),
                    AssistantChannel::Reasoning => {
                        TuiEvent::ReasoningDelta(stream.text.as_str().to_string())
                    }
                    AssistantChannel::Plan => {
                        TuiEvent::ProposedPlanDelta(stream.text.as_str().to_string())
                    }
                })
                .collect::<Vec<_>>(),
        );
        projected
    }

    pub(crate) fn delivery_watermark(
        &self,
        operation_id: &SurfaceOperationId,
    ) -> TuiStreamDeliveryWatermark {
        self.assistant_streams
            .values()
            .filter(|stream| {
                &stream.fence.operation_id == operation_id
                    && stream.state != SurfaceAssistantStreamState::Discarded
            })
            .map(|stream| (stream.stream_id.clone(), stream.next_offset))
            .collect()
    }

    /// The plan stream of `message`'s reply, and where the plan sat in the
    /// reply, when the plan's completed item recorded it. A response completes
    /// into its message, then any reasoning and plan, so the plan belongs to
    /// the message it follows before anything else does.
    fn plan_inside_reply<'a>(
        &self,
        message: &SurfaceAssistantStream,
        streams: &[&'a SurfaceAssistantStream],
    ) -> Option<(&'a SurfaceAssistantStream, usize)> {
        if message.channel != AssistantChannel::Message {
            return None;
        }
        let reply = self.completed_items.iter().position(|item| {
            matches!(
                item,
                SurfaceItem::AssistantMessage { id, text, .. }
                    if *id == message.item_id && *text == message.text
            )
        })?;
        let (plan_id, at) = self.completed_items[reply + 1..]
            .iter()
            .take_while(|item| {
                matches!(
                    item,
                    SurfaceItem::AssistantReasoning { .. } | SurfaceItem::AssistantPlan { .. }
                )
            })
            .find_map(|item| match item {
                SurfaceItem::AssistantPlan {
                    id,
                    message_offset: Some(at),
                    ..
                } => Some((id, *at)),
                _ => None,
            })?;
        let at = usize::try_from(at.get())
            .ok()
            .filter(|at| message.text.as_str().is_char_boundary(*at))?;
        let plan = streams.iter().copied().find(|stream| {
            stream.channel == AssistantChannel::Plan && stream.item_id == *plan_id
        })?;
        Some((plan, at))
    }

    pub(crate) fn hydrate_after_delivery_watermark(
        &self,
        operation_id: &SurfaceOperationId,
        watermark: &TuiStreamDeliveryWatermark,
    ) -> Result<Vec<TuiEvent>, SurfaceProjectionError> {
        let streams = self
            .assistant_stream_order
            .iter()
            .filter_map(|stream_id| self.assistant_streams.get(stream_id))
            .filter(|stream| {
                &stream.fence.operation_id == operation_id
                    && stream.state != SurfaceAssistantStreamState::Discarded
            })
            .collect::<Vec<_>>();
        // Where each stream's undelivered bytes start.
        let delivered = |stream: &SurfaceAssistantStream| {
            let offset = watermark
                .get(&stream.stream_id)
                .copied()
                .unwrap_or_else(|| ByteOffset::new(0));
            usize::try_from(offset.get())
                .ok()
                .filter(|offset| stream.text.as_str().is_char_boundary(*offset))
                .ok_or_else(|| SurfaceProjectionError::InvalidDeliveryWatermark {
                    stream_id: stream.stream_id.clone(),
                    offset,
                })
        };
        let mut projected = Vec::new();
        let mut placed_plans = Vec::new();
        for stream in &streams {
            if placed_plans.contains(&&stream.stream_id) {
                continue;
            }
            let from = delivered(stream)?;
            let text = stream.text.as_str();
            // A plan cut from the middle of a reply has a stream of its own,
            // so replaying stream by stream would show it after the whole
            // message. Its completed item says where it sat: split there.
            if let Some((plan, at)) = self.plan_inside_reply(stream, &streams) {
                let replay = [
                    TuiEvent::MessageDelta(text[from.min(at)..at].to_string()),
                    TuiEvent::ProposedPlanDelta(plan.text.as_str()[delivered(plan)?..].to_string()),
                    TuiEvent::MessageDelta(text[from.max(at)..].to_string()),
                ];
                projected.extend(replay.into_iter().filter(|event| {
                    !matches!(
                        event,
                        TuiEvent::MessageDelta(text) | TuiEvent::ProposedPlanDelta(text)
                            if text.is_empty()
                    )
                }));
                placed_plans.push(&plan.stream_id);
                continue;
            }
            let suffix = &text[from..];
            if suffix.is_empty() {
                continue;
            }
            projected.push(match stream.channel {
                AssistantChannel::Message => TuiEvent::MessageDelta(suffix.to_string()),
                AssistantChannel::Reasoning => TuiEvent::ReasoningDelta(suffix.to_string()),
                AssistantChannel::Plan => TuiEvent::ProposedPlanDelta(suffix.to_string()),
            });
        }
        let Some(turn_ids) = self.operation_turn_ids.get(operation_id) else {
            return Ok(projected);
        };
        let streamed_item_ids = self
            .assistant_streams
            .values()
            .filter(|stream| &stream.fence.operation_id == operation_id)
            .map(|stream| &stream.item_id)
            .collect::<Vec<_>>();
        projected.extend(self.completed_items.iter().filter_map(|item| match item {
            SurfaceItem::AssistantMessage {
                id, turn_id, text, ..
            } if turn_ids.contains(turn_id)
                && !streamed_item_ids.iter().any(|streamed| *streamed == id)
                && !text.as_str().is_empty() =>
            {
                Some(TuiEvent::MessageDelta(text.as_str().to_string()))
            }
            SurfaceItem::AssistantReasoning {
                id,
                turn_id,
                summary,
                content,
                ..
            } if turn_ids.contains(turn_id)
                && !streamed_item_ids.iter().any(|streamed| *streamed == id) =>
            {
                let text = if content.as_str().is_empty() {
                    summary.as_str()
                } else {
                    content.as_str()
                };
                (!text.is_empty()).then(|| TuiEvent::ReasoningDelta(text.to_string()))
            }
            SurfaceItem::AssistantPlan {
                id, turn_id, text, ..
            } if turn_ids.contains(turn_id)
                && !streamed_item_ids.iter().any(|streamed| *streamed == id)
                && !text.as_str().is_empty() =>
            {
                Some(TuiEvent::ProposedPlanDelta(text.as_str().to_string()))
            }
            _ => None,
        }));
        for turn_id in turn_ids {
            let discarded_item_ids = self
                .assistant_streams
                .values()
                .filter(|stream| {
                    &stream.fence.operation_id == operation_id
                        && &stream.turn_id == turn_id
                        && stream.state == SurfaceAssistantStreamState::Discarded
                })
                .map(|stream| &stream.item_id)
                .collect::<Vec<_>>();
            if discarded_item_ids.is_empty() {
                continue;
            }
            let message = self.completed_items.iter().find_map(|item| match item {
                SurfaceItem::AssistantMessage { id, text, .. }
                    if discarded_item_ids.iter().any(|discarded| *discarded == id) =>
                {
                    Some(text.as_str().to_string())
                }
                _ => None,
            });
            let reasoning = self.completed_items.iter().find_map(|item| match item {
                SurfaceItem::AssistantReasoning {
                    id,
                    summary,
                    content,
                    ..
                } if discarded_item_ids.iter().any(|discarded| *discarded == id) => Some(
                    if content.as_str().is_empty() {
                        summary.as_str()
                    } else {
                        content.as_str()
                    }
                    .to_string(),
                ),
                _ => None,
            });
            if message.is_some() || reasoning.is_some() {
                projected.push(TuiEvent::AssistantResponseCompleted(message, reasoning));
            }
            projected.extend(self.completed_items.iter().filter_map(|item| match item {
                SurfaceItem::AssistantPlan { id, text, .. }
                    if discarded_item_ids.iter().any(|discarded| *discarded == id)
                        && !text.as_str().is_empty() =>
                {
                    Some(TuiEvent::ProposedPlanDelta(text.as_str().to_string()))
                }
                _ => None,
            }));
        }
        Ok(projected)
    }

    #[allow(dead_code)]
    pub(crate) fn project_provider_retry(
        &self,
        operation_id: &SurfaceOperationId,
        retry: Option<orca_core::provider_types::ProviderRetry>,
    ) -> Option<TuiEvent> {
        (self.focused_operation.as_ref() == Some(operation_id))
            .then_some(TuiEvent::ProviderRetry(retry))
    }

    pub(crate) fn focus_operation(&mut self, operation_id: SurfaceOperationId) {
        self.focused_operation = Some(operation_id);
    }

    pub(crate) fn cursor(&self) -> &SurfaceCursor {
        &self.cursor
    }

    pub(crate) fn reduce_typed_batch(
        &mut self,
        batch: &SurfaceCommitBatch,
    ) -> Result<Vec<TuiEvent>, SurfaceProjectionError> {
        if batch.cursor_before != self.cursor {
            return Err(SurfaceProjectionError::CursorGap {
                expected: self.cursor.clone(),
                observed: batch.cursor_before.clone(),
            });
        }
        let next_reducer_state = match self.reducer_state.as_ref() {
            Some(state) => {
                match orca_runtime::surface::reduce_batch(SurfaceReduceMode::Live, state, batch) {
                    SurfaceReduceResult::Applied { state } => Some(state),
                    SurfaceReduceResult::AlreadyApplied { .. } => Some(state.clone()),
                    SurfaceReduceResult::Rejected { error } => {
                        return Err(SurfaceProjectionError::ReducerRejected { code: error.code });
                    }
                }
            }
            None => None,
        };

        let mut assistant_streams = self.assistant_streams.clone();
        let mut assistant_stream_order = self.assistant_stream_order.clone();
        let mut focused_operation = self.focused_operation.clone();
        let mut goal = self.goal.clone();
        let mut projected = Vec::new();
        for envelope in batch.events.as_slice() {
            match &envelope.event {
                SurfaceEvent::Assistant(AssistantPatch::StreamOpened { stream }) => {
                    if !assistant_streams.contains_key(&stream.stream_id) {
                        assistant_stream_order.push(stream.stream_id.clone());
                    }
                    assistant_streams
                        .entry(stream.stream_id.clone())
                        .and_modify(|current| *current = stream.clone())
                        .or_insert_with(|| stream.clone());
                }
                SurfaceEvent::Assistant(AssistantPatch::Delta {
                    stream_id,
                    offset,
                    text,
                }) => {
                    let stream = assistant_streams.get_mut(stream_id).ok_or_else(|| {
                        SurfaceProjectionError::UnknownAssistantStream {
                            stream_id: stream_id.clone(),
                        }
                    })?;
                    if stream.state != SurfaceAssistantStreamState::Open
                        || stream.next_offset != *offset
                    {
                        return Err(SurfaceProjectionError::UnknownAssistantStream {
                            stream_id: stream_id.clone(),
                        });
                    }
                    stream.text = orca_runtime::surface::DisplayText::new(format!(
                        "{}{}",
                        stream.text.as_str(),
                        text.as_str()
                    ));
                    stream.next_offset = orca_runtime::surface::ByteOffset::new(
                        offset.get().saturating_add(text.as_str().len() as u64),
                    );
                    projected.push(assistant_delta(stream.channel, text.as_str()));
                }
                SurfaceEvent::Assistant(AssistantPatch::StreamDiscarded { stream_id, .. }) => {
                    if let Some(stream) = assistant_streams.get_mut(stream_id) {
                        if stream.state == SurfaceAssistantStreamState::Open {
                            projected.push(TuiEvent::AssistantAttemptDiscarded);
                        }
                        stream.state = SurfaceAssistantStreamState::Discarded;
                    }
                }
                SurfaceEvent::Assistant(
                    AssistantPatch::ResponseCompleted { response }
                    | AssistantPatch::ResponseKept { response, .. },
                ) => {
                    let discarded_attempt = projected
                        .iter()
                        .any(|event| matches!(event, TuiEvent::AssistantAttemptDiscarded));
                    let response_matches_streams =
                        response_matches_streamed_items(response, assistant_streams.values());
                    for stream in assistant_streams.values_mut().filter(|stream| {
                        stream.turn_id == response.turn_id
                            && stream.state == SurfaceAssistantStreamState::Open
                    }) {
                        stream.state = SurfaceAssistantStreamState::Completed;
                    }
                    if discarded_attempt || !response_matches_streams {
                        projected.push(response_completed_event(response));
                        // The completed response replaces the streamed one,
                        // plan included.
                        if let Some(plan) = response
                            .plan_item
                            .as_ref()
                            .filter(|plan| !plan.text.as_str().is_empty())
                        {
                            projected
                                .push(TuiEvent::ProposedPlanDelta(plan.text.as_str().to_string()));
                        }
                    }
                    if let SurfaceEvent::Assistant(AssistantPatch::ResponseKept {
                        reason, ..
                    }) = &envelope.event
                    {
                        projected.push(TuiEvent::AssistantReplyKept(*reason));
                    } else if response.message_item.is_some()
                        || response.reasoning_item.is_some()
                        || response.plan_item.is_some()
                    {
                        projected.push(TuiEvent::AssistantStreamClosed);
                    }
                }
                SurfaceEvent::Tool(ToolPatch::Requested { request }) => {
                    projected.push(TuiEvent::ToolRequested {
                        id: request.tool_call_id.as_str().to_string(),
                        name: request.name.as_str().to_string(),
                        target: tool_row_target(request),
                    });
                    if request.name.as_str() == crate::script_run::SCRIPT_TOOL
                        && let Some(script) =
                            crate::script_run::script_from_arguments(request.raw_arguments.as_str())
                    {
                        projected.push(TuiEvent::ToolScript {
                            id: request.tool_call_id.as_str().to_string(),
                            script,
                        });
                    }
                }
                SurfaceEvent::Tool(ToolPatch::ArgumentsProgress {
                    tool_call_id,
                    arguments_bytes,
                }) => projected.push(TuiEvent::ToolCallProgress {
                    id: tool_call_id.as_str().to_string(),
                    name: None,
                    arguments_bytes: usize::try_from(arguments_bytes.get()).unwrap_or(usize::MAX),
                }),
                SurfaceEvent::Tool(ToolPatch::OutputDelta {
                    tool_call_id,
                    offset,
                    chunk,
                }) => projected.push(TuiEvent::ToolOutputAt {
                    id: tool_call_id.as_str().to_string(),
                    offset: usize::try_from(offset.get()).unwrap_or(usize::MAX),
                    chunk: chunk.as_str().to_string(),
                }),
                SurfaceEvent::Tool(ToolPatch::Completed { result }) => {
                    let (diff, kind) = file_change_diff(result.file_change.as_ref());
                    projected.push(TuiEvent::ToolCompleted {
                        id: result.tool_call_id.as_str().to_string(),
                        name: result.name.as_str().to_string(),
                        status: tool_result_status(result.terminal.kind).to_string(),
                        output: result
                            .output
                            .as_ref()
                            .or(result.error.as_ref())
                            .map(|text| text.as_str().to_string())
                            .unwrap_or_default(),
                        diff,
                        kind,
                    });
                }
                SurfaceEvent::Item(ItemPatch::Added {
                    item: item @ SurfaceItem::UserMessage { .. },
                }) if self.project_user_messages => {
                    if let Some(message) = history_message_from_surface_item(item, &[]) {
                        projected.push(TuiEvent::CommittedChildUserMessage(message));
                    }
                }
                SurfaceEvent::Plan(plan) => projected.push(TuiEvent::PlanUpdated {
                    explanation: plan
                        .explanation
                        .as_ref()
                        .map(|value| value.as_str().to_string()),
                    plan: plan
                        .items
                        .iter()
                        .map(|item| PlanItem {
                            step: item.step.as_str().to_string(),
                            status: match item.status {
                                orca_runtime::surface::SurfacePlanStatus::Pending => {
                                    PlanStatus::Pending
                                }
                                orca_runtime::surface::SurfacePlanStatus::InProgress => {
                                    PlanStatus::InProgress
                                }
                                orca_runtime::surface::SurfacePlanStatus::Completed => {
                                    PlanStatus::Completed
                                }
                            },
                        })
                        .collect(),
                }),
                SurfaceEvent::Usage(_) => {}
                SurfaceEvent::Context(context) => match &context.compaction {
                    orca_runtime::surface::CompactionState::Running { .. } => {
                        projected.push(TuiEvent::CompactionStarted);
                    }
                    orca_runtime::surface::CompactionState::Completed {
                        reason,
                        strategy,
                        before_messages,
                        after_messages,
                        collapsed_messages,
                        status_text,
                        ..
                    } => {
                        projected.push(TuiEvent::Compacted {
                            before_messages: usize::try_from(*before_messages)
                                .unwrap_or(usize::MAX),
                            after_messages: usize::try_from(*after_messages).unwrap_or(usize::MAX),
                            reason: match reason {
                                orca_runtime::surface::CompactionReason::Manual => {
                                    "manual".to_string()
                                }
                                orca_runtime::surface::CompactionReason::Automatic => {
                                    "automatic".to_string()
                                }
                            },
                            strategy: strategy.as_str().to_string(),
                            collapsed_messages: usize::try_from(*collapsed_messages)
                                .unwrap_or(usize::MAX),
                            status_text: status_text.as_str().to_string(),
                        });
                    }
                    orca_runtime::surface::CompactionState::Idle => {}
                },
                SurfaceEvent::Operation(OperationPatch::AgentLoopTurnStarted { turn })
                    if focused_operation.as_ref() == Some(&turn.fence.operation_id) =>
                {
                    projected.push(TuiEvent::TurnStarted {
                        started_at_ms: None,
                        turn: turn.ordinal,
                        task: Some(TuiTaskLifecycle {
                            id: turn.task_id.as_str().to_string(),
                            kind: "agent".to_string(),
                            status: "running".to_string(),
                            turn: turn.ordinal,
                        }),
                    });
                }
                SurfaceEvent::Operation(OperationPatch::Terminal { record })
                    if focused_operation.as_ref() == Some(&record.operation_id) =>
                {
                    if operation_terminal_status(&record.terminal).is_some() {
                        projected.push(operation_usage_event(&record.usage));
                    }
                    projected.extend(operation_terminal_events(&record.terminal));
                    focused_operation = None;
                }
                SurfaceEvent::Goal(goal_patch) => {
                    let previous_state = goal.as_ref().map(|goal| goal.state.clone());
                    match &goal_patch.patch {
                        orca_runtime::surface::GoalPatch::Created { goal: created }
                        | orca_runtime::surface::GoalPatch::Edited { goal: created, .. } => {
                            goal = Some(created.clone());
                        }
                        orca_runtime::surface::GoalPatch::Removed { .. } => {
                            goal = None;
                            continue;
                        }
                        patch => {
                            let Some(current) = goal.as_mut() else {
                                continue;
                            };
                            current.goal_revision = goal_patch.receipt.goal_revision;
                            current.objective_revision = goal_patch.receipt.objective_revision;
                            current.catalog_revision = goal_patch.receipt.catalog_revision;
                            current.goal_owner_epoch = goal_patch.receipt.goal_owner_epoch;
                            match &goal_patch.receipt.row_state {
                                SurfaceGoalReceiptState::Present { state, current_run } => {
                                    current.state = state.clone();
                                    current.current_run = current_run.clone();
                                }
                                SurfaceGoalReceiptState::Removed { .. } => {
                                    goal = None;
                                    continue;
                                }
                            }
                            match patch {
                                orca_runtime::surface::GoalPatch::OuterTurnFinished {
                                    usage,
                                    ..
                                }
                                | orca_runtime::surface::GoalPatch::Completed { usage, .. } => {
                                    current.usage = usage.clone()
                                }
                                orca_runtime::surface::GoalPatch::Transitioned {
                                    transition,
                                    ..
                                } => current.last_transition = Some(transition.clone()),
                                _ => {}
                            }
                        }
                    }
                    if let Some(current) = goal.as_ref() {
                        if !matches!(
                            previous_state,
                            Some(SurfaceGoalState::Paused {
                                reason: SurfaceGoalPauseReason::NoProgress,
                                ..
                            })
                        ) && matches!(
                            current.state,
                            SurfaceGoalState::Paused {
                                reason: SurfaceGoalPauseReason::NoProgress,
                                ..
                            }
                        ) {
                            projected.push(TuiEvent::Notice(
                                "Goal paused because the last turns made no measurable progress. Use /goal resume to continue."
                                    .to_string(),
                            ));
                        }
                    }
                }
                _ => {}
            }
        }
        self.assistant_streams = assistant_streams;
        self.assistant_stream_order = assistant_stream_order;
        self.focused_operation = focused_operation;
        self.goal = goal;
        self.reducer_state = next_reducer_state;
        self.cursor = batch.cursor_after.clone();
        Ok(projected)
    }

    /// Projects one committed batch and appends the canonical reducer snapshot
    /// used to reconcile TUI-owned derived state at the batch boundary.
    pub(crate) fn project_typed_batch(
        &mut self,
        batch: &SurfaceCommitBatch,
    ) -> Result<Vec<TuiEvent>, SurfaceProjectionError> {
        if self.reducer_state.is_none() {
            return Err(SurfaceProjectionError::MissingReducerSnapshot);
        }
        let has_goal_patch = batch
            .events
            .as_slice()
            .iter()
            .any(|event| matches!(&event.event, SurfaceEvent::Goal(_)));
        let needs_projection_snapshot = batch.events.as_slice().iter().any(|event| {
            matches!(
                &event.event,
                SurfaceEvent::Operation(_)
                    | SurfaceEvent::Usage(_)
                    | SurfaceEvent::Context(_)
                    | SurfaceEvent::Task(_)
                    | SurfaceEvent::Workflow(_)
                    | SurfaceEvent::Subagent(_)
                    | SurfaceEvent::Goal(_)
                    | SurfaceEvent::Session(_)
            )
        });
        let mut projected = self.reduce_typed_batch(batch)?;
        if !needs_projection_snapshot {
            return Ok(projected);
        }
        let Some(mut state) = self
            .reducer_state
            .as_ref()
            .map(|state| SurfaceProjectionState::from_surface_snapshot(state.snapshot()))
        else {
            return Err(SurfaceProjectionError::MissingReducerSnapshot);
        };
        if has_goal_patch {
            let presentation = if state.current_goal.is_some() {
                GoalProjectionPresentation::Updated
            } else {
                GoalProjectionPresentation::Cleared
            };
            state = state.with_goal_presentation(presentation);
        }
        projected.push(TuiEvent::SurfaceProjectionSynced(Box::new(state)));
        Ok(projected)
    }

    pub(crate) fn terminal_workflow_notification(
        &self,
        workflow_run_id: &orca_runtime::surface::SurfaceWorkflowRunId,
    ) -> Option<TuiEvent> {
        let workflow = self
            .reducer_state
            .as_ref()?
            .snapshot()
            .workflows
            .iter()
            .find(|workflow| &workflow.workflow_run_id == workflow_run_id)?;
        workflow_terminal_notification(workflow)
    }

    pub(crate) fn active_generation_fence(
        &self,
        operation_id: &SurfaceOperationId,
    ) -> Option<SurfaceOperationFence> {
        let snapshot = self.reducer_state.as_ref()?.snapshot();
        snapshot
            .foreground_operation
            .as_ref()
            .filter(|operation| &operation.operation_id == operation_id)
            .and_then(|operation| operation.generations.last())
            .map(|generation| generation.fence.clone())
            .or_else(|| {
                snapshot
                    .background_operations
                    .iter()
                    .find(|operation| &operation.operation_id == operation_id)
                    .map(|operation| operation.fence.operation_fence.clone())
            })
    }

    pub(crate) fn operation_is_runtime_backgrounded(
        &self,
        operation_id: &SurfaceOperationId,
    ) -> bool {
        self.reducer_state.as_ref().is_some_and(|state| {
            state
                .snapshot()
                .background_operations
                .iter()
                .any(|operation| &operation.operation_id == operation_id)
        })
    }

    pub(crate) fn terminal_status_for_operation(
        &self,
        operation_id: &SurfaceOperationId,
    ) -> Option<&'static str> {
        let snapshot = self.reducer_state.as_ref()?.snapshot();
        snapshot
            .foreground_operation
            .iter()
            .chain(snapshot.queued_operations.iter())
            .chain(snapshot.operation_history.iter())
            .find(|operation| &operation.operation_id == operation_id)
            .and_then(|operation| operation.terminal.as_ref())
            .and_then(|record| operation_terminal_status(&record.terminal))
    }

    pub(crate) fn terminal_diagnostic_for_operation(
        &self,
        operation_id: &SurfaceOperationId,
    ) -> Option<crate::diagnostics::TuiDiagnostic> {
        let snapshot = self.reducer_state.as_ref()?.snapshot();
        snapshot
            .foreground_operation
            .iter()
            .chain(snapshot.queued_operations.iter())
            .chain(snapshot.operation_history.iter())
            .find(|operation| &operation.operation_id == operation_id)
            .and_then(|operation| operation.terminal.as_ref())
            .and_then(|record| {
                crate::diagnostics::TuiDiagnostic::from_surface_terminal(&record.terminal)
            })
    }

    pub(crate) fn background_task_summary_for_operation(
        &self,
        operation_id: &SurfaceOperationId,
    ) -> Option<BackgroundTaskSummary> {
        background_task_summary_for_operation(self.reducer_state.as_ref()?.snapshot(), operation_id)
    }
}

pub(crate) fn task_name<'a>(
    snapshot: &'a orca_runtime::surface::SurfaceSnapshot,
    task: &orca_runtime::surface::SurfaceTask,
) -> Option<&'a str> {
    let run_id = task.workflow_run_id.as_ref()?;
    snapshot
        .workflows
        .iter()
        .find(|run| &run.workflow_run_id == run_id)
        .map(|run| run.name.as_str())
}

pub(crate) fn scheduled_run_label(run: &orca_runtime::schedules::LiveRun) -> String {
    format!("{} · scheduled", run.task_name)
}

pub(crate) fn scheduled_run_summary(
    run: &orca_runtime::schedules::LiveRun,
) -> BackgroundTaskSummary {
    BackgroundTaskSummary {
        id: run.agent_task_id.clone(),
        parent_task_id: None,
        task_type: TaskType::Subagent,
        status: TaskStatus::Running,
        is_backgrounded: false,
        lifetime: TaskLifetime::Task,
        description: scheduled_run_label(run),
        created_at_ms: run.started_at_ms,
        sequence: 0,
        started_at_ms: Some(run.started_at_ms),
        completed_at_ms: None,
        command: None,
        agent_type: None,
        server: None,
        tool: None,
        pending_tool_call: None,
        name: None,
        workflow_run_id: None,
        phase_count: None,
        workflow_progress: None,
        workflow_phases: Vec::new(),
        workflow_agents: Vec::new(),
        workflow_script_path: None,
        workflow_launch_input: None,
        workflow_final_summary: None,
        workflow_failure_count: 0,
        usage: None,
        subagent_current_activity: None,
        subagent_activity_history: Vec::new(),
        subagent_child_thread_id: run.thread_id.clone(),
        subagent_batch_id: None,
        subagent_batch_size: None,
        subagent_turn: None,
        last_activity_at_ms: None,
        continuation: None,
        result: None,
        error: None,
        retry_count: 0,
        output_truncated: false,
        publication_revision: Some(0),
    }
}

pub(crate) fn workflow_task_summaries(
    snapshot: &orca_runtime::surface::SurfaceSnapshot,
) -> Vec<BackgroundTaskSummary> {
    snapshot
        .tasks
        .iter()
        .map(|task| {
            let subagent = snapshot
                .subagents
                .iter()
                .find(|subagent| subagent.task_id == task.task_id);
            let workflow = task.workflow_run_id.as_ref().and_then(|run_id| {
                snapshot
                    .workflows
                    .iter()
                    .find(|workflow| &workflow.workflow_run_id == run_id)
            });
            let pending_tool_call = pending_tool_call_for_task(snapshot, task);
            BackgroundTaskSummary {
                id: task.task_id.as_str().to_string(),
                parent_task_id: task
                    .parent_task_id
                    .as_ref()
                    .map(|parent| parent.as_str().to_string()),
                task_type: task_type(task.task_type),
                status: task_status(task.status),
                is_backgrounded: task.backgrounded,
                lifetime: TaskLifetime::Task,
                description: task.description.as_str().to_string(),
                created_at_ms: task.created_at.get(),
                sequence: 0,
                started_at_ms: task.started_at.map(UnixMillis::get),
                completed_at_ms: task.completed_at.map(UnixMillis::get),
                command: None,
                agent_type: None,
                server: None,
                tool: pending_tool_call
                    .as_ref()
                    .map(|tool| tool.name.clone())
                    .or_else(|| workflow.map(|_| "workflow".to_string())),
                pending_tool_call,
                name: workflow.map(|workflow| workflow.name.as_str().to_string()),
                workflow_run_id: task
                    .workflow_run_id
                    .as_ref()
                    .map(|run_id| run_id.as_str().to_string()),
                phase_count: workflow.map(|workflow| workflow.phases.len()),
                workflow_progress: workflow.map(workflow_progress),
                workflow_phases: workflow
                    .map(|workflow| {
                        workflow
                            .phases
                            .iter()
                            .map(|phase| WorkflowPhaseTaskSummary {
                                name: phase.name.as_str().to_string(),
                                status: workflow_status(phase.status),
                                agent_count: phase.agent_count,
                                error: phase.error.as_ref().map(|error| error.as_str().to_string()),
                                fallback: None,
                            })
                            .collect()
                    })
                    .unwrap_or_default(),
                workflow_agents: workflow
                    .map(|workflow| {
                        workflow
                            .agents
                            .iter()
                            .map(|agent| WorkflowAgentTaskSummary {
                                call_id: agent.agent_id.as_str().to_string(),
                                call_path: agent.agent_id.as_str().to_string(),
                                team: None,
                                status: workflow_agent_status(agent.status),
                                attempt: agent.attempt,
                                max_attempts: agent.attempt.max(1),
                                previous_errors: Vec::new(),
                                error: agent.error.as_ref().map(|error| error.as_str().to_string()),
                                transcript_path: None,
                                started_at_ms: None,
                                completed_at_ms: None,
                                usage: agent.usage.as_ref().map(core_usage_totals),
                                continuation: None,
                            })
                            .collect()
                    })
                    .unwrap_or_default(),
                workflow_script_path: None,
                workflow_launch_input: None,
                workflow_final_summary: workflow.and_then(|workflow| {
                    workflow
                        .result
                        .as_ref()
                        .map(|result| result.content.as_str().to_string())
                }),
                workflow_failure_count: workflow
                    .map(|workflow| {
                        workflow
                            .agents
                            .iter()
                            .filter(|agent| agent.status == SurfaceWorkflowAgentStatus::Failed)
                            .count() as u32
                    })
                    .unwrap_or_default(),
                usage: task.usage.as_ref().map(core_usage_totals),
                subagent_current_activity: subagent
                    .and_then(|subagent| subagent.activity.as_ref())
                    .map(|activity| activity.as_str().to_string()),
                subagent_activity_history: subagent
                    .map(|subagent| subagent.subagent_activity_history.clone())
                    .unwrap_or_default(),
                subagent_child_thread_id: subagent.and_then(|subagent| {
                    subagent
                        .child_thread_id
                        .as_ref()
                        .map(|thread_id| uuid::Uuid::from_bytes(*thread_id.as_bytes()).to_string())
                }),
                subagent_batch_id: subagent
                    .map(|subagent| crate::subagent_lines::batch_identity(task, subagent)),
                subagent_batch_size: subagent.map(|subagent| subagent.batch_size),
                subagent_turn: subagent.and_then(|subagent| subagent.turn),
                last_activity_at_ms: subagent
                    .map(|subagent| subagent.source.occurred_at.get())
                    .or_else(|| task.completed_at.or(task.started_at).map(UnixMillis::get)),
                continuation: subagent.and_then(|subagent| {
                    subagent.continuation.as_ref().map(|continuation| {
                        orca_core::task_types::TaskContinuationSummary {
                            continuation_id: continuation.continuation_id.as_str().to_string(),
                            attempt_id: continuation.attempt_id.as_str().to_string(),
                            checkpoint_id: continuation
                                .checkpoint_id
                                .as_ref()
                                .map(|checkpoint_id| checkpoint_id.as_str().to_string()),
                            revision: continuation.revision,
                            resumable: continuation.resumable,
                            indeterminate: continuation.indeterminate,
                        }
                    })
                }),
                result: task.result.as_ref().map(|value| value.as_str().to_string()),
                error: task.error.as_ref().map(|value| value.as_str().to_string()),
                retry_count: task.retry_count,
                output_truncated: task.output_truncated,
                publication_revision: Some(task.revision.get()),
            }
        })
        .collect()
}

pub(crate) fn background_task_summary_for_operation(
    snapshot: &orca_runtime::surface::SurfaceSnapshot,
    operation_id: &SurfaceOperationId,
) -> Option<BackgroundTaskSummary> {
    let task_id = snapshot
        .tasks
        .iter()
        .find(|task| {
            task.task_type == orca_runtime::surface::SurfaceTaskType::MainSession
                && task.parent_operation.as_ref() == Some(operation_id)
        })?
        .task_id
        .as_str();
    workflow_task_summaries(snapshot)
        .into_iter()
        .find(|task| task.id == task_id)
}

fn workflow_progress(workflow: &SurfaceWorkflow) -> WorkflowTaskProgress {
    WorkflowTaskProgress {
        total_agents: workflow.agents.len() as u32,
        running_agents: workflow
            .agents
            .iter()
            .filter(|agent| agent.status == SurfaceWorkflowAgentStatus::Running)
            .count() as u32,
        completed_agents: workflow
            .agents
            .iter()
            .filter(|agent| {
                matches!(
                    agent.status,
                    SurfaceWorkflowAgentStatus::Completed | SurfaceWorkflowAgentStatus::Cached
                )
            })
            .count() as u32,
        failed_agents: workflow
            .agents
            .iter()
            .filter(|agent| agent.status == SurfaceWorkflowAgentStatus::Failed)
            .count() as u32,
        completed_phases: workflow
            .phases
            .iter()
            .filter(|phase| phase.status == SurfaceWorkflowStatus::Completed)
            .count(),
        running_phases: workflow
            .phases
            .iter()
            .filter(|phase| phase.status == SurfaceWorkflowStatus::Running)
            .count(),
        failed_phases: workflow
            .phases
            .iter()
            .filter(|phase| phase.status == SurfaceWorkflowStatus::Failed)
            .count(),
    }
}

fn workflow_terminal_notification(workflow: &SurfaceWorkflow) -> Option<TuiEvent> {
    let status = match workflow.status {
        SurfaceWorkflowStatus::Completed => "completed",
        SurfaceWorkflowStatus::Failed => "failed",
        SurfaceWorkflowStatus::Stopped => "stopped",
        SurfaceWorkflowStatus::Cancelled => "cancelled",
        _ => return None,
    };
    let summary = workflow
        .result
        .as_ref()
        .map(|result| result.content.as_str())
        .or_else(|| workflow.error.as_ref().map(|error| error.as_str()))
        .unwrap_or(status);
    let tool_use_id = workflow
        .result
        .as_ref()
        .and_then(|result| result.tool_use_id.as_ref())
        .map(|tool_use_id| tool_use_id.as_str())
        .unwrap_or("");
    let id = format!(
        "{}:{}:{}",
        workflow.workflow_run_id.as_str(),
        workflow.task_id.as_str(),
        tool_use_id
    );
    let prompt = format!(
        "<task-notification>\n<task-id>{}</task-id>\n<tool-use-id>{}</tool-use-id>\n<run-id>{}</run-id>\n<status>{}</status>\n<summary>{}</summary>\n</task-notification>\n\nA background workflow finished. Use this result to continue the current task.",
        xml_escape(workflow.task_id.as_str()),
        xml_escape(tool_use_id),
        xml_escape(workflow.workflow_run_id.as_str()),
        status,
        xml_escape(summary),
    );
    Some(TuiEvent::WorkflowNotification {
        id,
        prompt,
        status: status.to_string(),
        summary: format!("{}: {summary}", workflow.name.as_str()),
    })
}

fn xml_escape(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

fn task_type(task_type: orca_runtime::surface::SurfaceTaskType) -> TaskType {
    match task_type {
        orca_runtime::surface::SurfaceTaskType::MainSession => TaskType::MainSession,
        orca_runtime::surface::SurfaceTaskType::Workflow => TaskType::Workflow,
        orca_runtime::surface::SurfaceTaskType::Subagent => TaskType::Subagent,
        orca_runtime::surface::SurfaceTaskType::Shell => TaskType::Shell,
        orca_runtime::surface::SurfaceTaskType::Monitor => TaskType::Monitor,
    }
}

pub(crate) fn task_status(status: SurfaceTaskStatus) -> TaskStatus {
    match status {
        SurfaceTaskStatus::Queued => TaskStatus::Queued,
        SurfaceTaskStatus::Running => TaskStatus::Running,
        SurfaceTaskStatus::Paused => TaskStatus::Paused,
        SurfaceTaskStatus::Stopping => TaskStatus::Stopping,
        SurfaceTaskStatus::Stopped => TaskStatus::Stopped,
        SurfaceTaskStatus::Completed => TaskStatus::Completed,
        SurfaceTaskStatus::Failed => TaskStatus::Failed,
        SurfaceTaskStatus::Blocked => TaskStatus::Blocked,
        SurfaceTaskStatus::ApprovalRequired => TaskStatus::ApprovalRequired,
        SurfaceTaskStatus::Cancelled => TaskStatus::Cancelled,
    }
}

fn tool_action(action: orca_runtime::surface::SurfaceToolAction) -> ActionKind {
    match action {
        orca_runtime::surface::SurfaceToolAction::Read => ActionKind::Read,
        orca_runtime::surface::SurfaceToolAction::Write => ActionKind::Write,
        orca_runtime::surface::SurfaceToolAction::Network => ActionKind::Network,
        orca_runtime::surface::SurfaceToolAction::Agent => ActionKind::Agent,
        orca_runtime::surface::SurfaceToolAction::Shell => ActionKind::Shell,
        orca_runtime::surface::SurfaceToolAction::Computer => ActionKind::Computer,
    }
}

fn pending_tool_call_for_task(
    snapshot: &orca_runtime::surface::SurfaceSnapshot,
    task: &orca_runtime::surface::SurfaceTask,
) -> Option<PendingToolCallSummary> {
    if let Some(tool) = task
        .pending_interaction_id
        .as_ref()
        .and_then(|interaction_id| {
            snapshot
                .interactions
                .iter()
                .find(|interaction| &interaction.interaction_id == interaction_id)
                .and_then(|interaction| match &interaction.request {
                    orca_runtime::surface::SurfaceInteractionRequest::BackgroundApproval {
                        tool,
                        ..
                    } => Some(tool),
                    _ => None,
                })
        })
    {
        return Some(pending_tool_call(tool));
    }
    if task.status != SurfaceTaskStatus::ApprovalRequired {
        return None;
    }
    let operation = task.parent_operation.as_ref().and_then(|operation_id| {
        snapshot
            .operation_history
            .iter()
            .chain(snapshot.foreground_operation.iter())
            .chain(snapshot.queued_operations.iter())
            .find(|operation| &operation.operation_id == operation_id)
    })?;
    snapshot
        .tools
        .iter()
        .find(|tool| {
            tool.result.is_none()
                && operation
                    .agent_loop_turns
                    .iter()
                    .any(|turn| turn.turn_id == tool.request.turn_id)
        })
        .map(|tool| pending_tool_call(&tool.request))
}

fn pending_tool_call(tool: &orca_runtime::surface::SurfaceToolRequest) -> PendingToolCallSummary {
    PendingToolCallSummary {
        id: tool.tool_call_id.as_str().to_string(),
        name: tool.name.as_str().to_string(),
        action: tool_action(tool.action),
        target: tool
            .target
            .as_ref()
            .map(|target| target.as_str().to_string()),
        arguments: tool.raw_arguments.as_str().to_string(),
    }
}

fn workflow_status(status: SurfaceWorkflowStatus) -> WorkflowRunStatus {
    match status {
        SurfaceWorkflowStatus::Queued => WorkflowRunStatus::Queued,
        SurfaceWorkflowStatus::Running => WorkflowRunStatus::Running,
        SurfaceWorkflowStatus::Paused => WorkflowRunStatus::Paused,
        SurfaceWorkflowStatus::Stopping => WorkflowRunStatus::Stopping,
        SurfaceWorkflowStatus::Stopped => WorkflowRunStatus::Stopped,
        SurfaceWorkflowStatus::Completed => WorkflowRunStatus::Completed,
        SurfaceWorkflowStatus::Failed => WorkflowRunStatus::Failed,
        SurfaceWorkflowStatus::Cancelled => WorkflowRunStatus::Cancelled,
        SurfaceWorkflowStatus::AsyncLaunched => WorkflowRunStatus::AsyncLaunched,
    }
}

fn workflow_agent_status(status: SurfaceWorkflowAgentStatus) -> WorkflowAgentStatus {
    match status {
        SurfaceWorkflowAgentStatus::Pending => WorkflowAgentStatus::Pending,
        SurfaceWorkflowAgentStatus::Running => WorkflowAgentStatus::Running,
        SurfaceWorkflowAgentStatus::Cached => WorkflowAgentStatus::Cached,
        SurfaceWorkflowAgentStatus::Completed => WorkflowAgentStatus::Completed,
        SurfaceWorkflowAgentStatus::Failed => WorkflowAgentStatus::Failed,
        SurfaceWorkflowAgentStatus::Cancelled => WorkflowAgentStatus::Cancelled,
    }
}

fn core_usage_totals(usage: &orca_runtime::surface::UsageTotals) -> UsageTotals {
    usage.to_core()
}

pub(crate) fn thread_goal_from_surface(
    goal: &SurfaceGoal,
    created_at: UnixMillis,
    updated_at: UnixMillis,
) -> orca_core::goal_types::ThreadGoal {
    let status = match &goal.state {
        SurfaceGoalState::Active => orca_core::goal_types::ThreadGoalStatus::Active,
        SurfaceGoalState::Paused {
            reason: SurfaceGoalPauseReason::NoProgress,
            ..
        } => orca_core::goal_types::ThreadGoalStatus::Stalled,
        SurfaceGoalState::Paused {
            reason: SurfaceGoalPauseReason::UsageLimit,
            ..
        } => orca_core::goal_types::ThreadGoalStatus::UsageLimited,
        SurfaceGoalState::Paused { .. } => orca_core::goal_types::ThreadGoalStatus::Paused,
        SurfaceGoalState::Blocked { .. } => orca_core::goal_types::ThreadGoalStatus::Blocked,
        SurfaceGoalState::BudgetLimited => orca_core::goal_types::ThreadGoalStatus::BudgetLimited,
        SurfaceGoalState::Complete { .. } => orca_core::goal_types::ThreadGoalStatus::Complete,
    };
    orca_core::goal_types::ThreadGoal {
        session_id: surface_thread_id_text(&goal.thread_id),
        objective: goal.objective.as_str().to_string(),
        status,
        token_budget: goal.token_budget,
        tokens_used: goal
            .usage
            .charged_input_tokens
            .saturating_add(goal.usage.output_tokens)
            .saturating_add(goal.usage.verifier_tokens),
        time_used_seconds: goal.usage.elapsed_seconds,
        created_at: created_at.get(),
        updated_at: updated_at.get(),
    }
}

fn surface_thread_id_text(thread_id: &orca_runtime::surface::SurfaceThreadId) -> String {
    let bytes = thread_id.as_bytes();
    format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        bytes[0],
        bytes[1],
        bytes[2],
        bytes[3],
        bytes[4],
        bytes[5],
        bytes[6],
        bytes[7],
        bytes[8],
        bytes[9],
        bytes[10],
        bytes[11],
        bytes[12],
        bytes[13],
        bytes[14],
        bytes[15],
    )
}

/// A tool row's diff and kind from the file change its result recorded.
fn file_change_diff(file_change: Option<&SurfaceFileChange>) -> (Option<String>, Option<String>) {
    match file_change {
        Some(
            SurfaceFileChange::UnifiedDiff { text, .. } | SurfaceFileChange::Patch { text, .. },
        ) => (
            Some(text.as_str().to_string()),
            Some("file_change".to_string()),
        ),
        Some(SurfaceFileChange::PreviewOmitted { .. }) => (None, Some("file_change".to_string())),
        None => (None, None),
    }
}

fn tool_result_status(kind: SurfaceToolResultKind) -> &'static str {
    match kind {
        SurfaceToolResultKind::Success => "completed",
        SurfaceToolResultKind::Denied => "denied",
        SurfaceToolResultKind::Cancelled => "cancelled",
        SurfaceToolResultKind::TimedOut | SurfaceToolResultKind::InvalidArguments => "failed",
        SurfaceToolResultKind::ExternalEffectAmbiguous
        | SurfaceToolResultKind::ObservationUnavailable
        | SurfaceToolResultKind::CleanupAmbiguous => "indeterminate",
        SurfaceToolResultKind::Failed => "failed",
    }
}

pub(crate) fn operation_usage_event(usage: &orca_runtime::surface::UsageTotals) -> TuiEvent {
    TuiEvent::OperationUsageFinalized(core_usage_totals(usage))
}

pub(crate) fn operation_terminal_events(terminal: &OperationTerminal) -> Vec<TuiEvent> {
    let mut events = Vec::with_capacity(2);
    if let Some(diagnostic) = crate::diagnostics::TuiDiagnostic::from_surface_terminal(terminal) {
        events.push(TuiEvent::Diagnostic(diagnostic));
    }
    if let Some(status) = operation_terminal_status(terminal) {
        events.push(TuiEvent::SessionCompleted {
            status: status.to_string(),
        });
    }
    events
}

/// How the latest finished turn of `snapshot` ended, for a conversation
/// rebuilt from it: the runtime's diagnostic, or, for a turn the user stopped
/// by denying an approval, the notice the live turn showed in its place.
pub(crate) fn latest_terminal_message(
    snapshot: &orca_runtime::surface::SurfaceSnapshot,
) -> Option<crate::transcript_state::ChatMessage> {
    if snapshot
        .foreground_operation
        .as_ref()
        .is_some_and(|operation| operation.terminal.is_none())
    {
        return None;
    }
    let operation = snapshot
        .foreground_operation
        .iter()
        .chain(snapshot.operation_history.iter().rev())
        .find(|operation| operation.terminal.is_some())?;
    let terminal = &operation.terminal.as_ref()?.terminal;
    if stopped_by_a_denied_approval(snapshot, operation, terminal) {
        return Some(crate::transcript_state::ChatMessage::System {
            text: crate::approval_actions::DENIED_APPROVAL_NOTICE.to_string(),
            expanded: false,
        });
    }
    crate::diagnostics::TuiDiagnostic::from_surface_terminal(terminal)
        .map(crate::transcript_state::ChatMessage::Diagnostic)
}

/// The operation ended for want of an approval after the user answered one of
/// its approvals no. Only an operation the TUI started counts: a headless run
/// that fails closed answers no for nobody.
fn stopped_by_a_denied_approval(
    snapshot: &orca_runtime::surface::SurfaceSnapshot,
    operation: &orca_runtime::surface::OperationRecord,
    terminal: &OperationTerminal,
) -> bool {
    use orca_runtime::surface::{
        FailureClass, OperationOrigin, SurfaceAllowDeny, SurfaceInteractionLifecycle,
        SurfaceInteractionSafeProjection,
    };
    matches!(
        terminal,
        OperationTerminal::Failed {
            class: FailureClass::LegacyApprovalRequired,
            ..
        }
    ) && matches!(
        operation.intent.origin,
        OperationOrigin::TuiUser | OperationOrigin::TuiWorkflowNotification { .. }
    ) && snapshot.interactions.iter().any(|interaction| {
        interaction.fence.operation_id == operation.operation_id
            && matches!(
                &interaction.lifecycle,
                SurfaceInteractionLifecycle::Resolved { receipt }
                    if matches!(
                        receipt.safe_projection,
                        SurfaceInteractionSafeProjection::ToolApproval { allowed: false }
                            | SurfaceInteractionSafeProjection::PermissionRequest {
                                decision: SurfaceAllowDeny::Deny,
                                ..
                            }
                    )
            )
    })
}

pub(crate) fn operation_terminal_status(terminal: &OperationTerminal) -> Option<&'static str> {
    match terminal {
        OperationTerminal::Succeeded { .. } => Some("success"),
        OperationTerminal::Cancelled { .. } => Some("cancelled"),
        OperationTerminal::BudgetExhausted { .. } => Some("budget_exhausted"),
        OperationTerminal::NotAdmitted { .. } => Some("not_admitted"),
        OperationTerminal::Failed { class, .. } => match class {
            orca_runtime::surface::FailureClass::Verification => Some("verification_failed"),
            _ => Some("failed"),
        },
        OperationTerminal::Panicked { .. }
        | OperationTerminal::JoinFailed { .. }
        | OperationTerminal::AbortedByRuntimeRestart { .. } => Some("failed"),
        OperationTerminal::Blocked { .. } => Some("blocked"),
        OperationTerminal::Shutdown { .. } => Some("cancelled"),
    }
}

fn assistant_delta(channel: AssistantChannel, text: &str) -> TuiEvent {
    match channel {
        AssistantChannel::Message => TuiEvent::MessageDelta(text.to_owned()),
        AssistantChannel::Reasoning => TuiEvent::ReasoningDelta(text.to_owned()),
        AssistantChannel::Plan => TuiEvent::ProposedPlanDelta(text.to_owned()),
    }
}

fn response_completed_event(response: &SurfaceCompletedModelResponse) -> TuiEvent {
    TuiEvent::AssistantResponseCompleted(
        response
            .message_item
            .as_ref()
            .map(|item| item.text.as_str().to_string()),
        response
            .reasoning_item
            .as_ref()
            .map(|item| item.content.as_str().to_string()),
    )
}

fn response_matches_streamed_items<'a>(
    response: &SurfaceCompletedModelResponse,
    streams: impl Iterator<Item = &'a SurfaceAssistantStream>,
) -> bool {
    let expected = [
        response
            .message_item
            .as_ref()
            .map(|item| (&item.id, AssistantChannel::Message, item.text.as_str())),
        response
            .reasoning_item
            .as_ref()
            .map(|item| (&item.id, AssistantChannel::Reasoning, item.content.as_str())),
        response
            .plan_item
            .as_ref()
            .map(|item| (&item.id, AssistantChannel::Plan, item.text.as_str())),
    ]
    .into_iter()
    .flatten()
    .collect::<Vec<_>>();
    // Only streams that back this response's own items count. A logical turn can
    // span several provider responses (tool rounds plus the final answer) that
    // share one turn_id, so matching by turn_id alone would mix in streams from
    // earlier responses and misjudge a streamed response as unstreamed.
    let streams = streams
        .filter(|stream| {
            stream.turn_id == response.turn_id
                && stream.state != SurfaceAssistantStreamState::Discarded
                && expected.iter().any(|(item_id, channel, _)| {
                    &stream.item_id == *item_id && stream.channel == *channel
                })
        })
        .collect::<Vec<_>>();

    streams.len() == expected.len()
        && expected.iter().all(|(item_id, channel, text)| {
            streams.iter().any(|stream| {
                &stream.item_id == *item_id
                    && stream.channel == *channel
                    && stream.text.as_str() == *text
            })
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use orca_runtime::surface::{
        ByteOffset, CanonicalPath, CommitClass, CompactionState, ContextRevision,
        CursorSourceRevision, DisplayText, DurableRevision, FailureClass, GoalCatalogRevision,
        GoalOwnerEpoch, GoalPatch, GoalPatchEnvelope, GoalRevision, GoalUsage, McpCatalogRevision,
        NonEmptyText, NonEmptyVec, OperationTerminalRecord, PinnedContextRevision, PlanRevision,
        PolicyEpoch, ProviderReplayHealth, SafeDiagnosticText, SequenceNumber,
        SessionHealthRevision, SessionMetadataRevision, SettingsRevision, Sha256Digest,
        SurfaceApprovalMode, SurfaceAssistantMessageItem, SurfaceAssistantReasoningItem,
        SurfaceCommitId, SurfaceContextSnapshot, SurfaceEventEnvelope, SurfaceEventId,
        SurfaceFinalizeIntentId, SurfaceGoalId, SurfaceGoalStoreReceipt, SurfaceIncarnation,
        SurfaceInputCorrelationId, SurfaceItemId, SurfaceMcpCatalogSnapshot,
        SurfaceNetworkPermissions, SurfaceOperationCompletionProof, SurfacePermissionRuleSet,
        SurfacePinnedContextSnapshot, SurfacePlanSnapshot, SurfaceReasoningEffort,
        SurfaceRuntimeSettings, SurfaceScope, SurfaceSessionHealth, SurfaceSettingsSnapshot,
        SurfaceSnapshot, SurfaceSubagent, SurfaceSubagentId, SurfaceSubagentOwner,
        SurfaceSubagentSource, SurfaceSubagentStatus, SurfaceTask, SurfaceTaskAttemptId,
        SurfaceTaskId, SurfaceTaskType, SurfaceThreadId, SurfaceThreadSnapshot, SurfaceTurnId,
        TaskPatch, TaskRevision, ThreadOwnerEpoch, ThreadPersistence,
        UsageTotals as SurfaceUsageTotals, UuidV7, canonical_batch_digest,
    };
    use orca_runtime::surface::{SurfaceGenerationId, SurfaceUsageSnapshot, UsageRevision};

    fn uuid_v7_bytes(seed: u8) -> [u8; 16] {
        let mut bytes = [seed; 16];
        bytes[6] = (bytes[6] & 0x0f) | 0x70;
        bytes[8] = (bytes[8] & 0x3f) | 0x80;
        bytes
    }

    fn cursor(next_seq: u64, revision: u64) -> SurfaceCursor {
        SurfaceCursor {
            thread_id: SurfaceThreadId::try_from_bytes(uuid_v7_bytes(1)).unwrap(),
            incarnation: SurfaceIncarnation::try_from_bytes(uuid_v7_bytes(2)).unwrap(),
            next_seq: SequenceNumber::new(next_seq),
            source_revision: CursorSourceRevision::Recorded {
                durable_revision: DurableRevision::try_new(revision).unwrap(),
            },
        }
    }

    fn operation_fence(seed: u8) -> SurfaceOperationFence {
        SurfaceOperationFence {
            thread_id: SurfaceThreadId::try_from_bytes(uuid_v7_bytes(1)).unwrap(),
            thread_owner_epoch: ThreadOwnerEpoch::new(1),
            operation_id: SurfaceOperationId::try_from_bytes(uuid_v7_bytes(seed)).unwrap(),
            generation_id: SurfaceGenerationId::new(u64::from(seed)),
        }
    }

    /// Wrap a completed response as a `ResponseCompleted` envelope with a
    /// deterministic identity derived from `seed`.
    fn response_completed_event_envelope(
        fence: &SurfaceOperationFence,
        turn_id: &SurfaceTurnId,
        reasoning: Option<(SurfaceItemId, &str)>,
        message: Option<(SurfaceItemId, &str)>,
        seed: u8,
    ) -> SurfaceEventEnvelope {
        let commit_class = CommitClass::Recorded {
            thread_owner_epoch: ThreadOwnerEpoch::new(1),
            durable_revision: DurableRevision::try_new(2).unwrap(),
            commit_id: SurfaceCommitId::try_from_bytes(uuid_v7_bytes(seed + 2)).unwrap(),
        };
        SurfaceEventEnvelope {
            ordinal: 0,
            event_id: SurfaceEventId::try_from_bytes(uuid_v7_bytes(seed)).unwrap(),
            commit_class,
            scope: SurfaceScope::Generation {
                fence: fence.clone(),
            },
            event: SurfaceEvent::Assistant(AssistantPatch::ResponseCompleted {
                response: SurfaceCompletedModelResponse {
                    response_id: UuidV7::try_from_bytes(uuid_v7_bytes(seed + 1)).unwrap(),
                    turn_id: turn_id.clone(),
                    message_item: message.map(|(id, text)| SurfaceAssistantMessageItem {
                        id,
                        turn_id: turn_id.clone(),
                        text: DisplayText::new(text),
                        pinned: false,
                    }),
                    reasoning_item: reasoning.map(|(id, text)| SurfaceAssistantReasoningItem {
                        id,
                        turn_id: turn_id.clone(),
                        summary: DisplayText::new(""),
                        content: DisplayText::new(text),
                        pinned: false,
                    }),
                    plan_item: None,
                    tool_calls: Vec::new(),
                },
            }),
        }
    }

    /// Build a commit batch carrying `events` (sharing the first event's commit
    /// class) and advancing the cursor from `before` to `after`.
    fn commit_batch_with_events(
        before: SurfaceCursor,
        after: SurfaceCursor,
        events: Vec<SurfaceEventEnvelope>,
        digest_seed: u8,
    ) -> SurfaceCommitBatch {
        let event_count = events.len();
        let commit_class = events
            .first()
            .expect("commit batch needs at least one event")
            .commit_class
            .clone();
        SurfaceCommitBatch {
            cursor_before: before,
            cursor_after: after,
            commit_class,
            event_count: u32::try_from(event_count).unwrap(),
            batch_digest: Sha256Digest::new([digest_seed; 32]),
            events: NonEmptyVec::try_new(events).unwrap(),
        }
    }

    fn goal_projection_snapshot() -> SurfaceSnapshot {
        let path =
            CanonicalPath::try_new(std::env::temp_dir().join("orca-tui-goal-projection-owner"))
                .expect("canonical test path");
        SurfaceSnapshot {
            cursor: cursor(0, 1),
            thread: SurfaceThreadSnapshot {
                thread_id: SurfaceThreadId::try_from_bytes(uuid_v7_bytes(1)).unwrap(),
                owner_epoch: ThreadOwnerEpoch::new(1),
                persistence: ThreadPersistence::RecordedCatalogued,
                title: DisplayText::new("Goal projection test"),
                metadata_revision: SessionMetadataRevision::try_new(1).unwrap(),
                created_at: UnixMillis::new(1),
                updated_at: UnixMillis::new(1),
                cwd: path.clone(),
                workspace_roots: vec![path.clone()],
                closed: false,
            },
            foreground_operation: None,
            queued_operations: Vec::new(),
            background_operations: Vec::new(),
            operation_history: Vec::new(),
            items: Vec::new(),
            transcript_positions: Default::default(),
            assistant_streams: Vec::new(),
            tools: Vec::new(),
            plan: SurfacePlanSnapshot {
                revision: PlanRevision::try_new(1).unwrap(),
                explanation: None,
                items: Vec::new(),
                causative_generation: None,
            },
            usage: SurfaceUsageSnapshot {
                revision: UsageRevision::try_new(1).unwrap(),
                thread_total: SurfaceUsageTotals::default(),
                active_operation: None,
                goal: None,
                workflow: Vec::new(),
            },
            context: SurfaceContextSnapshot {
                revision: ContextRevision::try_new(1).unwrap(),
                window_id: orca_runtime::surface::ContextWindowId::new(),
                used_tokens: 0,
                limit_tokens: 128_000,
                compaction: CompactionState::Idle,
                fragments: Vec::new(),
                provider_replay: ProviderReplayHealth::None,
            },
            interactions: Vec::new(),
            tasks: Vec::new(),
            workflows: Vec::new(),
            subagents: Vec::new(),
            goal: None,
            settings: SurfaceSettingsSnapshot {
                host_revision: SettingsRevision::try_new(1).unwrap(),
                thread_revision: SettingsRevision::try_new(1).unwrap(),
                effective: SurfaceRuntimeSettings {
                    model: NonEmptyText::try_new("deepseek-v4").unwrap(),
                    reasoning_effort: SurfaceReasoningEffort::High,
                    approval_mode: SurfaceApprovalMode::AutoEdit,
                    cwd: path.clone(),
                    workspace_roots: vec![path],
                    active_permission_profile: None,
                    permission_rules: SurfacePermissionRuleSet {
                        ordered_rules: Vec::new(),
                        digest: Sha256Digest::new([1; 32]),
                    },
                    additional_working_directories: Vec::new(),
                    network_permissions: SurfaceNetworkPermissions {
                        enabled: Some(true),
                        domains: Vec::new(),
                    },
                    policy_epoch: PolicyEpoch::try_new(1).unwrap(),
                },
                pending: None,
                frozen_generation_revision: None,
            },
            mcp_catalog: SurfaceMcpCatalogSnapshot {
                revision: McpCatalogRevision::try_new(1).unwrap(),
                servers: Vec::new(),
                tools: Vec::new(),
                prompts: Vec::new(),
                resources: Vec::new(),
                resource_templates: Vec::new(),
                diagnostics: Vec::new(),
            },
            pinned_context: SurfacePinnedContextSnapshot {
                revision: PinnedContextRevision::try_new(1).unwrap(),
                entries: Vec::new(),
            },
            session_health: SurfaceSessionHealth {
                revision: SessionHealthRevision::try_new(1).unwrap(),
                accepting_admission: true,
                issues: Vec::new(),
                closing: false,
                closed: false,
            },
        }
    }

    #[test]
    fn a_batch_of_two_has_one_launch_and_two_positioned_ends() {
        use crate::transcript_state::ChatMessage;
        use orca_runtime::surface::{
            SurfaceItemId, SurfaceSubagentId, SurfaceTaskId, SurfaceTaskType, SurfaceTurnId,
        };
        crate::hosted_child::tests::with_streaming_main(|_, mut snapshot| {
            let first = snapshot.foreground_operation.take().unwrap();
            let mut second = first.clone();
            second.operation_id = SurfaceOperationId::try_from_bytes(uuid_v7_bytes(43)).unwrap();
            let turn_one = first.agent_loop_turns[0].turn_id.clone();
            let turn_two = SurfaceTurnId::new();
            let root_one = first.agent_loop_turns[0]
                .admitted_main_task_id
                .clone()
                .unwrap();
            let root_two = SurfaceTaskId::try_new("admitted-second").unwrap();
            second.initial_logical_turn_id = Some(turn_two.clone());
            second.generations[0].logical_turn_id = turn_two.clone();
            second.agent_loop_turns[0].turn_id = turn_two.clone();
            second.agent_loop_turns[0].fence.operation_id = second.operation_id.clone();
            second.agent_loop_turns[0].admitted_main_task_id = Some(root_two.clone());
            assert_ne!(root_one, first.agent_loop_turns[0].task_id);
            assert_ne!(root_two, second.agent_loop_turns[0].task_id);
            snapshot.items = [(turn_one, "first"), (turn_two, "second")]
                .into_iter()
                .map(|(turn_id, text)| SurfaceItem::AssistantMessage {
                    id: SurfaceItemId::new(),
                    turn_id,
                    text: DisplayText::new(text),
                    pinned: false,
                    cut_short: None,
                })
                .collect();
            let template = crate::hosted_child::tests::snapshot_with_child(1, 5);
            snapshot.tasks = [(root_one, 10), (root_two, 20)]
                .map(|(id, time)| {
                    let mut task = template.tasks[0].clone();
                    task.task_id = id;
                    task.task_type = SurfaceTaskType::MainSession;
                    task.subagent_id = None;
                    task.started_at = Some(UnixMillis::new(time));
                    task
                })
                .into();
            for (name, status, ended) in [
                ("scout", SurfaceTaskStatus::Completed, 15),
                ("writer", SurfaceTaskStatus::Stopped, 25),
            ] {
                let mut task = template.tasks[0].clone();
                task.task_id = SurfaceTaskId::try_new(name).unwrap();
                task.subagent_id = Some(SurfaceSubagentId::try_new(name).unwrap());
                task.description = DisplayText::new(name);
                task.started_at = Some(UnixMillis::new(12));
                task.completed_at = Some(UnixMillis::new(ended));
                task.status = status;
                task.parent_operation = Some(first.operation_id.clone());
                let mut agent = template.subagents[0].clone();
                agent.subagent_id = task.subagent_id.clone().unwrap();
                agent.task_id = task.task_id.clone();
                agent.batch_size = 2;
                snapshot.tasks.push(task);
                snapshot.subagents.push(agent);
            }
            snapshot.operation_history = vec![first, second];
            let lines = |messages: Vec<ChatMessage>| {
                messages
                    .into_iter()
                    .filter_map(|message| match message {
                        ChatMessage::Assistant(text) | ChatMessage::System { text, .. } => {
                            Some(text)
                        }
                        _ => None,
                    })
                    .collect::<Vec<_>>()
            };
            let launch = "Delegating to 2 agents in parallel";
            let completed = "Agent completed: scout";
            let stopped = "Agent stopped: writer";
            assert_eq!(
                lines(history_messages_from_surface_snapshot(&snapshot)),
                ["first", launch, completed, "second", stopped]
            );
            let (sender, _) = crossbeam_channel::unbounded();
            let mut state = AppState::new(sender, "test".into(), "mock".into(), "/tmp".into());
            state.update(TuiEvent::SurfaceProjectionSynced(Box::new(
                SurfaceProjectionState::from_surface_snapshot(&snapshot),
            )));
            assert_eq!(
                lines(state.transcript.messages.clone()),
                [launch, completed, stopped]
            );
            snapshot
                .tasks
                .retain(|task| task.task_type != SurfaceTaskType::MainSession);
            assert_eq!(
                lines(history_messages_from_surface_snapshot(&snapshot)),
                ["first", launch, completed, stopped, "second"]
            );
        });
    }

    #[test]
    fn an_async_acceptance_precedes_launch_but_not_the_end_of_an_undated_turn() {
        use crate::transcript_state::ChatMessage;
        crate::hosted_child::tests::with_streaming_main(|thread, mut snapshot| {
            let current = snapshot.foreground_operation.as_ref().unwrap().clone();
            let turn = current.agent_loop_turns[0].turn_id.clone();
            let template = crate::hosted_child::tests::snapshot_with_child(1, 5);
            snapshot.tasks.clear();
            snapshot.items.clear();
            let reply = |turn_id, text| SurfaceItem::AssistantMessage {
                id: SurfaceItemId::new(),
                turn_id,
                text: DisplayText::new(text),
                pinned: false,
                cut_short: None,
            };
            let root = |task_id, start| {
                let mut task = template.tasks[0].clone();
                task.task_id = task_id;
                task.task_type = SurfaceTaskType::MainSession;
                task.subagent_id = None;
                task.started_at = Some(UnixMillis::new(start));
                task
            };
            for ordinal in 1..=3 {
                let mut older = current.clone();
                older.operation_id =
                    SurfaceOperationId::try_from_bytes(uuid_v7_bytes(ordinal)).unwrap();
                let logical = SurfaceTurnId::new();
                let admitted = SurfaceTaskId::try_new(format!("admitted-{ordinal}")).unwrap();
                older.initial_logical_turn_id = Some(logical.clone());
                older.generations[0].logical_turn_id = logical.clone();
                older.generations[0].fence.operation_id = older.operation_id.clone();
                older.agent_loop_turns[0].turn_id = logical.clone();
                older.agent_loop_turns[0].fence.operation_id = older.operation_id.clone();
                older.agent_loop_turns[0].admitted_main_task_id = Some(admitted.clone());
                snapshot.operation_history.push(older);
                snapshot.tasks.push(root(admitted, i64::from(ordinal)));
                snapshot.items.push(reply(logical, "older"));
            }
            let mut tool = completed_tool_view("async-accept", "subagent", "child", None);
            tool.request.turn_id = turn.clone();
            snapshot.items.push(SurfaceItem::ToolResultMessage {
                id: SurfaceItemId::new(),
                turn_id: turn.clone(),
                tool_call_id: tool.request.tool_call_id.clone(),
                content: DisplayText::new("accepted"),
                terminal: tool.result.as_ref().unwrap().terminal.clone(),
                pinned: false,
            });
            snapshot.tools.push(tool);
            let mut agent = template.subagents[0].clone();
            agent.batch_id = NonEmptyText::try_new("async-accept").unwrap();
            agent.owner = SurfaceSubagentOwner::Generation {
                fence: current.generations[0].fence.clone(),
            };
            snapshot.subagents.push(agent);
            let mut task = template.tasks[0].clone();
            task.parent_operation = Some(current.operation_id.clone());
            snapshot.tasks.push(task);
            let (sender, _) = crossbeam_channel::unbounded();
            let mut live = AppState::new(sender, "test".into(), "mock".into(), "/tmp".into());
            let sync = |state: &mut AppState, snapshot: &SurfaceSnapshot| {
                state.update(TuiEvent::SurfaceProjectionSynced(Box::new(
                    SurfaceProjectionState::from_surface_snapshot(snapshot),
                )))
            };
            sync(&mut live, &snapshot);
            live.update(TuiEvent::AssistantResponseCompleted(
                Some("later work".into()),
                None,
            ));
            snapshot.items.push(reply(turn, "later work"));
            let task = snapshot.tasks.last_mut().unwrap();
            task.status = SurfaceTaskStatus::Completed;
            task.completed_at = Some(UnixMillis::new(8));
            snapshot.cursor.next_seq = SequenceNumber::new(snapshot.cursor.next_seq.get() + 1);
            sync(&mut live, &snapshot);
            let notes = |messages: &[ChatMessage]| {
                messages
                    .iter()
                    .filter_map(|message| match message {
                        ChatMessage::System { text, .. }
                            if text.starts_with("Agent ") || text.starts_with("Delegating") =>
                        {
                            Some(text.clone())
                        }
                        ChatMessage::Assistant(text) if text == "later work" => Some(text.clone()),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
            };
            let expected = [
                "Delegating to 1 agent",
                "later work",
                "Agent completed: child",
            ];
            assert_eq!(notes(&live.transcript.messages), expected, "live");
            let (_, returned) = crate::hosted_session::hosted_projection_batch_from_snapshot(
                thread,
                &snapshot,
                crate::hosted_session::HistoryTarget::Conversation,
            );
            assert_eq!(notes(&returned.messages), expected, "undated return");
            snapshot.tasks.push(root(
                current.agent_loop_turns[0]
                    .admitted_main_task_id
                    .clone()
                    .unwrap(),
                4,
            ));
            assert_eq!(
                notes(&history_messages_from_surface_snapshot(&snapshot)),
                expected,
                "dated resume"
            );
            assert_eq!(
                crate::subagent_lines::positioned_lines(&snapshot)[0].0,
                4,
                "immediately after acceptance"
            );
        });
    }

    #[test]
    fn an_agent_that_ends_before_its_launch_result_still_appears_after_its_launch() {
        use crate::transcript_state::ChatMessage;

        crate::hosted_child::tests::with_streaming_main(|_, mut snapshot| {
            let operation = snapshot.foreground_operation.as_ref().unwrap();
            let turn_id = operation.agent_loop_turns[0].turn_id.clone();
            let fence = operation.generations[0].fence.clone();
            let template = crate::hosted_child::tests::snapshot_with_child(1, 5);
            snapshot.tasks = template.tasks;
            snapshot.tasks[0].parent_operation = Some(operation.operation_id.clone());
            snapshot.subagents = template.subagents;
            snapshot.subagents[0].batch_id = NonEmptyText::try_new("async-accept").unwrap();
            snapshot.subagents[0].owner = SurfaceSubagentOwner::Generation { fence };
            snapshot.items.clear();
            snapshot.tools.clear();

            let (sender, _) = crossbeam_channel::unbounded();
            let mut live = AppState::new(sender, "test".into(), "mock".into(), "/tmp".into());
            let sync = |state: &mut AppState, snapshot: &SurfaceSnapshot| {
                state.update(TuiEvent::SurfaceProjectionSynced(Box::new(
                    SurfaceProjectionState::from_surface_snapshot(snapshot),
                )));
            };
            let notes = |messages: &[ChatMessage]| {
                messages
                    .iter()
                    .filter_map(|message| match message {
                        ChatMessage::System { text, .. } | ChatMessage::Assistant(text) => {
                            Some(text.clone())
                        }
                        _ => None,
                    })
                    .collect::<Vec<_>>()
            };
            let launch = "Delegating to 1 agent";
            let end = "Agent failed: child";
            let reply = "later reply";
            let start_position = snapshot.cursor.next_seq.get();
            let positions = |offset| SequenceNumber::new(start_position + offset);
            let mut transcript_positions =
                std::collections::BTreeMap::from([("start:agent-child".into(), positions(0))]);
            snapshot.transcript_positions = transcript_positions.clone().into();
            snapshot.cursor.next_seq = positions(1);
            sync(&mut live, &snapshot);
            assert_eq!(notes(&live.transcript.messages), [launch], "live start");

            snapshot.tasks[0].status = SurfaceTaskStatus::Failed;
            snapshot.tasks[0].completed_at = Some(UnixMillis::new(2));
            snapshot.subagents[0].status = SurfaceSubagentStatus::Failed;
            transcript_positions.insert("end:agent-child".into(), positions(1));
            snapshot.transcript_positions = transcript_positions.clone().into();
            snapshot.cursor.next_seq = positions(2);
            sync(&mut live, &snapshot);
            assert_eq!(notes(&live.transcript.messages), [launch, end], "live end");

            let mut tool = completed_tool_view("async-accept", "subagent", "child", None);
            tool.request.turn_id = turn_id.clone();
            let result_id = SurfaceItemId::new();
            transcript_positions.insert(format!("item:{}", result_id.as_str()), positions(2));
            snapshot.items.push(SurfaceItem::ToolResultMessage {
                id: result_id,
                turn_id: turn_id.clone(),
                tool_call_id: tool.request.tool_call_id.clone(),
                content: DisplayText::new("running"),
                terminal: tool.result.as_ref().unwrap().terminal.clone(),
                pinned: false,
            });
            snapshot.tools.push(tool);
            snapshot.transcript_positions = transcript_positions.clone().into();
            snapshot.cursor.next_seq = positions(3);
            sync(&mut live, &snapshot);
            live.update(TuiEvent::AssistantResponseCompleted(
                Some(reply.into()),
                None,
            ));
            live.update(TuiEvent::SessionCompleted {
                status: "success".into(),
            });
            let reply_id = SurfaceItemId::new();
            transcript_positions.insert(format!("item:{}", reply_id.as_str()), positions(3));
            snapshot.items.push(SurfaceItem::AssistantMessage {
                id: reply_id,
                turn_id,
                text: DisplayText::new(reply),
                pinned: false,
                cut_short: None,
            });
            snapshot.transcript_positions = transcript_positions.into();
            snapshot.cursor.next_seq = positions(4);

            let expected = [launch, end, reply];
            assert_eq!(
                notes(&live.transcript.messages),
                expected,
                "live after result"
            );
            assert_eq!(
                notes(&history_messages_from_surface_snapshot(&snapshot)),
                expected,
                "rebuilt transcript"
            );
        });
    }

    fn goal_projection_goal() -> SurfaceGoal {
        SurfaceGoal {
            goal_id: SurfaceGoalId::try_new("tui-goal-projection").unwrap(),
            thread_id: SurfaceThreadId::try_from_bytes(uuid_v7_bytes(1)).unwrap(),
            goal_revision: GoalRevision::try_new(1).unwrap(),
            goal_owner_epoch: GoalOwnerEpoch::try_new(1).unwrap(),
            catalog_revision: GoalCatalogRevision::try_new(1).unwrap(),
            receipt_digest: Sha256Digest::new([2; 32]),
            objective: NonEmptyText::try_new("project the committed Goal").unwrap(),
            objective_revision: orca_runtime::surface::GoalObjectiveRevision::new(1),
            state: SurfaceGoalState::Active,
            token_budget: Some(10_000),
            usage: GoalUsage {
                charged_input_tokens: 0,
                output_tokens: 0,
                cache_tokens: 0,
                verifier_tokens: 0,
                cost_micros: 0,
                elapsed_seconds: 0,
            },
            current_run: None,
            last_transition: None,
        }
    }

    fn goal_projection_batch(
        projection: &TuiSurfaceProjection,
        seed: u8,
        receipt: SurfaceGoalStoreReceipt,
        patch: GoalPatch,
    ) -> SurfaceCommitBatch {
        let before = projection.cursor().clone();
        let commit_class = CommitClass::Recorded {
            thread_owner_epoch: ThreadOwnerEpoch::new(1),
            durable_revision: DurableRevision::try_new(u64::from(seed)).unwrap(),
            commit_id: SurfaceCommitId::try_from_bytes(uuid_v7_bytes(seed)).unwrap(),
        };
        let event = SurfaceEventEnvelope {
            ordinal: 0,
            event_id: SurfaceEventId::try_from_bytes(uuid_v7_bytes(seed.wrapping_add(1))).unwrap(),
            commit_class: commit_class.clone(),
            scope: SurfaceScope::Goal {
                goal_id: receipt.goal_id.clone(),
                causative_generation: None,
            },
            event: SurfaceEvent::Goal(GoalPatchEnvelope { receipt, patch }),
        };
        let mut batch = SurfaceCommitBatch {
            cursor_before: before.clone(),
            cursor_after: SurfaceCursor {
                next_seq: SequenceNumber::new(before.next_seq.get() + 1),
                source_revision: CursorSourceRevision::Recorded {
                    durable_revision: DurableRevision::try_new(u64::from(seed)).unwrap(),
                },
                ..before
            },
            commit_class,
            event_count: 1,
            batch_digest: Sha256Digest::new([0; 32]),
            events: NonEmptyVec::try_new(vec![event]).unwrap(),
        };
        batch.batch_digest = canonical_batch_digest(&batch);
        batch
    }

    fn task_projection_batch(
        projection: &TuiSurfaceProjection,
        seed: u8,
        task: SurfaceTask,
    ) -> SurfaceCommitBatch {
        let before = projection.cursor().clone();
        let commit_class = CommitClass::Recorded {
            thread_owner_epoch: ThreadOwnerEpoch::new(1),
            durable_revision: DurableRevision::try_new(u64::from(seed)).unwrap(),
            commit_id: SurfaceCommitId::try_from_bytes(uuid_v7_bytes(seed)).unwrap(),
        };
        let event = SurfaceEventEnvelope {
            ordinal: 0,
            event_id: SurfaceEventId::try_from_bytes(uuid_v7_bytes(seed.wrapping_add(1))).unwrap(),
            commit_class: commit_class.clone(),
            scope: SurfaceScope::Thread,
            event: SurfaceEvent::Task(TaskPatch::Upserted {
                expected_revision: None,
                task,
            }),
        };
        let mut batch = SurfaceCommitBatch {
            cursor_before: before.clone(),
            cursor_after: SurfaceCursor {
                next_seq: SequenceNumber::new(before.next_seq.get() + 1),
                source_revision: CursorSourceRevision::Recorded {
                    durable_revision: DurableRevision::try_new(u64::from(seed)).unwrap(),
                },
                ..before
            },
            commit_class,
            event_count: 1,
            batch_digest: Sha256Digest::new([0; 32]),
            events: NonEmptyVec::try_new(vec![event]).unwrap(),
        };
        batch.batch_digest = canonical_batch_digest(&batch);
        batch
    }

    fn assert_single_goal_projection(
        projection: &TuiSurfaceProjection,
        batch: &SurfaceCommitBatch,
        events: &[TuiEvent],
        presentation: GoalProjectionPresentation,
    ) {
        let [TuiEvent::SurfaceProjectionSynced(state)] = events else {
            panic!("Goal batch must end in exactly one projection: {events:?}");
        };
        let reducer_snapshot = projection
            .reducer_state
            .as_ref()
            .expect("Goal projection reducer state")
            .snapshot();
        assert_eq!(state.cursor, batch.cursor_after);
        assert_eq!(
            state.current_goal,
            SurfaceProjectionState::from_surface_snapshot(reducer_snapshot).current_goal
        );
        assert_eq!(state.goal_presentation, Some(presentation));
    }

    #[test]
    fn task_patch_projects_one_authoritative_snapshot() {
        let snapshot = goal_projection_snapshot();
        let mut projection = TuiSurfaceProjection::from_surface_snapshot(&snapshot);
        let task = SurfaceTask {
            task_id: SurfaceTaskId::try_new("task-projection-1").unwrap(),
            revision: TaskRevision::try_new(1).unwrap(),
            task_type: SurfaceTaskType::Workflow,
            status: SurfaceTaskStatus::Running,
            backgrounded: false,
            description: DisplayText::new("project one task snapshot"),
            created_at: UnixMillis::new(1_000),
            started_at: Some(UnixMillis::new(1_000)),
            completed_at: None,
            parent_operation: None,
            parent_task_id: None,
            background_fence: None,
            workflow_run_id: None,
            subagent_id: None,
            pending_interaction_id: None,
            usage: None,
            result: None,
            error: None,
            retry_count: 0,
            output_truncated: false,
        };
        let batch = task_projection_batch(&projection, 31, task.clone());

        let events = projection.project_typed_batch(&batch).unwrap();

        let [TuiEvent::SurfaceProjectionSynced(state)] = events.as_slice() else {
            panic!("task batch must end in one projection: {events:?}");
        };
        assert_eq!(state.cursor, batch.cursor_after);
        assert!(
            state
                .workflow_tasks
                .iter()
                .any(|item| item.id == task.task_id.as_str())
        );
    }

    #[test]
    fn a_settled_shell_task_tells_the_row_of_its_command_how_it_ended() {
        let snapshot = goal_projection_snapshot();
        let mut projection = TuiSurfaceProjection::from_surface_snapshot(&snapshot);
        let task_id = SurfaceTaskId::try_new("task-shell-1").unwrap();
        // How the runtime publishes the end of a command that outlived its
        // call: its task created running and settled, in one batch.
        let mut batch = task_projection_batch(
            &projection,
            41,
            SurfaceTask {
                task_id: task_id.clone(),
                revision: TaskRevision::try_new(1).unwrap(),
                task_type: SurfaceTaskType::Shell,
                status: SurfaceTaskStatus::Running,
                backgrounded: false,
                description: DisplayText::new("sleep 1; exit 3"),
                created_at: UnixMillis::new(1_000),
                started_at: Some(UnixMillis::new(1_000)),
                completed_at: None,
                parent_operation: None,
                parent_task_id: None,
                background_fence: None,
                workflow_run_id: None,
                subagent_id: None,
                pending_interaction_id: None,
                usage: None,
                result: None,
                error: None,
                retry_count: 0,
                output_truncated: false,
            },
        );
        let mut events = batch.events.as_slice().to_vec();
        events.push(SurfaceEventEnvelope {
            ordinal: 1,
            event_id: SurfaceEventId::try_from_bytes(uuid_v7_bytes(43)).unwrap(),
            commit_class: batch.commit_class.clone(),
            scope: SurfaceScope::Thread,
            event: SurfaceEvent::Task(TaskPatch::StatusChanged {
                task_id,
                expected_revision: TaskRevision::try_new(1).unwrap(),
                next_revision: TaskRevision::try_new(2).unwrap(),
                status: SurfaceTaskStatus::Failed,
                completed_at: Some(UnixMillis::new(2_000)),
                result: None,
                error: Some(DisplayText::new("exit code 3")),
            }),
        });
        batch.event_count = 2;
        batch.cursor_after.next_seq = SequenceNumber::new(batch.cursor_before.next_seq.get() + 2);
        batch.events = NonEmptyVec::try_new(events).unwrap();
        batch.batch_digest = canonical_batch_digest(&batch);

        let events = projection.project_typed_batch(&batch).unwrap();
        let [TuiEvent::SurfaceProjectionSynced(synced)] = events.as_slice() else {
            panic!("the batch must end in one projection: {events:?}");
        };
        let summary = synced
            .workflow_tasks
            .iter()
            .find(|summary| summary.id == "task-shell-1")
            .expect("the shell task");
        assert_eq!(summary.task_type, TaskType::Shell);
        assert_eq!(summary.status, TaskStatus::Failed);
        assert_eq!(summary.error.as_deref(), Some("exit code 3"));

        let (tx, _rx) = crossbeam_channel::unbounded();
        let mut state = crate::types::AppState::new(
            tx,
            "0.0.0-test".to_string(),
            "mock".to_string(),
            "/tmp".to_string(),
        );
        state.update(TuiEvent::ToolRequested {
            id: "call-1".to_string(),
            name: "bash".to_string(),
            target: None,
        });
        state.update(TuiEvent::ToolCompleted {
            id: "call-1".to_string(),
            name: "bash".to_string(),
            status: "completed".to_string(),
            output: serde_json::json!({
                "task_id": "task-shell-1",
                "state": "running",
                "return_reason": "yield_elapsed",
                "output": "",
            })
            .to_string(),
            diff: None,
            kind: None,
        });
        state.update(events.into_iter().next().unwrap());
        let row = state
            .transcript
            .messages
            .iter()
            .find_map(|message| match message {
                crate::transcript_state::ChatMessage::ToolCall { id, output, .. }
                    if id == "call-1" =>
                {
                    output.clone()
                }
                _ => None,
            })
            .expect("the row");
        assert_eq!(
            crate::terminal_output::terminal_output_display(&row)
                .unwrap()
                .note
                .as_deref(),
            Some("exit 3")
        );
        assert!(
            state
                .workflow_tasks()
                .iter()
                .all(|task| task.id != "task-shell-1"),
            "the task panel does not list it"
        );
    }

    /// The rows the panel lists from a surface snapshot carry no sequence,
    /// so they are in creation order, then task id order, whatever order
    /// the snapshot holds the tasks in.
    #[test]
    fn rows_from_a_surface_snapshot_are_listed_in_creation_order() {
        let mut snapshot = goal_projection_snapshot();
        let task = |id: &str, created_at: i64| SurfaceTask {
            task_id: SurfaceTaskId::try_new(id).unwrap(),
            revision: TaskRevision::try_new(1).unwrap(),
            task_type: SurfaceTaskType::Subagent,
            status: orca_runtime::surface::SurfaceTaskStatus::Running,
            backgrounded: false,
            description: DisplayText::new(id),
            created_at: UnixMillis::new(created_at),
            started_at: Some(UnixMillis::new(created_at)),
            completed_at: None,
            parent_operation: None,
            parent_task_id: None,
            background_fence: None,
            workflow_run_id: None,
            subagent_id: None,
            pending_interaction_id: None,
            usage: None,
            result: None,
            error: None,
            retry_count: 0,
            output_truncated: false,
        };
        snapshot.tasks = vec![
            task("task-c", 3_000),
            task("task-b", 1_000),
            task("task-e", 2_000),
            task("task-a", 2_000),
        ];

        let rows = crate::workflow_panel::sort_workflow_tasks_for_panel(workflow_task_summaries(
            &snapshot,
        ));

        assert!(rows.iter().all(|row| row.sequence == 0));
        assert_eq!(
            rows.iter().map(|row| row.id.as_str()).collect::<Vec<_>>(),
            vec!["task-b", "task-a", "task-e", "task-c"]
        );
    }

    #[test]
    fn workflow_task_projection_preserves_parent_identity_and_revision() {
        let mut snapshot = goal_projection_snapshot();
        let parent_id = SurfaceTaskId::try_new("task-parent").unwrap();
        let parent = SurfaceTask {
            task_id: parent_id.clone(),
            revision: TaskRevision::try_new(3).unwrap(),
            task_type: SurfaceTaskType::Workflow,
            status: orca_runtime::surface::SurfaceTaskStatus::Running,
            backgrounded: false,
            description: DisplayText::new("parent task"),
            created_at: UnixMillis::new(1_000),
            started_at: Some(UnixMillis::new(1_000)),
            completed_at: None,
            parent_operation: None,
            parent_task_id: None,
            background_fence: None,
            workflow_run_id: None,
            subagent_id: None,
            pending_interaction_id: None,
            usage: None,
            result: None,
            error: None,
            retry_count: 0,
            output_truncated: false,
        };
        let child = SurfaceTask {
            task_id: SurfaceTaskId::try_new("task-child").unwrap(),
            revision: TaskRevision::try_new(7).unwrap(),
            task_type: SurfaceTaskType::Subagent,
            status: orca_runtime::surface::SurfaceTaskStatus::Running,
            backgrounded: true,
            description: DisplayText::new("child task"),
            created_at: UnixMillis::new(1_001),
            started_at: Some(UnixMillis::new(1_001)),
            completed_at: None,
            parent_operation: None,
            parent_task_id: Some(parent_id),
            background_fence: None,
            workflow_run_id: None,
            subagent_id: None,
            pending_interaction_id: None,
            usage: None,
            result: None,
            error: None,
            retry_count: 0,
            output_truncated: false,
        };
        snapshot.tasks = vec![parent, child];

        let task = workflow_task_summaries(&snapshot)
            .into_iter()
            .find(|task| task.id == "task-child")
            .expect("child task projection");

        assert_eq!(task.parent_task_id.as_deref(), Some("task-parent"));
        assert_eq!(task.publication_revision, Some(7));
    }

    #[test]
    fn subagent_task_projection_uses_the_latest_source_activity_time() {
        let mut snapshot = goal_projection_snapshot();
        let task_id = SurfaceTaskId::try_new("task-live-child").unwrap();
        let subagent_id = SurfaceSubagentId::try_new("agent-live-child").unwrap();
        snapshot.tasks.push(SurfaceTask {
            task_id: task_id.clone(),
            revision: TaskRevision::try_new(2).unwrap(),
            task_type: SurfaceTaskType::Subagent,
            status: SurfaceTaskStatus::Running,
            backgrounded: true,
            description: DisplayText::new("live child"),
            created_at: UnixMillis::new(1_000),
            started_at: Some(UnixMillis::new(1_000)),
            completed_at: None,
            parent_operation: None,
            parent_task_id: None,
            background_fence: None,
            workflow_run_id: None,
            subagent_id: Some(subagent_id.clone()),
            pending_interaction_id: None,
            usage: None,
            result: None,
            error: None,
            retry_count: 0,
            output_truncated: false,
        });
        snapshot.subagents.push(SurfaceSubagent {
            subagent_id,
            task_id,
            revision: orca_runtime::surface::SubagentRevision::try_new(2).unwrap(),
            description: DisplayText::new("live child"),
            child_thread_id: None,
            batch_id: NonEmptyText::try_new("batch-live").unwrap(),
            batch_size: 1,
            status: SurfaceSubagentStatus::Running,
            activity: Some(DisplayText::new("bash: cargo test")),
            subagent_activity_history: Vec::new(),
            turn: Some(2),
            usage: None,
            output: None,
            error: None,
            continuation: None,
            owner: SurfaceSubagentOwner::Generation {
                fence: operation_fence(44),
            },
            source: SurfaceSubagentSource::new(
                SurfaceTaskAttemptId::try_new("attempt-live-child").unwrap(),
                SurfaceTurnId::new(),
                2,
                UnixMillis::new(2_500),
                SurfaceCommitId::try_from_bytes(uuid_v7_bytes(45)).unwrap(),
                Sha256Digest::new([45; 32]),
            ),
        });

        let task = workflow_task_summaries(&snapshot)
            .into_iter()
            .find(|task| task.id == "task-live-child")
            .unwrap();

        assert_eq!(task.last_activity_at_ms, Some(2_500));
    }

    #[test]
    fn the_catalog_from_the_projection_reaches_app_state() {
        use orca_runtime::surface::{
            SurfaceCatalogEntryId, SurfaceMcpPrompt, SurfaceMcpPromptArgument, SurfaceMcpServer,
            SurfaceMcpTool, SurfaceSchema,
        };
        let text = |value: &str| NonEmptyText::try_new(value).unwrap();
        let tool = |server: &str, name: &str, read_only| SurfaceMcpTool {
            id: SurfaceCatalogEntryId::try_new(format!("mcp-tool:mcp__{server}__{name}")).unwrap(),
            server: text(server),
            name: text(name),
            schema_name: text(&format!("mcp__{server}__{name}")),
            description: None,
            input_schema: SurfaceSchema::Boolean {
                title: None,
                description: None,
            },
            read_only,
        };
        let listed = |name: &str, status| SurfaceMcpServer {
            name: text(name),
            status,
            prompts_error: None,
        };
        let mut snapshot = goal_projection_snapshot();
        snapshot.mcp_catalog.servers = vec![
            listed("docs", SurfaceMcpServerStatus::Ready),
            listed(
                "github",
                SurfaceMcpServerStatus::Failed {
                    message: DisplayText::new("connection refused"),
                },
            ),
            listed("linear", SurfaceMcpServerStatus::NeedsLogin),
            listed("archive", SurfaceMcpServerStatus::Disabled),
            listed("slow", SurfaceMcpServerStatus::Starting),
            SurfaceMcpServer {
                prompts_error: Some(DisplayText::new("MCP error -32603: index rebuilding")),
                ..listed("wiki", SurfaceMcpServerStatus::Ready)
            },
        ];
        snapshot.mcp_catalog.tools = vec![
            tool("docs", "search", true),
            tool("docs", "write_page", false),
        ];
        snapshot.mcp_catalog.prompts = vec![SurfaceMcpPrompt {
            server: text("docs"),
            name: text("summarize"),
            description: Some(DisplayText::new("Summarize a page")),
            arguments: vec![
                SurfaceMcpPromptArgument {
                    name: text("page"),
                    description: None,
                    required: true,
                },
                SurfaceMcpPromptArgument {
                    name: text("style"),
                    description: Some(DisplayText::new("How to write it")),
                    required: false,
                },
            ],
        }];
        let (event_tx, _event_rx) = crossbeam_channel::unbounded();
        let mut state = AppState::new(
            event_tx,
            "0.0.0-test".to_string(),
            "mock".to_string(),
            "/tmp".to_string(),
        );

        state.update(TuiEvent::SurfaceProjectionSynced(Box::new(
            SurfaceProjectionState::from_surface_snapshot(&snapshot),
        )));

        let server = |name: &str, status| McpServerView {
            name: name.to_string(),
            status,
            prompts_error: None,
        };
        assert_eq!(
            state.mcp_catalog,
            McpCatalogView {
                attachment_configs: None,
                servers: vec![
                    server("docs", McpServerStatusView::Connected),
                    server(
                        "github",
                        McpServerStatusView::Failed("connection refused".to_string()),
                    ),
                    server("linear", McpServerStatusView::NeedsLogin),
                    server("archive", McpServerStatusView::Disabled),
                    server("slow", McpServerStatusView::Starting),
                    McpServerView {
                        prompts_error: Some("MCP error -32603: index rebuilding".to_string()),
                        ..server("wiki", McpServerStatusView::Connected)
                    },
                ],
                tools: vec![
                    McpToolView {
                        server: "docs".to_string(),
                        name: "search".to_string(),
                        rule_name: "mcp__docs__search".to_string(),
                        read_only: true,
                    },
                    McpToolView {
                        server: "docs".to_string(),
                        name: "write_page".to_string(),
                        rule_name: "mcp__docs__write_page".to_string(),
                        read_only: false,
                    },
                ],
                prompts: vec![McpPromptView {
                    server: "docs".to_string(),
                    name: "summarize".to_string(),
                    description: Some("Summarize a page".to_string()),
                    arguments: vec![("page".to_string(), true), ("style".to_string(), false)],
                }],
            }
        );
    }

    #[test]
    fn surface_session_projection_does_not_invent_ephemeral_session_id() {
        let mut snapshot = goal_projection_snapshot();
        snapshot.thread.persistence = ThreadPersistence::EphemeralNonCataloguedOneShot {
            close_after: orca_runtime::surface::FirstOperationCompletionPolicy::Terminal,
        };
        snapshot.thread.title = DisplayText::new("Ephemeral investigation");
        let projection = SurfaceProjectionState::from_surface_snapshot(&snapshot);
        let (event_tx, _event_rx) = crossbeam_channel::unbounded();
        let mut state = AppState::new(
            event_tx,
            "0.0.0-test".to_string(),
            "mock".to_string(),
            "/tmp".to_string(),
        );

        state.update(TuiEvent::SurfaceProjectionSynced(Box::new(projection)));

        assert_eq!(
            state.current_session_title(),
            Some("Ephemeral investigation")
        );
        assert!(
            state.current_session_id().is_none(),
            "ephemeral runtime threads are not resumable sessions"
        );
    }

    #[test]
    fn typed_goal_projection_creation_update_and_removal_end_in_one_snapshot() {
        let snapshot = goal_projection_snapshot();
        let mut projection = TuiSurfaceProjection::from_surface_snapshot(&snapshot);
        let goal = goal_projection_goal();
        let created_receipt = SurfaceGoalStoreReceipt {
            goal_id: goal.goal_id.clone(),
            goal_revision: goal.goal_revision,
            objective_revision: goal.objective_revision,
            catalog_revision: goal.catalog_revision,
            goal_owner_epoch: goal.goal_owner_epoch,
            row_state: SurfaceGoalReceiptState::Present {
                state: goal.state.clone(),
                current_run: None,
            },
            store_commit_id: SurfaceCommitId::try_from_bytes(uuid_v7_bytes(20)).unwrap(),
            receipt_digest: Sha256Digest::new([20; 32]),
        };
        let created_batch = goal_projection_batch(
            &projection,
            21,
            created_receipt,
            GoalPatch::Created { goal: goal.clone() },
        );
        let created_events = projection
            .project_typed_batch(&created_batch)
            .expect("project Goal creation");
        assert_single_goal_projection(
            &projection,
            &created_batch,
            &created_events,
            GoalProjectionPresentation::Updated,
        );

        let mut edited_goal = goal.clone();
        edited_goal.goal_revision = GoalRevision::try_new(2).unwrap();
        edited_goal.objective = NonEmptyText::try_new("project the edited Goal").unwrap();
        edited_goal.objective_revision = orca_runtime::surface::GoalObjectiveRevision::new(2);
        let edited_receipt = SurfaceGoalStoreReceipt {
            goal_id: edited_goal.goal_id.clone(),
            goal_revision: edited_goal.goal_revision,
            objective_revision: edited_goal.objective_revision,
            catalog_revision: edited_goal.catalog_revision,
            goal_owner_epoch: edited_goal.goal_owner_epoch,
            row_state: SurfaceGoalReceiptState::Present {
                state: edited_goal.state.clone(),
                current_run: None,
            },
            store_commit_id: SurfaceCommitId::try_from_bytes(uuid_v7_bytes(22)).unwrap(),
            receipt_digest: Sha256Digest::new([22; 32]),
        };
        let edited_batch = goal_projection_batch(
            &projection,
            23,
            edited_receipt,
            GoalPatch::Edited {
                goal_id: edited_goal.goal_id.clone(),
                previous_revision: GoalRevision::try_new(1).unwrap(),
                goal: edited_goal.clone(),
            },
        );
        let edited_events = projection
            .project_typed_batch(&edited_batch)
            .expect("project Goal edit");
        assert_single_goal_projection(
            &projection,
            &edited_batch,
            &edited_events,
            GoalProjectionPresentation::Updated,
        );

        let tombstone_revision = GoalRevision::try_new(3).unwrap();
        let removed_receipt = SurfaceGoalStoreReceipt {
            goal_id: edited_goal.goal_id.clone(),
            goal_revision: tombstone_revision,
            objective_revision: edited_goal.objective_revision,
            catalog_revision: GoalCatalogRevision::try_new(2).unwrap(),
            goal_owner_epoch: edited_goal.goal_owner_epoch,
            row_state: SurfaceGoalReceiptState::Removed { tombstone_revision },
            store_commit_id: SurfaceCommitId::try_from_bytes(uuid_v7_bytes(24)).unwrap(),
            receipt_digest: Sha256Digest::new([24; 32]),
        };
        let removed_batch = goal_projection_batch(
            &projection,
            25,
            removed_receipt,
            GoalPatch::Removed {
                goal_id: edited_goal.goal_id,
                previous_revision: GoalRevision::try_new(2).unwrap(),
                tombstone_revision,
            },
        );
        let removed_events = projection
            .project_typed_batch(&removed_batch)
            .expect("project Goal removal");
        assert_single_goal_projection(
            &projection,
            &removed_batch,
            &removed_events,
            GoalProjectionPresentation::Cleared,
        );
        assert!(
            projection
                .reducer_state
                .as_ref()
                .expect("Goal projection reducer state")
                .snapshot()
                .goal
                .is_none()
        );
    }

    #[test]
    fn typed_goal_projection_without_reducer_rejects_before_goal_mutation() {
        let before = cursor(0, 1);
        let mut projection = TuiSurfaceProjection::from_snapshot(before.clone(), &[]);
        let goal = goal_projection_goal();
        let receipt = SurfaceGoalStoreReceipt {
            goal_id: goal.goal_id.clone(),
            goal_revision: goal.goal_revision,
            objective_revision: goal.objective_revision,
            catalog_revision: goal.catalog_revision,
            goal_owner_epoch: goal.goal_owner_epoch,
            row_state: SurfaceGoalReceiptState::Present {
                state: goal.state.clone(),
                current_run: None,
            },
            store_commit_id: SurfaceCommitId::try_from_bytes(uuid_v7_bytes(30)).unwrap(),
            receipt_digest: Sha256Digest::new([30; 32]),
        };
        let batch = goal_projection_batch(&projection, 31, receipt, GoalPatch::Created { goal });

        assert!(matches!(
            projection.project_typed_batch(&batch),
            Err(SurfaceProjectionError::MissingReducerSnapshot)
        ));
        assert_eq!(projection.cursor(), &before);
        assert!(projection.goal.is_none());
    }

    fn completed_tool_view(
        id: &str,
        name: &str,
        target: &str,
        file_change: Option<orca_runtime::surface::SurfaceFileChange>,
    ) -> orca_runtime::surface::SurfaceToolView {
        let terminal = orca_runtime::surface::SurfaceToolTerminal {
            kind: SurfaceToolResultKind::Success,
            source: orca_runtime::surface::ToolTerminalSource::Observed,
            invocation_started: orca_runtime::surface::ToolInvocationStarted::Yes,
        };
        orca_runtime::surface::SurfaceToolView {
            request: orca_runtime::surface::SurfaceToolRequest {
                tool_call_id: orca_runtime::surface::SurfaceToolCallId::try_new(id).unwrap(),
                source_response_id: None,
                turn_id: SurfaceTurnId::new(),
                name: NonEmptyText::try_new(name).unwrap(),
                action: orca_runtime::surface::SurfaceToolAction::Write,
                target: Some(DisplayText::new(target)),
                raw_arguments: DisplayText::new("{}"),
                arguments_digest: Sha256Digest::digest("{}"),
            },
            state: orca_runtime::surface::SurfaceToolViewState::Completed,
            invocation_started: None,
            arguments_bytes: orca_runtime::surface::ByteCount::new(2),
            output_bytes: orca_runtime::surface::ByteCount::new(0),
            streamed_output: DisplayText::new(""),
            streamed_output_truncated: false,
            result: Some(orca_runtime::surface::SurfaceToolResult {
                tool_call_id: orca_runtime::surface::SurfaceToolCallId::try_new(id).unwrap(),
                name: NonEmptyText::try_new(name).unwrap(),
                terminal,
                output: Some(DisplayText::new("done")),
                error: None,
                exit_code: None,
                truncated: false,
                file_change,
            }),
            capability_calls: Vec::new(),
            terminal_leases: Vec::new(),
        }
    }

    fn tool_request_events(name: &str, raw_arguments: &str) -> Vec<TuiEvent> {
        tool_request_with_target_events(name, raw_arguments, None)
    }

    fn tool_request_with_target_events(
        name: &str,
        raw_arguments: &str,
        target: Option<&str>,
    ) -> Vec<TuiEvent> {
        tool_patch_events(ToolPatch::Requested {
            request: orca_runtime::surface::SurfaceToolRequest {
                tool_call_id: orca_runtime::surface::SurfaceToolCallId::try_new("call-1").unwrap(),
                source_response_id: None,
                turn_id: SurfaceTurnId::new(),
                name: NonEmptyText::try_new(name).unwrap(),
                action: orca_runtime::surface::SurfaceToolAction::Read,
                target: target.map(DisplayText::new),
                raw_arguments: DisplayText::new(raw_arguments),
                arguments_digest: Sha256Digest::digest(raw_arguments),
            },
        })
    }

    /// What one recorded tool patch is projected as.
    fn tool_patch_events(patch: ToolPatch) -> Vec<TuiEvent> {
        let before = cursor(0, 1);
        let commit_class = CommitClass::Recorded {
            thread_owner_epoch: ThreadOwnerEpoch::new(1),
            durable_revision: DurableRevision::try_new(2).unwrap(),
            commit_id: SurfaceCommitId::try_from_bytes(uuid_v7_bytes(61)).unwrap(),
        };
        let event = SurfaceEventEnvelope {
            ordinal: 0,
            event_id: SurfaceEventId::try_from_bytes(uuid_v7_bytes(62)).unwrap(),
            commit_class: commit_class.clone(),
            scope: SurfaceScope::Generation {
                fence: operation_fence(63),
            },
            event: SurfaceEvent::Tool(patch),
        };
        let batch = SurfaceCommitBatch {
            cursor_before: before.clone(),
            cursor_after: SurfaceCursor {
                next_seq: SequenceNumber::new(1),
                source_revision: CursorSourceRevision::Recorded {
                    durable_revision: DurableRevision::try_new(2).unwrap(),
                },
                ..before.clone()
            },
            commit_class,
            event_count: 1,
            batch_digest: Sha256Digest::new([0; 32]),
            events: NonEmptyVec::try_new(vec![event]).unwrap(),
        };
        TuiSurfaceProjection::from_snapshot(before, &[])
            .reduce_typed_batch(&batch)
            .unwrap()
    }

    #[test]
    fn a_run_script_request_projects_its_script_after_the_request() {
        let events = tool_request_events("run_script", r#"{"script":"return 1;"}"#);

        assert!(
            matches!(
                events.as_slice(),
                [
                    TuiEvent::ToolRequested { id, name, .. },
                    TuiEvent::ToolScript { id: script_id, script },
                ] if id == "call-1" && name == "run_script" && script_id == "call-1"
                    && script == "return 1;"
            ),
            "{events:?}"
        );
    }

    #[test]
    fn a_request_for_another_tool_projects_no_script() {
        let events = tool_request_events("read_file", r#"{"script":"return 1;"}"#);

        assert!(
            matches!(events.as_slice(), [TuiEvent::ToolRequested { .. }]),
            "{events:?}"
        );
    }

    #[test]
    fn a_run_script_request_whose_arguments_are_not_json_projects_no_script() {
        let events = tool_request_events("run_script", "not json");

        assert!(
            matches!(events.as_slice(), [TuiEvent::ToolRequested { .. }]),
            "{events:?}"
        );
    }

    #[test]
    fn a_resumed_tool_row_keeps_its_name_target_and_diff() {
        let diff = "--- a/billing/pages.py\n+++ b/billing/pages.py\n-a\n+b\n";
        let tools = vec![completed_tool_view(
            "call-edit",
            "edit",
            "billing/pages.py",
            Some(orca_runtime::surface::SurfaceFileChange::UnifiedDiff {
                path: CanonicalPath::try_new(std::env::temp_dir().join("billing").join("pages.py"))
                    .unwrap(),
                text: DisplayText::new(diff),
                digest: Sha256Digest::digest(diff),
            }),
        )];
        let items = vec![SurfaceItem::ToolResultMessage {
            id: SurfaceItemId::new(),
            turn_id: SurfaceTurnId::new(),
            tool_call_id: orca_runtime::surface::SurfaceToolCallId::try_new("call-edit").unwrap(),
            content: DisplayText::new("edited billing/pages.py"),
            terminal: tools[0].result.as_ref().unwrap().terminal.clone(),
            pinned: false,
        }];

        let messages = history_messages_from_surface_items(&items, &tools);

        assert!(
            matches!(
                messages.as_slice(),
                [crate::transcript_state::ChatMessage::ToolCall { name, target, diff: Some(shown), .. }]
                    if name == "edit"
                        && target.as_deref() == Some("billing/pages.py")
                        && shown == diff
            ),
            "got {messages:?}"
        );
    }

    /// The row a snapshot holding one finished call of `name` is rebuilt as.
    fn rebuilt_tool_row(
        name: &str,
        target: Option<&str>,
        raw_arguments: &str,
        kind: SurfaceToolResultKind,
        content: &str,
    ) -> crate::transcript_state::ChatMessage {
        rebuilt_tool_row_that_wrote(name, target, raw_arguments, kind, content, "")
    }

    #[test]
    fn alarm_and_schedule_rows_describe_arguments_in_live_surface_requests_and_surface_replay() {
        use crate::transcript_state::ChatMessage;

        let alarms = crate::test_support::ALARM_ROW_CASES
            .iter()
            .map(|&(arguments, expected)| ("alarm", arguments, expected));
        for (tool, arguments, expected) in
            alarms.chain(crate::test_support::SCHEDULE_ROW_CASES.iter().copied())
        {
            let expected = expected.or(Some(tool));
            let events = tool_request_with_target_events(tool, arguments, Some(tool));
            assert!(
                matches!(&events[0], TuiEvent::ToolRequested { name, target, .. }
                if name == tool && target.as_deref() == expected),
                "live: {arguments} {events:?}"
            );
            let rebuilt = rebuilt_tool_row(
                tool,
                Some(tool),
                arguments,
                SurfaceToolResultKind::Success,
                "ok",
            );
            assert!(
                matches!(&rebuilt, ChatMessage::ToolCall { name, target, .. }
                if name == tool && target.as_deref() == expected),
                "replay: {arguments} {rebuilt:?}"
            );
        }
    }

    #[test]
    fn alarm_keeps_its_name_and_refusal_in_live_and_rebuilt_rows() {
        use crate::transcript_state::ChatMessage;
        use crate::types::AppState;

        let args = r#"{"action":"list"}"#;
        let refusal = "Alarms are available only in the main conversation of the terminal UI.";
        let (tx, _rx) = crossbeam_channel::unbounded();
        let mut state = AppState::new(tx, "test".into(), "mock".into(), "/tmp".into());
        let mut result = completed_tool_view("call-1", "alarm", "", None)
            .result
            .unwrap();
        result.terminal.kind = SurfaceToolResultKind::Failed;
        result.output = None;
        result.error = Some(DisplayText::new(refusal));
        for event in tool_request_events("alarm", args)
            .into_iter()
            .chain(tool_patch_events(ToolPatch::Completed { result }))
        {
            state.update(event);
        }
        let live = state.transcript.messages.last().expect("live tool row");
        let rebuilt = rebuilt_tool_row("alarm", None, args, SurfaceToolResultKind::Failed, refusal);
        let theme = crate::theme::Theme::named(orca_core::config::ThemeName::Dark);
        for row in [live, &rebuilt] {
            assert!(
                matches!(row, ChatMessage::ToolCall { name, status, output, .. }
                if name == "alarm" && status == "failed" && output.as_deref() == Some(refusal))
            );
            let lines = crate::ui::build_lines_for_message(row, &theme, 100, 0, true, None);
            let text = lines
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join("\n");
            assert!(text.contains("alarm"), "{text}");
            assert!(text.contains(refusal), "{text}");
        }
    }

    #[test]
    fn schedule_confirmed_and_refused_rows_read_the_same_live_and_reopened() {
        use crate::transcript_state::ChatMessage;
        use crate::types::AppState;

        let args = r#"{"action":"create","name":"Daily commit summary","prompt":"Read commits","at":{"time":"09:00"}}"#;
        for (kind, status, text) in [
            (
                SurfaceToolResultKind::Success,
                "completed",
                "Recurring task s1 \"Daily commit summary\" created. Next run: 2026-12-05 09:00.",
            ),
            (
                SurfaceToolResultKind::Failed,
                "failed",
                "The person refused this recurring task. Nothing was saved. Do not propose it again unless they ask for it.",
            ),
        ] {
            let (tx, _rx) = crossbeam_channel::unbounded();
            let mut state = AppState::new(tx, "test".into(), "mock".into(), "/tmp".into());
            let mut result = completed_tool_view("call-1", "schedule", "", None)
                .result
                .unwrap();
            result.output =
                (kind == SurfaceToolResultKind::Success).then(|| DisplayText::new(text));
            result.error = (kind == SurfaceToolResultKind::Failed).then(|| DisplayText::new(text));
            result.terminal.kind = kind;
            for event in tool_request_events("schedule", args)
                .into_iter()
                .chain(tool_patch_events(ToolPatch::Completed { result }))
            {
                state.update(event);
            }
            let live = state.transcript.messages.last().expect("live tool row");
            let rebuilt = rebuilt_tool_row("schedule", None, args, kind, text);
            let theme = crate::theme::Theme::named(orca_core::config::ThemeName::Dark);
            for row in [live, &rebuilt] {
                assert!(
                    matches!(row, ChatMessage::ToolCall { name, status: shown, output, target, .. }
                    if name == "schedule" && target.as_deref() == Some("create · Daily commit summary") && shown == status && output.as_deref() == Some(text)),
                    "{row:?}"
                );
                let frame = crate::ui::build_lines_for_message(row, &theme, 150, 0, true, None)
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join("\n");
                assert!(frame.contains("create · Daily commit summary"), "{frame}");
                assert!(frame.contains(text), "{frame}");
            }
        }
    }

    /// A row rebuilt for a tool whose record holds `streamed`, what it wrote
    /// while it ran.
    fn rebuilt_tool_row_that_wrote(
        name: &str,
        target: Option<&str>,
        raw_arguments: &str,
        kind: SurfaceToolResultKind,
        content: &str,
        streamed: &str,
    ) -> crate::transcript_state::ChatMessage {
        let mut tool = completed_tool_view("call-1", name, target.unwrap_or(""), None);
        tool.streamed_output = DisplayText::new(streamed);
        tool.request.target = target.map(DisplayText::new);
        tool.request.raw_arguments = DisplayText::new(raw_arguments);
        tool.request.arguments_digest = Sha256Digest::digest(raw_arguments);
        let result = tool.result.as_mut().unwrap();
        result.terminal.kind = kind;
        if kind == SurfaceToolResultKind::Success {
            result.output = Some(DisplayText::new(content));
        } else {
            result.output = None;
            result.error = Some(DisplayText::new(content));
        }
        let items = vec![SurfaceItem::ToolResultMessage {
            id: SurfaceItemId::new(),
            turn_id: SurfaceTurnId::new(),
            tool_call_id: orca_runtime::surface::SurfaceToolCallId::try_new("call-1").unwrap(),
            content: DisplayText::new(content),
            terminal: result.terminal.clone(),
            pinned: false,
        }];

        let mut messages = history_messages_from_surface_items(&items, &[tool]);
        assert_eq!(messages.len(), 1, "{messages:?}");
        messages.remove(0)
    }

    #[test]
    fn a_script_row_rebuilt_from_a_snapshot_shows_its_script_and_result() {
        let row = rebuilt_tool_row(
            "run_script",
            None,
            r#"{"script":"return 1;"}"#,
            SurfaceToolResultKind::Success,
            "1",
        );

        let crate::transcript_state::ChatMessage::ToolCall {
            name,
            target,
            status,
            output,
            ..
        } = row
        else {
            panic!("a tool row: {row:?}");
        };
        assert_eq!(name, "run_script");
        assert_eq!(target, None);
        assert_eq!(status, "completed");
        assert_eq!(
            output.as_deref(),
            Some(concat!(
                "Script\n 1 │ return 1;\n",
                "Calls were not recorded for this run\n",
                "Returned to the model · 1 B\n 1",
            ))
        );
    }

    #[test]
    fn a_script_row_rebuilt_from_a_snapshot_that_holds_its_calls_shows_them() {
        let row = rebuilt_tool_row_that_wrote(
            "run_script",
            None,
            r#"{"script":"return 1;"}"#,
            SurfaceToolResultKind::Success,
            "1",
            concat!(
                "  1   grep {\"pattern\":\"TODO\"} · ok · 12ms · 2.1 KiB\n",
                "          src/a.rs:3: // TODO remove\n",
                "1 tool call · 40ms\n",
            ),
        );

        let crate::transcript_state::ChatMessage::ToolCall { target, output, .. } = row else {
            panic!("a tool row: {row:?}");
        };
        assert_eq!(target.as_deref(), Some("1 tool call · 40ms"));
        assert_eq!(
            output.as_deref(),
            Some(concat!(
                "Script\n 1 │ return 1;\n",
                "Calls\n",
                "  1   grep {\"pattern\":\"TODO\"} · ok · 12ms · 2.1 KiB\n",
                "          src/a.rs:3: // TODO remove\n",
                "Returned to the model · 1 B\n 1",
            ))
        );
    }

    #[test]
    fn output_a_tools_record_holds_is_projected_with_where_it_starts() {
        let events = tool_patch_events(ToolPatch::OutputDelta {
            tool_call_id: orca_runtime::surface::SurfaceToolCallId::try_new("call-1").unwrap(),
            offset: orca_runtime::surface::ByteOffset::new(7),
            chunk: DisplayText::new("1 tool call · 40ms\n"),
        });

        assert!(
            matches!(
                events.as_slice(),
                [TuiEvent::ToolOutputAt { id, offset: 7, chunk }]
                    if id == "call-1" && chunk == "1 tool call · 40ms\n"
            ),
            "{events:?}"
        );
    }

    #[test]
    fn a_failed_script_row_rebuilt_from_a_snapshot_says_failed_and_why() {
        let row = rebuilt_tool_row(
            "run_script",
            None,
            r#"{"script":"throw new Error('boom');"}"#,
            SurfaceToolResultKind::Failed,
            "Error: boom (script.js:1:7)",
        );

        let crate::transcript_state::ChatMessage::ToolCall {
            target,
            status,
            output,
            ..
        } = row
        else {
            panic!("a tool row: {row:?}");
        };
        assert_eq!(target, None);
        assert_eq!(status, "failed");
        let output = output.expect("a body");
        assert!(output.starts_with("Script\n"), "{output}");
        assert!(
            output.ends_with("Failed\n Error: boom (script.js:1:7)"),
            "{output}"
        );
    }

    #[test]
    fn another_tools_row_rebuilt_from_a_snapshot_is_built_as_before() {
        let row = rebuilt_tool_row(
            "read_file",
            Some("src/a.rs"),
            r#"{"path":"src/a.rs","script":"return 1;"}"#,
            SurfaceToolResultKind::Success,
            "fn main() {}",
        );

        let crate::transcript_state::ChatMessage::ToolCall {
            id,
            name,
            target,
            status,
            output,
            diff,
            kind,
            expanded,
        } = row
        else {
            panic!("a tool row: {row:?}");
        };
        assert_eq!(
            (
                id.as_str(),
                name.as_str(),
                target.as_deref(),
                status.as_str()
            ),
            ("call-1", "read_file", Some("src/a.rs"), "completed")
        );
        assert_eq!(output.as_deref(), Some("fn main() {}"));
        assert_eq!((diff, kind, expanded), (None, None, false));
    }

    #[test]
    fn a_resumed_plan_sits_where_it_was_in_its_reply() {
        use crate::transcript_state::ChatMessage;
        let turn_id = SurfaceTurnId::new();
        let message = |text: &str| SurfaceItem::AssistantMessage {
            cut_short: None,
            id: SurfaceItemId::new(),
            turn_id: turn_id.clone(),
            text: DisplayText::new(text),
            pinned: false,
        };
        let plan = |offset: Option<u64>| SurfaceItem::AssistantPlan {
            id: SurfaceItemId::new(),
            turn_id: turn_id.clone(),
            text: DisplayText::new("# Plan\n- inspect\n"),
            message_offset: offset.map(orca_runtime::surface::ByteOffset::new),
            cut_short: None,
            pinned: false,
        };

        let middle = history_messages_from_surface_items(
            &[message("Preface\n\nPostscript"), plan(Some(8))],
            &[],
        );
        assert!(
            matches!(
                middle.as_slice(),
                [ChatMessage::Assistant(before), ChatMessage::ProposedPlan(_), ChatMessage::Assistant(after)]
                    if before == "Preface\n" && after == "\nPostscript"
            ),
            "{middle:?}"
        );

        let first =
            history_messages_from_surface_items(&[message("Postscript"), plan(Some(0))], &[]);
        assert!(
            matches!(
                first.as_slice(),
                [ChatMessage::ProposedPlan(_), ChatMessage::Assistant(after)] if after == "Postscript"
            ),
            "{first:?}"
        );

        // An offset the message cannot hold leaves the plan after the message.
        let unfit = history_messages_from_surface_items(&[message("Short"), plan(Some(99))], &[]);
        assert!(
            matches!(
                unfit.as_slice(),
                [ChatMessage::Assistant(text), ChatMessage::ProposedPlan(_)] if text == "Short"
            ),
            "{unfit:?}"
        );
    }

    /// The thread started this turn because background agents finished:
    /// nobody typed its prompt, so the conversation read back shows the note
    /// the turn was announced with while it ran.
    #[test]
    fn a_recorded_wake_turn_is_shown_as_its_note_not_as_a_typed_message() {
        let user = |text: &str, bytes: u8| SurfaceItem::UserMessage {
            id: SurfaceItemId::new(),
            turn_id: SurfaceTurnId::new(),
            input: SurfaceUserInputState::Pending {
                presentation: SurfaceInputPresentation::Visible {
                    text: DisplayText::new(text),
                },
                correlation_id: SurfaceInputCorrelationId::try_from_bytes(uuid_v7_bytes(bytes))
                    .unwrap(),
            },
            pinned: true,
            origin: orca_runtime::surface::SurfaceItemOrigin::UserInput,
        };
        let items = [
            user("typed by the user", 8),
            user(orca_runtime::runtime_host::CHILD_RESULTS_WAKE_PROMPT, 9),
        ];

        let messages = history_messages_from_surface_items(&items, &[]);
        assert!(
            matches!(
                messages.as_slice(),
                [crate::transcript_state::ChatMessage::User(typed), crate::transcript_state::ChatMessage::System { text, expanded: false }]
                    if typed == "typed by the user"
                        && text == "Background agents finished; continuing with their results."
            ),
            "{messages:?}"
        );
    }

    #[test]
    fn a_rebuilt_alarm_wake_shows_the_same_row_as_the_live_one() {
        use orca_runtime::runtime_host::{ALARM_WAKE_PROMPT, RuntimeWake};

        let mut snapshot = goal_projection_snapshot();
        snapshot.items = vec![SurfaceItem::UserMessage {
            id: SurfaceItemId::new(),
            turn_id: SurfaceTurnId::new(),
            input: SurfaceUserInputState::Pending {
                presentation: SurfaceInputPresentation::Visible {
                    text: DisplayText::new(ALARM_WAKE_PROMPT),
                },
                correlation_id: SurfaceInputCorrelationId::try_from_bytes(uuid_v7_bytes(9))
                    .unwrap(),
            },
            pinned: true,
            origin: orca_runtime::surface::SurfaceItemOrigin::UserInput,
        }];
        let mut rebuilt = kept_reply_test_state();
        for message in history_messages_from_surface_snapshot(&snapshot) {
            rebuilt.push_message(message);
        }
        let mut live = kept_reply_test_state();
        live.update(TuiEvent::RuntimeTurnStarted {
            turn_id: "wake".into(),
            wake: Some(RuntimeWake::Alarm),
        });
        let alarm_rows = |state: &mut crate::types::AppState| {
            crate::test_support::frame_string(state, 120, 40)
                .lines()
                .filter(|line| {
                    line.contains("Alarm due")
                        || line.contains("Background agents finished")
                        || line.contains(ALARM_WAKE_PROMPT)
                })
                .map(|line| line.trim_end().to_owned())
                .collect::<Vec<_>>()
        };
        assert_eq!(alarm_rows(&mut live), ["    ℹ Alarm due"]);
        assert_eq!(alarm_rows(&mut rebuilt), alarm_rows(&mut live));
        assert_eq!(rebuilt.transcript.messages.len(), 1);
    }

    /// A turn that went on after a reply holds two responses with nothing
    /// between them; each keeps its own reasoning above its own reply.
    #[test]
    fn a_later_responses_reasoning_stays_below_the_reply_before_it() {
        let turn_id = SurfaceTurnId::new();
        let reply = |text: &str| SurfaceItem::AssistantMessage {
            cut_short: None,
            id: SurfaceItemId::new(),
            turn_id: turn_id.clone(),
            text: DisplayText::new(text),
            pinned: false,
        };
        let reasoning = |text: &str| SurfaceItem::AssistantReasoning {
            id: SurfaceItemId::new(),
            turn_id: turn_id.clone(),
            summary: DisplayText::new(""),
            content: DisplayText::new(text),
            pinned: false,
        };
        // As recorded: a reply without reasoning, then a response whose reply
        // is recorded before its reasoning.
        let items = [
            reply("LAUNCHED"),
            reply("the agent said PONG"),
            reasoning("the agent finished"),
        ];

        let messages = history_messages_from_surface_items(&items, &[]);
        assert!(
            matches!(
                messages.as_slice(),
                [
                    crate::transcript_state::ChatMessage::Assistant(first),
                    crate::transcript_state::ChatMessage::Reasoning { text, .. },
                    crate::transcript_state::ChatMessage::Assistant(second),
                ] if first == "LAUNCHED" && text == "the agent finished" && second == "the agent said PONG"
            ),
            "{messages:?}"
        );
    }

    #[test]
    fn typed_history_projection_preserves_visible_items_and_redacts_secrets() {
        let turn_id = SurfaceTurnId::new();
        let items = vec![
            SurfaceItem::UserMessage {
                id: SurfaceItemId::new(),
                turn_id: turn_id.clone(),
                input: SurfaceUserInputState::Pending {
                    presentation: SurfaceInputPresentation::Visible {
                        text: DisplayText::new("visible prompt"),
                    },
                    correlation_id: SurfaceInputCorrelationId::try_from_bytes(uuid_v7_bytes(8))
                        .unwrap(),
                },
                pinned: false,
                origin: orca_runtime::surface::SurfaceItemOrigin::UserInput,
            },
            SurfaceItem::UserMessage {
                id: SurfaceItemId::new(),
                turn_id: turn_id.clone(),
                input: SurfaceUserInputState::Pending {
                    presentation: SurfaceInputPresentation::Redacted,
                    correlation_id: SurfaceInputCorrelationId::try_from_bytes(uuid_v7_bytes(9))
                        .unwrap(),
                },
                pinned: false,
                origin: orca_runtime::surface::SurfaceItemOrigin::UserInput,
            },
            SurfaceItem::SystemMessage {
                id: SurfaceItemId::new(),
                content: DisplayText::new("system"),
                pinned: false,
                origin: orca_runtime::surface::SurfaceItemOrigin::RuntimeContext,
            },
            SurfaceItem::AssistantMessage {
                cut_short: None,
                id: SurfaceItemId::new(),
                turn_id: turn_id.clone(),
                text: DisplayText::new("answer"),
                pinned: false,
            },
            SurfaceItem::AssistantReasoning {
                id: SurfaceItemId::new(),
                turn_id: turn_id.clone(),
                summary: DisplayText::new("summary"),
                content: DisplayText::new("reasoning"),
                pinned: false,
            },
            SurfaceItem::AssistantPlan {
                id: SurfaceItemId::new(),
                turn_id,
                text: DisplayText::new("plan"),
                message_offset: None,
                cut_short: None,
                pinned: false,
            },
        ];

        let messages = history_messages_from_surface_items(&items, &[]);
        assert!(matches!(
            messages.as_slice(),
            [
                crate::transcript_state::ChatMessage::User(prompt),
                crate::transcript_state::ChatMessage::System { text: system, .. },
                crate::transcript_state::ChatMessage::Reasoning { text: reasoning, .. },
                crate::transcript_state::ChatMessage::Assistant(answer),
                crate::transcript_state::ChatMessage::ProposedPlan(plan),
            ] if prompt == "visible prompt"
                && system == "system"
                && answer == "answer"
                && reasoning == "reasoning"
                && plan == "plan"
        ));
    }

    #[test]
    fn typed_assistant_delta_projects_only_after_stream_identity_is_known() {
        let before = cursor(0, 1);
        let stream_id = SurfaceStreamId::try_from_bytes(uuid_v7_bytes(3)).unwrap();
        let commit_class = CommitClass::Recorded {
            thread_owner_epoch: orca_runtime::surface::ThreadOwnerEpoch::new(1),
            durable_revision: DurableRevision::try_new(2).unwrap(),
            commit_id: SurfaceCommitId::try_from_bytes(uuid_v7_bytes(4)).unwrap(),
        };
        let after = SurfaceCursor {
            next_seq: SequenceNumber::new(1),
            source_revision: CursorSourceRevision::Recorded {
                durable_revision: DurableRevision::try_new(2).unwrap(),
            },
            ..before.clone()
        };
        let event = SurfaceEventEnvelope {
            ordinal: 0,
            event_id: SurfaceEventId::try_from_bytes(uuid_v7_bytes(5)).unwrap(),
            commit_class: commit_class.clone(),
            scope: SurfaceScope::Thread,
            event: SurfaceEvent::Assistant(AssistantPatch::Delta {
                stream_id: stream_id.clone(),
                offset: ByteOffset::new(0),
                text: DisplayText::new("hello"),
            }),
        };
        let batch = SurfaceCommitBatch {
            cursor_before: before.clone(),
            cursor_after: after,
            commit_class,
            event_count: 1,
            batch_digest: Sha256Digest::new([0; 32]),
            events: NonEmptyVec::try_new(vec![event]).unwrap(),
        };
        let mut projection = TuiSurfaceProjection::from_snapshot(before, &[]);

        assert!(matches!(
            projection.reduce_typed_batch(&batch),
            Err(SurfaceProjectionError::UnknownAssistantStream { stream_id: observed })
                if observed == stream_id
        ));
    }

    #[test]
    fn an_interrupted_reply_stays_on_screen() {
        assert_kept_reply_frame(
            orca_core::conversation::CutShort::Interrupted,
            "(interrupted)",
        );
    }

    #[test]
    fn a_reply_stopped_at_the_output_limit_stays_on_screen() {
        assert_kept_reply_frame(
            orca_core::conversation::CutShort::OutputLimit,
            "(stopped at the output limit)",
        );
    }

    fn assert_kept_reply_frame(reason: orca_core::conversation::CutShort, marker: &str) {
        let before = cursor(0, 1);
        let fence = operation_fence(12);
        let turn_id = SurfaceTurnId::new();
        let item_id = SurfaceItemId::new();
        let stream = SurfaceAssistantStream {
            stream_id: SurfaceStreamId::try_from_bytes(uuid_v7_bytes(14)).unwrap(),
            fence: fence.clone(),
            turn_id: turn_id.clone(),
            item_id: item_id.clone(),
            channel: AssistantChannel::Message,
            next_offset: ByteOffset::new(6),
            text: DisplayText::new("answer"),
            state: SurfaceAssistantStreamState::Open,
        };
        let mut event = response_completed_event_envelope(
            &fence,
            &turn_id,
            None,
            Some((item_id, "answer")),
            12,
        );
        let SurfaceEvent::Assistant(AssistantPatch::ResponseCompleted { response }) = event.event
        else {
            unreachable!()
        };
        event.event = SurfaceEvent::Assistant(AssistantPatch::ResponseKept { response, reason });
        let batch = commit_batch_with_events(before.clone(), cursor(1, 2), vec![event], 17);
        let mut projection = TuiSurfaceProjection::from_snapshot(before, &[stream]);
        let mut state = kept_reply_test_state();
        state.update(TuiEvent::MessageDelta("answer".to_string()));
        for event in projection.reduce_typed_batch(&batch).unwrap() {
            state.update(event);
        }
        assert_kept_lines(&mut state, marker);
    }

    #[test]
    fn a_kept_reply_survives_resume() {
        let mut snapshot = goal_projection_snapshot();
        snapshot.items = vec![SurfaceItem::AssistantMessage {
            id: SurfaceItemId::new(),
            turn_id: SurfaceTurnId::new(),
            text: DisplayText::new("answer"),
            cut_short: Some(orca_core::conversation::CutShort::Interrupted),
            pinned: false,
        }];
        let recorded = serde_json::to_vec(&snapshot.items).unwrap();
        snapshot.items = serde_json::from_slice(&recorded).unwrap();
        let mut state = kept_reply_test_state();
        for message in history_messages_from_surface_snapshot(&snapshot) {
            state.push_message(message);
        }
        assert_kept_lines(&mut state, "(interrupted)");
    }

    #[test]
    fn a_kept_plan_only_reply_survives_resume() {
        let mut snapshot = goal_projection_snapshot();
        snapshot.items = serde_json::from_value(serde_json::json!([{"AssistantPlan": {
            "id": SurfaceItemId::new(), "turn_id": SurfaceTurnId::new(), "text": "answer", "cut_short": "interrupted", "pinned": false
        }}])).unwrap();
        let mut state = kept_reply_test_state();
        for message in history_messages_from_surface_snapshot(&snapshot) {
            state.push_message(message);
        }
        assert_kept_lines(&mut state, "(interrupted)");
    }

    fn kept_reply_test_state() -> AppState {
        let (tx, _rx) = crossbeam_channel::unbounded();
        AppState::new(
            tx,
            "test".into(),
            "mock".into(),
            std::env::temp_dir().display().to_string(),
        )
    }

    fn assert_kept_lines(state: &mut AppState, marker: &str) {
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(60, 8)).unwrap();
        let theme = crate::theme::Theme::named(orca_core::config::ThemeName::Dark);
        terminal
            .draw(|frame| crate::ui::render_live_messages(frame, frame.area(), state, &theme))
            .unwrap();
        let buffer = terminal.backend().buffer();
        let text = buffer
            .content
            .chunks(60)
            .map(|row| row.iter().map(|cell| cell.symbol()).collect::<String>())
            .collect::<Vec<_>>();
        let answer = text
            .iter()
            .position(|line| line.contains("answer"))
            .expect("visible answer");
        let cutoff = text
            .iter()
            .position(|line| line.contains(marker))
            .unwrap_or_else(|| panic!("missing {marker} in {text:?}"));
        assert!(cutoff > answer);
        let column = text[cutoff].find(marker).unwrap();
        assert_eq!(
            buffer[(column as u16, cutoff as u16)].fg,
            theme.dim_style().fg.unwrap()
        );
    }

    #[test]
    fn completed_response_does_not_reproject_identical_streamed_content() {
        let before = cursor(0, 1);
        let fence = operation_fence(12);
        let turn_id = SurfaceTurnId::new();
        let reasoning_item_id = SurfaceItemId::new();
        let message_item_id = SurfaceItemId::new();
        let reasoning_stream = SurfaceAssistantStream {
            stream_id: SurfaceStreamId::try_from_bytes(uuid_v7_bytes(13))
                .expect("reasoning stream id"),
            fence: fence.clone(),
            turn_id: turn_id.clone(),
            item_id: reasoning_item_id.clone(),
            channel: AssistantChannel::Reasoning,
            next_offset: ByteOffset::new(6),
            text: DisplayText::new("reason"),
            state: SurfaceAssistantStreamState::Open,
        };
        let message_stream = SurfaceAssistantStream {
            stream_id: SurfaceStreamId::try_from_bytes(uuid_v7_bytes(14))
                .expect("message stream id"),
            fence: fence.clone(),
            turn_id: turn_id.clone(),
            item_id: message_item_id.clone(),
            channel: AssistantChannel::Message,
            next_offset: ByteOffset::new(6),
            text: DisplayText::new("answer"),
            state: SurfaceAssistantStreamState::Open,
        };
        let commit_class = CommitClass::Recorded {
            thread_owner_epoch: ThreadOwnerEpoch::new(1),
            durable_revision: DurableRevision::try_new(2).unwrap(),
            commit_id: SurfaceCommitId::try_from_bytes(uuid_v7_bytes(15)).unwrap(),
        };
        let event = SurfaceEventEnvelope {
            ordinal: 0,
            event_id: SurfaceEventId::try_from_bytes(uuid_v7_bytes(16)).unwrap(),
            commit_class: commit_class.clone(),
            scope: SurfaceScope::Generation { fence },
            event: SurfaceEvent::Assistant(AssistantPatch::ResponseCompleted {
                response: SurfaceCompletedModelResponse {
                    response_id: UuidV7::try_from_bytes(uuid_v7_bytes(17)).unwrap(),
                    turn_id: turn_id.clone(),
                    message_item: Some(SurfaceAssistantMessageItem {
                        id: message_item_id,
                        turn_id: turn_id.clone(),
                        text: DisplayText::new("answer"),
                        pinned: false,
                    }),
                    reasoning_item: Some(SurfaceAssistantReasoningItem {
                        id: reasoning_item_id,
                        turn_id,
                        summary: DisplayText::new(""),
                        content: DisplayText::new("reason"),
                        pinned: false,
                    }),
                    plan_item: None,
                    tool_calls: Vec::new(),
                },
            }),
        };
        let batch = SurfaceCommitBatch {
            cursor_before: before.clone(),
            cursor_after: SurfaceCursor {
                next_seq: SequenceNumber::new(1),
                source_revision: CursorSourceRevision::Recorded {
                    durable_revision: DurableRevision::try_new(2).unwrap(),
                },
                ..before.clone()
            },
            commit_class,
            event_count: 1,
            batch_digest: Sha256Digest::new([0; 32]),
            events: NonEmptyVec::try_new(vec![event]).unwrap(),
        };
        let mut projection =
            TuiSurfaceProjection::from_snapshot(before, &[reasoning_stream, message_stream]);

        let mut state = kept_reply_test_state();
        state.update(TuiEvent::MessageDelta("answer".into()));
        state.update(TuiEvent::Delivery(crate::test_support::delivery(
            "report",
            "Daily report",
            None,
        )));
        for event in projection.reduce_typed_batch(&batch).unwrap() {
            state.update(event);
        }
        assert!(matches!(
            state.transcript.messages.as_slice(),
            [crate::transcript_state::ChatMessage::Assistant(text), crate::transcript_state::ChatMessage::Delivery(delivery)]
                if text == "answer" && delivery.id == "report"
        ));
        assert!(
            projection
                .assistant_streams
                .values()
                .all(|stream| stream.state == SurfaceAssistantStreamState::Completed)
        );
    }

    #[test]
    fn a_completed_response_that_replaces_the_streamed_one_keeps_its_plan() {
        let before = cursor(0, 1);
        let fence = operation_fence(52);
        let turn_id = SurfaceTurnId::new();
        // Nothing was streamed for this response, so the completed one is
        // projected in full.
        let commit_class = CommitClass::Recorded {
            thread_owner_epoch: ThreadOwnerEpoch::new(1),
            durable_revision: DurableRevision::try_new(2).unwrap(),
            commit_id: SurfaceCommitId::try_from_bytes(uuid_v7_bytes(53)).unwrap(),
        };
        let event = SurfaceEventEnvelope {
            ordinal: 0,
            event_id: SurfaceEventId::try_from_bytes(uuid_v7_bytes(54)).unwrap(),
            commit_class: commit_class.clone(),
            scope: SurfaceScope::Generation { fence },
            event: SurfaceEvent::Assistant(AssistantPatch::ResponseCompleted {
                response: SurfaceCompletedModelResponse {
                    response_id: UuidV7::try_from_bytes(uuid_v7_bytes(55)).unwrap(),
                    turn_id: turn_id.clone(),
                    message_item: Some(SurfaceAssistantMessageItem {
                        id: SurfaceItemId::new(),
                        turn_id: turn_id.clone(),
                        text: DisplayText::new("Preface"),
                        pinned: false,
                    }),
                    reasoning_item: None,
                    plan_item: Some(orca_runtime::surface::SurfaceAssistantPlanItem {
                        id: SurfaceItemId::new(),
                        turn_id,
                        text: DisplayText::new("# Plan\n- inspect\n"),
                        message_offset: None,
                        pinned: false,
                    }),
                    tool_calls: Vec::new(),
                },
            }),
        };
        let batch = SurfaceCommitBatch {
            cursor_before: before.clone(),
            cursor_after: SurfaceCursor {
                next_seq: SequenceNumber::new(1),
                source_revision: CursorSourceRevision::Recorded {
                    durable_revision: DurableRevision::try_new(2).unwrap(),
                },
                ..before.clone()
            },
            commit_class,
            event_count: 1,
            batch_digest: Sha256Digest::new([0; 32]),
            events: NonEmptyVec::try_new(vec![event]).unwrap(),
        };
        let mut projection = TuiSurfaceProjection::from_snapshot(before, &[]);

        assert!(matches!(
            projection.reduce_typed_batch(&batch).unwrap().as_slice(),
            [
                TuiEvent::AssistantResponseCompleted(Some(message), None),
                TuiEvent::ProposedPlanDelta(plan),
                TuiEvent::AssistantStreamClosed,
            ] if message == "Preface" && plan == "# Plan\n- inspect\n"
        ));
    }

    #[test]
    fn completed_response_ignores_streams_from_earlier_responses_of_same_turn() {
        let fence = operation_fence(22);
        let turn_id = SurfaceTurnId::new();
        let earlier_reasoning_id = SurfaceItemId::new();
        let earlier_message_id = SurfaceItemId::new();
        let final_message_id = SurfaceItemId::new();
        let earlier_reasoning = SurfaceAssistantStream {
            stream_id: SurfaceStreamId::try_from_bytes(uuid_v7_bytes(23))
                .expect("earlier reasoning stream id"),
            fence: fence.clone(),
            turn_id: turn_id.clone(),
            item_id: earlier_reasoning_id.clone(),
            channel: AssistantChannel::Reasoning,
            next_offset: ByteOffset::new(7),
            text: DisplayText::new("tool round thinking"),
            state: SurfaceAssistantStreamState::Open,
        };
        let earlier_message = SurfaceAssistantStream {
            stream_id: SurfaceStreamId::try_from_bytes(uuid_v7_bytes(24))
                .expect("earlier message stream id"),
            fence: fence.clone(),
            turn_id: turn_id.clone(),
            item_id: earlier_message_id.clone(),
            channel: AssistantChannel::Message,
            next_offset: ByteOffset::new(6),
            text: DisplayText::new("checking docs"),
            state: SurfaceAssistantStreamState::Open,
        };
        let mut projection = TuiSurfaceProjection::from_snapshot(
            cursor(0, 1),
            &[earlier_reasoning, earlier_message],
        );

        // Response 1 (a tool round) completes: its streams are marked Completed
        // and remain in the projection; nothing is reprojected because the
        // response was streamed.
        let first_response = response_completed_event_envelope(
            &fence,
            &turn_id,
            Some((earlier_reasoning_id, "tool round thinking")),
            Some((earlier_message_id, "checking docs")),
            26,
        );
        let first_batch =
            commit_batch_with_events(cursor(0, 1), cursor(1, 2), vec![first_response], 2);
        assert!(matches!(
            projection
                .reduce_typed_batch(&first_batch)
                .unwrap()
                .as_slice(),
            [TuiEvent::AssistantStreamClosed]
        ));
        assert!(
            projection
                .assistant_streams
                .values()
                .all(|stream| stream.state == SurfaceAssistantStreamState::Completed)
        );

        // Response 2 (the final answer) streams a message item in the same turn
        // and then completes. Its own stream backs the item, so the full-response
        // event must not fire even though the earlier streams are still present.
        let final_message = SurfaceAssistantStream {
            stream_id: SurfaceStreamId::try_from_bytes(uuid_v7_bytes(25))
                .expect("final message stream id"),
            fence: fence.clone(),
            turn_id: turn_id.clone(),
            item_id: final_message_id.clone(),
            channel: AssistantChannel::Message,
            next_offset: ByteOffset::new(12),
            text: DisplayText::new("final answer"),
            state: SurfaceAssistantStreamState::Open,
        };
        let opened = SurfaceEventEnvelope {
            ordinal: 0,
            event_id: SurfaceEventId::try_from_bytes(uuid_v7_bytes(29)).unwrap(),
            commit_class: CommitClass::Recorded {
                thread_owner_epoch: ThreadOwnerEpoch::new(1),
                durable_revision: DurableRevision::try_new(2).unwrap(),
                commit_id: SurfaceCommitId::try_from_bytes(uuid_v7_bytes(30)).unwrap(),
            },
            scope: SurfaceScope::Generation {
                fence: fence.clone(),
            },
            event: SurfaceEvent::Assistant(AssistantPatch::StreamOpened {
                stream: final_message,
            }),
        };
        let second_response = response_completed_event_envelope(
            &fence,
            &turn_id,
            None,
            Some((final_message_id, "final answer")),
            31,
        );
        let second_batch =
            commit_batch_with_events(cursor(1, 2), cursor(2, 3), vec![opened, second_response], 3);
        assert!(matches!(
            projection
                .reduce_typed_batch(&second_batch)
                .unwrap()
                .as_slice(),
            [TuiEvent::AssistantStreamClosed]
        ));
        assert!(
            projection
                .assistant_streams
                .values()
                .all(|stream| stream.state == SurfaceAssistantStreamState::Completed)
        );
    }

    #[test]
    fn unstreamed_completed_response_still_emits_full_response_event() {
        let fence = operation_fence(42);
        let turn_id = SurfaceTurnId::new();
        let message_id = SurfaceItemId::new();
        let mut projection = TuiSurfaceProjection::from_snapshot(cursor(0, 1), &[]);

        // No stream ever backed this response's item (e.g. a resumed or cached
        // response with no deltas), so the full-response event must fire for the
        // TUI to render the completed content.
        let event = response_completed_event_envelope(
            &fence,
            &turn_id,
            None,
            Some((message_id, "completed answer")),
            43,
        );
        let batch = commit_batch_with_events(cursor(0, 1), cursor(1, 2), vec![event], 2);
        assert!(matches!(
            projection.reduce_typed_batch(&batch).unwrap().as_slice(),
            [TuiEvent::AssistantResponseCompleted(Some(message), None), TuiEvent::AssistantStreamClosed]
                if message == "completed answer"
        ));
    }

    #[test]
    fn completed_response_without_items_ignores_earlier_streams_of_same_turn() {
        let fence = operation_fence(32);
        let turn_id = SurfaceTurnId::new();
        let earlier_streams = [
            SurfaceAssistantStream {
                stream_id: SurfaceStreamId::try_from_bytes(uuid_v7_bytes(33))
                    .expect("earlier reasoning stream id"),
                fence: fence.clone(),
                turn_id: turn_id.clone(),
                item_id: SurfaceItemId::new(),
                channel: AssistantChannel::Reasoning,
                next_offset: ByteOffset::new(7),
                text: DisplayText::new("tool round thinking"),
                state: SurfaceAssistantStreamState::Completed,
            },
            SurfaceAssistantStream {
                stream_id: SurfaceStreamId::try_from_bytes(uuid_v7_bytes(34))
                    .expect("earlier message stream id"),
                fence: fence.clone(),
                turn_id: turn_id.clone(),
                item_id: SurfaceItemId::new(),
                channel: AssistantChannel::Message,
                next_offset: ByteOffset::new(6),
                text: DisplayText::new("checking docs"),
                state: SurfaceAssistantStreamState::Completed,
            },
        ];
        let event = response_completed_event_envelope(&fence, &turn_id, None, None, 36);
        let batch = commit_batch_with_events(cursor(0, 1), cursor(1, 2), vec![event], 3);
        let mut projection = TuiSurfaceProjection::from_snapshot(cursor(0, 1), &earlier_streams);

        // A response with no items has nothing to reproject, so the full-response
        // event must not fire merely because unrelated same-turn streams exist.
        assert!(projection.reduce_typed_batch(&batch).unwrap().is_empty());
    }

    #[test]
    fn surface_usage_keeps_its_service_fees_in_the_tui() {
        let usage = core_usage_totals(&orca_runtime::surface::UsageTotals {
            input_tokens: 8_000,
            output_tokens: 900,
            cache_tokens: 450,
            estimated_cost_usd_micros: 35_000,
            service: orca_runtime::surface::ServiceUsageTotals {
                cost_usd_micros: 1_725,
                deepseek_searches: 2,
                deepseek_fetches: 0,
                deepseek_ocr_pages: 1,
            },
        });
        assert_eq!(usage.estimated_cost_usd, 0.035);
        assert_eq!(usage.service.cost_usd, 0.001725);
        assert_eq!(usage.service.deepseek_searches, 2);
        assert_eq!(usage.service.deepseek_ocr_pages, 1);
    }

    #[test]
    fn typed_usage_projection_waits_for_commit_snapshot() {
        let before = cursor(0, 1);
        let commit_class = CommitClass::Recorded {
            thread_owner_epoch: ThreadOwnerEpoch::new(1),
            durable_revision: DurableRevision::try_new(2).unwrap(),
            commit_id: SurfaceCommitId::try_from_bytes(uuid_v7_bytes(4)).unwrap(),
        };
        let event = SurfaceEventEnvelope {
            ordinal: 0,
            event_id: SurfaceEventId::try_from_bytes(uuid_v7_bytes(5)).unwrap(),
            commit_class: commit_class.clone(),
            scope: SurfaceScope::Thread,
            event: SurfaceEvent::Usage(SurfaceUsageSnapshot {
                revision: UsageRevision::try_new(17).unwrap(),
                thread_total: orca_runtime::surface::UsageTotals {
                    input_tokens: 8_000,
                    output_tokens: 900,
                    cache_tokens: 450,
                    estimated_cost_usd_micros: 35_000,
                    service: Default::default(),
                },
                active_operation: None,
                goal: None,
                workflow: Vec::new(),
            }),
        };
        let batch = SurfaceCommitBatch {
            cursor_before: before.clone(),
            cursor_after: SurfaceCursor {
                next_seq: SequenceNumber::new(1),
                source_revision: CursorSourceRevision::Recorded {
                    durable_revision: DurableRevision::try_new(2).unwrap(),
                },
                ..before.clone()
            },
            commit_class,
            event_count: 1,
            batch_digest: Sha256Digest::new([0; 32]),
            events: NonEmptyVec::try_new(vec![event]).unwrap(),
        };
        let mut projection = TuiSurfaceProjection::from_snapshot(before.clone(), &[]);

        assert!(
            projection
                .reduce_typed_batch(&batch)
                .expect("valid usage batch")
                .is_empty()
        );

        let mut projection = TuiSurfaceProjection::from_snapshot(before.clone(), &[]);
        assert!(matches!(
            projection.project_typed_batch(&batch),
            Err(SurfaceProjectionError::MissingReducerSnapshot)
        ));
        assert_eq!(projection.cursor(), &before);
    }

    #[test]
    fn typed_context_projection_waits_for_commit_snapshot() {
        let before = cursor(0, 1);
        let commit_class = CommitClass::Recorded {
            thread_owner_epoch: ThreadOwnerEpoch::new(1),
            durable_revision: DurableRevision::try_new(2).unwrap(),
            commit_id: SurfaceCommitId::try_from_bytes(uuid_v7_bytes(18)).unwrap(),
        };
        let event = SurfaceEventEnvelope {
            ordinal: 0,
            event_id: SurfaceEventId::try_from_bytes(uuid_v7_bytes(19)).unwrap(),
            commit_class,
            scope: SurfaceScope::Thread,
            event: SurfaceEvent::Context(orca_runtime::surface::SurfaceContextSnapshot {
                revision: orca_runtime::surface::ContextRevision::try_new(2).unwrap(),
                window_id: orca_runtime::surface::ContextWindowId::new(),
                used_tokens: 4_096,
                limit_tokens: 128_000,
                compaction: orca_runtime::surface::CompactionState::Idle,
                fragments: Vec::new(),
                provider_replay: orca_runtime::surface::ProviderReplayHealth::None,
            }),
        };
        let after = SurfaceCursor {
            next_seq: SequenceNumber::new(1),
            source_revision: CursorSourceRevision::Recorded {
                durable_revision: DurableRevision::try_new(2).unwrap(),
            },
            ..before.clone()
        };
        let batch = commit_batch_with_events(before.clone(), after, vec![event], 20);
        let mut projection = TuiSurfaceProjection::from_snapshot(before, &[]);

        assert!(
            projection
                .reduce_typed_batch(&batch)
                .expect("valid context batch")
                .is_empty()
        );
    }

    #[test]
    fn focused_failed_terminal_projects_diagnostic_before_completion() {
        let before = cursor(0, 1);
        let operation_id = operation_fence(21).operation_id;
        let commit_class = CommitClass::Recorded {
            thread_owner_epoch: ThreadOwnerEpoch::new(1),
            durable_revision: DurableRevision::try_new(2).unwrap(),
            commit_id: SurfaceCommitId::try_from_bytes(uuid_v7_bytes(22)).unwrap(),
        };
        let event = SurfaceEventEnvelope {
            ordinal: 0,
            event_id: SurfaceEventId::try_from_bytes(uuid_v7_bytes(23)).unwrap(),
            commit_class: commit_class.clone(),
            scope: SurfaceScope::Operation {
                operation_id: operation_id.clone(),
            },
            event: SurfaceEvent::Operation(OperationPatch::Terminal {
                record: OperationTerminalRecord {
                    operation_id: operation_id.clone(),
                    finalize_intent_id: SurfaceFinalizeIntentId::try_from_bytes(uuid_v7_bytes(24))
                        .unwrap(),
                    terminal: OperationTerminal::Failed {
                        class: FailureClass::Provider,
                        message: SafeDiagnosticText::try_new(
                            "DeepSeek provider error: 503 Service Unavailable",
                        )
                        .unwrap(),
                    },
                    usage: SurfaceUsageTotals::default(),
                    source_diagnostic_digest: None,
                    settlement_receipts: Vec::new(),
                    completion_proof: SurfaceOperationCompletionProof::unverified(
                        "test terminal has no verifier proof",
                    ),
                    committed_at: UnixMillis::new(1),
                },
            }),
        };
        let after = SurfaceCursor {
            next_seq: SequenceNumber::new(1),
            source_revision: CursorSourceRevision::Recorded {
                durable_revision: DurableRevision::try_new(2).unwrap(),
            },
            ..before.clone()
        };
        let batch = commit_batch_with_events(before.clone(), after, vec![event], 25);
        let mut projection = TuiSurfaceProjection::from_snapshot(before, &[]);
        projection.focus_operation(operation_id);

        let events = projection
            .reduce_typed_batch(&batch)
            .expect("valid failed terminal batch");

        assert!(matches!(
            events.as_slice(),
            [TuiEvent::OperationUsageFinalized(_), TuiEvent::Diagnostic(diagnostic), TuiEvent::SessionCompleted { status }]
                if diagnostic.code() == "provider.failed"
                    && diagnostic.detail() == "DeepSeek provider error: 503 Service Unavailable"
                    && status == "failed"
        ));
    }

    #[test]
    fn cursor_gap_is_rejected_without_advancing_projection() {
        let expected = cursor(3, 2);
        let observed = cursor(4, 3);
        let mut projection = TuiSurfaceProjection::from_snapshot(expected.clone(), &[]);
        let commit_class = CommitClass::Recorded {
            thread_owner_epoch: orca_runtime::surface::ThreadOwnerEpoch::new(1),
            durable_revision: DurableRevision::try_new(4).unwrap(),
            commit_id: SurfaceCommitId::try_from_bytes(uuid_v7_bytes(6)).unwrap(),
        };
        let event = SurfaceEventEnvelope {
            ordinal: 0,
            event_id: SurfaceEventId::try_from_bytes(uuid_v7_bytes(7)).unwrap(),
            commit_class: commit_class.clone(),
            scope: SurfaceScope::Thread,
            event: SurfaceEvent::Context(orca_runtime::surface::SurfaceContextSnapshot {
                revision: orca_runtime::surface::ContextRevision::try_new(2).unwrap(),
                window_id: orca_runtime::surface::ContextWindowId::new(),
                used_tokens: 1,
                limit_tokens: 2,
                compaction: orca_runtime::surface::CompactionState::Idle,
                fragments: Vec::new(),
                provider_replay: orca_runtime::surface::ProviderReplayHealth::None,
            }),
        };
        let batch = SurfaceCommitBatch {
            cursor_before: observed.clone(),
            cursor_after: SurfaceCursor {
                next_seq: SequenceNumber::new(5),
                source_revision: CursorSourceRevision::Recorded {
                    durable_revision: DurableRevision::try_new(4).unwrap(),
                },
                ..observed.clone()
            },
            commit_class,
            event_count: 1,
            batch_digest: Sha256Digest::new([1; 32]),
            events: NonEmptyVec::try_new(vec![event]).unwrap(),
        };

        assert!(matches!(
            projection.reduce_typed_batch(&batch),
            Err(SurfaceProjectionError::CursorGap {
                expected: gap_expected,
                observed: gap_observed,
            }) if gap_expected == expected && gap_observed == observed
        ));
        assert_eq!(projection.cursor(), &expected);
    }

    #[test]
    fn typed_tool_statuses_use_existing_tui_vocabulary() {
        assert_eq!(
            tool_result_status(SurfaceToolResultKind::Success),
            "completed"
        );
        assert_eq!(tool_result_status(SurfaceToolResultKind::Denied), "denied");
        assert_eq!(
            tool_result_status(SurfaceToolResultKind::Cancelled),
            "cancelled"
        );
        assert_eq!(
            tool_result_status(SurfaceToolResultKind::TimedOut),
            "failed"
        );
        assert_eq!(
            tool_result_status(SurfaceToolResultKind::InvalidArguments),
            "failed"
        );
        assert_eq!(
            tool_result_status(SurfaceToolResultKind::ExternalEffectAmbiguous),
            "indeterminate"
        );
        assert_eq!(
            tool_result_status(SurfaceToolResultKind::ObservationUnavailable),
            "indeterminate"
        );
        assert_eq!(
            tool_result_status(SurfaceToolResultKind::CleanupAmbiguous),
            "indeterminate"
        );
        assert_eq!(tool_result_status(SurfaceToolResultKind::Failed), "failed");
    }

    #[test]
    fn snapshot_hydration_emits_running_turn_once() {
        let mut projection = TuiSurfaceProjection {
            cursor: cursor(0, 1),
            assistant_streams: BTreeMap::new(),
            assistant_stream_order: Vec::new(),
            project_user_messages: false,
            completed_items: Vec::new(),
            operation_turn_ids: BTreeMap::new(),
            focused_operation: None,
            pending_turn_started: Some(PendingTurnStart {
                started_at_ms: None,
                task: Some(TuiTaskLifecycle {
                    id: "task-1".to_string(),
                    kind: "agent".to_string(),
                    status: "running".to_string(),
                    turn: 4,
                }),
            }),
            goal: None,
            reducer_state: None,
        };

        assert!(matches!(
            projection.hydrate_open_streams().as_slice(),
            [TuiEvent::TurnStarted {
                started_at_ms: None,
                turn: 4,
                task: Some(TuiTaskLifecycle { id, status, .. }),
            }] if id == "task-1" && status == "running"
        ));
        assert!(projection.hydrate_open_streams().is_empty());
    }

    #[test]
    fn snapshot_hydration_preserves_assistant_stream_open_order() {
        let fence = operation_fence(10);
        let turn_id = SurfaceTurnId::new();
        let reasoning = SurfaceAssistantStream {
            stream_id: SurfaceStreamId::try_from_bytes(uuid_v7_bytes(31))
                .expect("reasoning stream id"),
            fence: fence.clone(),
            turn_id: turn_id.clone(),
            item_id: SurfaceItemId::new(),
            channel: AssistantChannel::Reasoning,
            next_offset: ByteOffset::new(6),
            text: DisplayText::new("reason"),
            state: SurfaceAssistantStreamState::Open,
        };
        let message = SurfaceAssistantStream {
            stream_id: SurfaceStreamId::try_from_bytes(uuid_v7_bytes(30))
                .expect("message stream id"),
            fence,
            turn_id,
            item_id: SurfaceItemId::new(),
            channel: AssistantChannel::Message,
            next_offset: ByteOffset::new(6),
            text: DisplayText::new("answer"),
            state: SurfaceAssistantStreamState::Open,
        };
        let mut projection =
            TuiSurfaceProjection::from_snapshot(cursor(0, 1), &[reasoning, message]);

        assert!(matches!(
            projection.hydrate_open_streams().as_slice(),
            [TuiEvent::ReasoningDelta(reasoning), TuiEvent::MessageDelta(message)]
                if reasoning == "reason" && message == "answer"
        ));
    }

    #[test]
    fn an_open_plan_stream_hydrates_as_the_proposed_plan() {
        let plan = SurfaceAssistantStream {
            stream_id: SurfaceStreamId::try_from_bytes(uuid_v7_bytes(41)).expect("plan stream id"),
            fence: operation_fence(10),
            turn_id: SurfaceTurnId::new(),
            item_id: SurfaceItemId::new(),
            channel: AssistantChannel::Plan,
            next_offset: ByteOffset::new(17),
            text: DisplayText::new("# Plan\n- inspect\n"),
            state: SurfaceAssistantStreamState::Open,
        };
        let mut projection = TuiSurfaceProjection::from_snapshot(cursor(0, 1), &[plan]);

        assert!(matches!(
            projection.hydrate_open_streams().as_slice(),
            [TuiEvent::ProposedPlanDelta(plan)] if plan == "# Plan\n- inspect\n"
        ));
    }

    #[test]
    fn a_live_plan_delta_projects_as_the_proposed_plan() {
        let before = cursor(0, 1);
        let stream_id = SurfaceStreamId::try_from_bytes(uuid_v7_bytes(42)).unwrap();
        let plan = SurfaceAssistantStream {
            stream_id: stream_id.clone(),
            fence: operation_fence(10),
            turn_id: SurfaceTurnId::new(),
            item_id: SurfaceItemId::new(),
            channel: AssistantChannel::Plan,
            next_offset: ByteOffset::new(0),
            text: DisplayText::new(""),
            state: SurfaceAssistantStreamState::Open,
        };
        let commit_class = CommitClass::Recorded {
            thread_owner_epoch: orca_runtime::surface::ThreadOwnerEpoch::new(1),
            durable_revision: DurableRevision::try_new(2).unwrap(),
            commit_id: SurfaceCommitId::try_from_bytes(uuid_v7_bytes(43)).unwrap(),
        };
        let after = SurfaceCursor {
            next_seq: SequenceNumber::new(1),
            source_revision: CursorSourceRevision::Recorded {
                durable_revision: DurableRevision::try_new(2).unwrap(),
            },
            ..before.clone()
        };
        let batch = SurfaceCommitBatch {
            cursor_before: before.clone(),
            cursor_after: after,
            commit_class: commit_class.clone(),
            event_count: 1,
            batch_digest: Sha256Digest::new([0; 32]),
            events: NonEmptyVec::try_new(vec![SurfaceEventEnvelope {
                ordinal: 0,
                event_id: SurfaceEventId::try_from_bytes(uuid_v7_bytes(44)).unwrap(),
                commit_class,
                scope: SurfaceScope::Thread,
                event: SurfaceEvent::Assistant(AssistantPatch::Delta {
                    stream_id,
                    offset: ByteOffset::new(0),
                    text: DisplayText::new("# Plan\n"),
                }),
            }])
            .unwrap(),
        };
        let mut projection = TuiSurfaceProjection::from_snapshot(before, &[plan]);

        assert!(matches!(
            projection.reduce_typed_batch(&batch).as_deref(),
            Ok([TuiEvent::ProposedPlanDelta(plan)]) if plan == "# Plan\n"
        ));
    }

    #[test]
    fn foreground_hydration_emits_only_undelivered_bytes_for_the_selected_operation() {
        let fence = operation_fence(10);
        let other_fence = operation_fence(20);
        let message_stream_id =
            SurfaceStreamId::try_from_bytes(uuid_v7_bytes(30)).expect("message stream id");
        let reasoning_stream_id =
            SurfaceStreamId::try_from_bytes(uuid_v7_bytes(31)).expect("reasoning stream id");
        let other_stream_id =
            SurfaceStreamId::try_from_bytes(uuid_v7_bytes(32)).expect("other stream id");
        let streams = vec![
            SurfaceAssistantStream {
                stream_id: message_stream_id.clone(),
                fence: fence.clone(),
                turn_id: SurfaceTurnId::new(),
                item_id: SurfaceItemId::new(),
                channel: AssistantChannel::Message,
                next_offset: ByteOffset::new(12),
                text: DisplayText::new("hello world!"),
                state: SurfaceAssistantStreamState::Completed,
            },
            SurfaceAssistantStream {
                stream_id: reasoning_stream_id.clone(),
                fence: fence.clone(),
                turn_id: SurfaceTurnId::new(),
                item_id: SurfaceItemId::new(),
                channel: AssistantChannel::Reasoning,
                next_offset: ByteOffset::new(6),
                text: DisplayText::new("reason"),
                state: SurfaceAssistantStreamState::Open,
            },
            SurfaceAssistantStream {
                stream_id: other_stream_id,
                fence: other_fence,
                turn_id: SurfaceTurnId::new(),
                item_id: SurfaceItemId::new(),
                channel: AssistantChannel::Message,
                next_offset: ByteOffset::new(5),
                text: DisplayText::new("other"),
                state: SurfaceAssistantStreamState::Open,
            },
        ];
        let initial_stream = SurfaceAssistantStream {
            stream_id: message_stream_id.clone(),
            fence: fence.clone(),
            turn_id: streams[0].turn_id.clone(),
            item_id: streams[0].item_id.clone(),
            channel: AssistantChannel::Message,
            next_offset: ByteOffset::new(5),
            text: DisplayText::new("hello"),
            state: SurfaceAssistantStreamState::Open,
        };
        let initial = TuiSurfaceProjection::from_snapshot(cursor(0, 1), &[initial_stream]);
        let watermark = initial.delivery_watermark(&fence.operation_id);
        let projection = TuiSurfaceProjection::from_snapshot(cursor(0, 1), &streams);

        let hydrated = projection
            .hydrate_after_delivery_watermark(&fence.operation_id, &watermark)
            .expect("valid delivery watermark");
        assert!(matches!(
            hydrated.as_slice(),
            [TuiEvent::MessageDelta(message), TuiEvent::ReasoningDelta(reasoning)]
                if message == " world!" && reasoning == "reason"
        ));
        assert_eq!(
            projection
                .delivery_watermark(&fence.operation_id)
                .get(&message_stream_id),
            Some(&ByteOffset::new(12))
        );
        assert_eq!(
            projection
                .delivery_watermark(&fence.operation_id)
                .get(&reasoning_stream_id),
            Some(&ByteOffset::new(6))
        );
    }

    #[test]
    fn foreground_hydration_preserves_assistant_stream_open_order() {
        let fence = operation_fence(33);
        let turn_id = SurfaceTurnId::new();
        let reasoning = SurfaceAssistantStream {
            stream_id: SurfaceStreamId::try_from_bytes(uuid_v7_bytes(35))
                .expect("reasoning stream id"),
            fence: fence.clone(),
            turn_id: turn_id.clone(),
            item_id: SurfaceItemId::new(),
            channel: AssistantChannel::Reasoning,
            next_offset: ByteOffset::new(6),
            text: DisplayText::new("reason"),
            state: SurfaceAssistantStreamState::Open,
        };
        let message = SurfaceAssistantStream {
            stream_id: SurfaceStreamId::try_from_bytes(uuid_v7_bytes(34))
                .expect("message stream id"),
            fence: fence.clone(),
            turn_id,
            item_id: SurfaceItemId::new(),
            channel: AssistantChannel::Message,
            next_offset: ByteOffset::new(6),
            text: DisplayText::new("answer"),
            state: SurfaceAssistantStreamState::Open,
        };
        let projection = TuiSurfaceProjection::from_snapshot(cursor(0, 1), &[reasoning, message]);

        assert!(matches!(
            projection
                .hydrate_after_delivery_watermark(
                    &fence.operation_id,
                    &TuiStreamDeliveryWatermark::new(),
                )
                .expect("valid delivery watermark")
                .as_slice(),
            [TuiEvent::ReasoningDelta(reasoning), TuiEvent::MessageDelta(message)]
                if reasoning == "reason" && message == "answer"
        ));
    }

    #[test]
    fn foreground_hydration_puts_a_plan_back_inside_its_reply() {
        let fence = operation_fence(50);
        let turn_id = SurfaceTurnId::new();
        let message_id = SurfaceItemId::new();
        let plan_id = SurfaceItemId::new();
        let reply = "Preface\n\nPostscript";
        let plan_text = "# Plan\n- inspect\n";
        let stream = |seed: u8, item_id: &SurfaceItemId, channel, text: &str, delivered: usize| {
            SurfaceAssistantStream {
                stream_id: SurfaceStreamId::try_from_bytes(uuid_v7_bytes(seed)).expect("stream id"),
                fence: fence.clone(),
                turn_id: turn_id.clone(),
                item_id: item_id.clone(),
                channel,
                next_offset: ByteOffset::new(delivered as u64),
                text: DisplayText::new(&text[..delivered]),
                state: SurfaceAssistantStreamState::Completed,
            }
        };
        let message = stream(
            51,
            &message_id,
            AssistantChannel::Message,
            reply,
            reply.len(),
        );
        let plan = stream(
            52,
            &plan_id,
            AssistantChannel::Plan,
            plan_text,
            plan_text.len(),
        );
        let projection = TuiSurfaceProjection {
            cursor: cursor(0, 1),
            assistant_streams: BTreeMap::from([
                (message.stream_id.clone(), message.clone()),
                (plan.stream_id.clone(), plan.clone()),
            ]),
            assistant_stream_order: vec![message.stream_id.clone(), plan.stream_id.clone()],
            project_user_messages: false,
            completed_items: vec![
                SurfaceItem::AssistantMessage {
                    cut_short: None,
                    id: message_id.clone(),
                    turn_id: turn_id.clone(),
                    text: DisplayText::new(reply),
                    pinned: false,
                },
                SurfaceItem::AssistantPlan {
                    id: plan_id.clone(),
                    turn_id: turn_id.clone(),
                    text: DisplayText::new(plan_text),
                    message_offset: Some(ByteOffset::new("Preface\n".len() as u64)),
                    cut_short: None,
                    pinned: false,
                },
            ],
            operation_turn_ids: BTreeMap::from([(
                fence.operation_id.clone(),
                vec![turn_id.clone()],
            )]),
            focused_operation: None,
            pending_turn_started: None,
            goal: None,
            reducer_state: None,
        };
        // What the TUI had shown before the turn went to the background.
        let shown = |message_bytes: usize, plan_bytes: usize| {
            TuiSurfaceProjection::from_snapshot(
                cursor(0, 1),
                &[
                    stream(
                        51,
                        &message_id,
                        AssistantChannel::Message,
                        reply,
                        message_bytes,
                    ),
                    stream(52, &plan_id, AssistantChannel::Plan, plan_text, plan_bytes),
                ],
            )
            .delivery_watermark(&fence.operation_id)
        };
        let replay = |watermark| {
            projection
                .hydrate_after_delivery_watermark(&fence.operation_id, &watermark)
                .expect("valid delivery watermark")
        };

        let nothing_shown = replay(TuiStreamDeliveryWatermark::new());
        assert!(
            matches!(
                nothing_shown.as_slice(),
                [TuiEvent::MessageDelta(before), TuiEvent::ProposedPlanDelta(plan), TuiEvent::MessageDelta(after)]
                    if before == "Preface\n" && plan == plan_text && after == "\nPostscript"
            ),
            "{nothing_shown:?}"
        );

        let preface_shown = replay(shown("Preface\n".len(), 0));
        assert!(
            matches!(
                preface_shown.as_slice(),
                [TuiEvent::ProposedPlanDelta(plan), TuiEvent::MessageDelta(after)]
                    if plan == plan_text && after == "\nPostscript"
            ),
            "{preface_shown:?}"
        );

        let plan_shown = replay(shown("Preface\n\nPost".len(), plan_text.len()));
        assert!(
            matches!(
                plan_shown.as_slice(),
                [TuiEvent::MessageDelta(rest)] if rest == "script"
            ),
            "{plan_shown:?}"
        );
    }

    #[test]
    fn foreground_hydration_reconciles_completed_item_for_discarded_stream() {
        let fence = operation_fence(40);
        let turn_id = SurfaceTurnId::new();
        let item_id = SurfaceItemId::new();
        let stream = SurfaceAssistantStream {
            stream_id: SurfaceStreamId::try_from_bytes(uuid_v7_bytes(41))
                .expect("discarded stream id"),
            fence: fence.clone(),
            turn_id: turn_id.clone(),
            item_id: item_id.clone(),
            channel: AssistantChannel::Message,
            next_offset: ByteOffset::new(7),
            text: DisplayText::new("partial"),
            state: SurfaceAssistantStreamState::Discarded,
        };
        let stream_id = stream.stream_id.clone();
        let projection = TuiSurfaceProjection {
            cursor: cursor(0, 1),
            assistant_streams: BTreeMap::from([(stream_id.clone(), stream)]),
            assistant_stream_order: vec![stream_id],
            project_user_messages: false,
            completed_items: vec![SurfaceItem::AssistantMessage {
                cut_short: None,
                id: item_id,
                turn_id: turn_id.clone(),
                text: DisplayText::new("corrected full response"),
                pinned: false,
            }],
            operation_turn_ids: BTreeMap::from([(fence.operation_id.clone(), vec![turn_id])]),
            focused_operation: None,
            pending_turn_started: None,
            goal: None,
            reducer_state: None,
        };

        assert!(matches!(
            projection
                .hydrate_after_delivery_watermark(
                    &fence.operation_id,
                    &TuiStreamDeliveryWatermark::new(),
                )
                .expect("discarded stream hydration")
                .as_slice(),
            [TuiEvent::AssistantResponseCompleted(Some(message), None)]
                if message == "corrected full response"
        ));
    }
}
