//! Workflow panel navigation, background-approval dialog opening, and
//! background-task reveal routing. Extracted from `types.rs` (TUI
//! convergence slice 8).

use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};

use crossterm::event::KeyCode;
use orca_core::task_types::{BackgroundTaskSummary, TaskType};

use crate::agent_workspace::AgentWorkspaceRow;
use crate::protocol::{PendingWorkflowNotification, TaskTranscriptRequest, UserAction};
use crate::transcript_state::ChatMessage;
use crate::types::{AppState, AppStatus, ApprovalDialog, PanelMode};

#[derive(Clone, Copy, Default)]
pub(crate) struct AgentDockFocus<'a> {
    pub selected: Option<&'a str>,
    pub viewed: Option<&'a str>,
}

impl AgentDockFocus<'_> {
    pub(crate) fn includes(self, task: &BackgroundTaskSummary) -> bool {
        task.task_type == TaskType::Subagent
            && (task.status.is_active()
                || task.status.requires_attention()
                || self.viewed == Some(task.id.as_str()))
    }
}

#[derive(Debug, Clone, Default)]
pub(crate) struct WorkflowPanelState {
    selected: usize,
    tasks: Vec<BackgroundTaskSummary>,
    agent_display_tasks: Option<Vec<BackgroundTaskSummary>>,
    /// The shell tasks of the task list. The panel does not show them: they
    /// only say how commands that outlived their calls ended, which their
    /// rows in the conversation show.
    command_tasks: Vec<BackgroundTaskSummary>,
    expanded_task_ids: BTreeSet<String>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum TaskTreeKeyResult {
    Unhandled,
    Handled,
    OpenTranscript(TaskTranscriptRequest),
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct WorkflowVisibleTask<'a> {
    pub(crate) task: &'a BackgroundTaskSummary,
    pub(crate) depth: usize,
    pub(crate) has_children: bool,
    pub(crate) expanded: bool,
}

#[derive(Clone, Debug)]
struct WorkflowTaskTree {
    rows: Vec<WorkflowTaskTreeRow>,
    parents: Vec<Option<usize>>,
    children: Vec<Vec<usize>>,
}

#[derive(Clone, Copy, Debug)]
struct WorkflowTaskTreeRow {
    task_index: usize,
    depth: usize,
    has_children: bool,
    expanded: bool,
}

impl WorkflowPanelState {
    pub(crate) fn tasks(&self) -> &[BackgroundTaskSummary] {
        &self.tasks
    }

    fn agent_display_tasks(&self) -> &[BackgroundTaskSummary] {
        self.agent_display_tasks.as_deref().unwrap_or(&self.tasks)
    }

    pub(crate) fn command_tasks(&self) -> &[BackgroundTaskSummary] {
        &self.command_tasks
    }

    /// Every task of the list: the panel's, then the shell tasks it leaves
    /// out.
    pub(crate) fn task_list(&self) -> Vec<BackgroundTaskSummary> {
        self.tasks
            .iter()
            .chain(&self.command_tasks)
            .cloned()
            .collect()
    }

    #[cfg(test)]
    pub(crate) fn selected(&self) -> usize {
        self.selected
    }

    pub(crate) fn selected_task(&self) -> Option<&BackgroundTaskSummary> {
        self.selected_task_index()
            .and_then(|index| self.tasks.get(index))
    }

    pub(crate) fn visible_tasks(&self) -> Vec<WorkflowVisibleTask<'_>> {
        self.visible_tasks_matching(None)
    }

    pub(crate) fn visible_tasks_matching(
        &self,
        matches: Option<&dyn Fn(&BackgroundTaskSummary) -> bool>,
    ) -> Vec<WorkflowVisibleTask<'_>> {
        self.task_tree_matching(matches)
            .rows
            .into_iter()
            .filter_map(|row| {
                self.tasks
                    .get(row.task_index)
                    .map(|task| WorkflowVisibleTask {
                        task,
                        depth: row.depth,
                        has_children: row.has_children,
                        expanded: row.expanded,
                    })
            })
            .collect()
    }

    fn replace_tasks(&mut self, tasks: Vec<BackgroundTaskSummary>) {
        let selected_task_id = self.selected_task().map(|task| task.id.clone());
        let (command_tasks, tasks) = tasks
            .into_iter()
            .partition(|task| task.task_type == TaskType::Shell);
        self.command_tasks = command_tasks;
        self.tasks = sort_workflow_tasks_for_panel(tasks);
        let task_ids = self
            .tasks
            .iter()
            .map(|task| task.id.as_str())
            .collect::<HashSet<_>>();
        self.expanded_task_ids
            .retain(|task_id| task_ids.contains(task_id.as_str()));
        if let Some(selected_task_id) = selected_task_id
            && self.tasks.iter().any(|task| task.id == selected_task_id)
        {
            self.ensure_task_visible(&selected_task_id);
            self.select_task_id(&selected_task_id);
        } else {
            self.clamp_selected();
        }
    }

    fn select_previous(&mut self) {
        self.select_index(self.selected.saturating_sub(1));
    }

    fn select_next(&mut self) {
        self.select_index(self.selected.saturating_add(1));
    }

    fn select_index(&mut self, selected: usize) {
        self.selected = selected.min(self.task_tree().rows.len().saturating_sub(1));
    }

    pub(crate) fn select_task_id(&mut self, task_id: &str) {
        if let Some(index) = self
            .task_tree()
            .rows
            .iter()
            .position(|row| self.tasks[row.task_index].id == task_id)
        {
            self.selected = index;
        }
    }

    pub(crate) fn reset_for_session(&mut self) {
        self.tasks = Vec::new();
        self.command_tasks = Vec::new();
        self.selected = 0;
        self.expanded_task_ids.clear();
    }

    fn clamp_selected(&mut self) {
        self.select_index(self.selected);
    }

    pub(crate) fn handle_tree_key(&mut self, key_code: KeyCode) -> TaskTreeKeyResult {
        let tree = self.task_tree();
        let Some(row) = tree.rows.get(self.selected).copied() else {
            return TaskTreeKeyResult::Unhandled;
        };
        let task = &self.tasks[row.task_index];

        match key_code {
            KeyCode::Right if row.has_children => {
                self.expanded_task_ids.insert(task.id.clone());
                if let Some(child_index) = tree.children[row.task_index].first().copied() {
                    self.select_task_id(&self.tasks[child_index].id.clone());
                }
                TaskTreeKeyResult::Handled
            }
            KeyCode::Right => TaskTreeKeyResult::Handled,
            KeyCode::Left if row.expanded => {
                self.expanded_task_ids.remove(&task.id);
                self.clamp_selected();
                TaskTreeKeyResult::Handled
            }
            KeyCode::Left => {
                if let Some(parent_index) = tree.parents[row.task_index] {
                    self.select_task_id(&self.tasks[parent_index].id.clone());
                }
                TaskTreeKeyResult::Handled
            }
            KeyCode::Enter if task.task_type == TaskType::Subagent => task
                .publication_revision
                .map(|expected_revision| {
                    TaskTreeKeyResult::OpenTranscript(TaskTranscriptRequest {
                        task_id: task.id.clone(),
                        expected_revision,
                    })
                })
                .unwrap_or(TaskTreeKeyResult::Handled),
            _ => TaskTreeKeyResult::Unhandled,
        }
    }

    fn selected_task_index(&self) -> Option<usize> {
        self.task_tree()
            .rows
            .get(self.selected)
            .map(|row| row.task_index)
    }

    pub(crate) fn ensure_task_visible(&mut self, task_id: &str) {
        let tree = self.task_tree();
        let Some(mut current) = self.tasks.iter().position(|task| task.id == task_id) else {
            return;
        };
        while let Some(parent) = tree.parents[current] {
            self.expanded_task_ids.insert(self.tasks[parent].id.clone());
            current = parent;
        }
    }

    fn task_tree(&self) -> WorkflowTaskTree {
        self.task_tree_matching(None)
    }

    fn task_tree_matching(
        &self,
        matches: Option<&dyn Fn(&BackgroundTaskSummary) -> bool>,
    ) -> WorkflowTaskTree {
        let task_index_by_id =
            self.tasks
                .iter()
                .enumerate()
                .fold(HashMap::new(), |mut indexes, (index, task)| {
                    indexes.entry(task.id.as_str()).or_insert(index);
                    indexes
                });
        let parents = (0..self.tasks.len())
            .map(|child| valid_parent_index(&self.tasks, &task_index_by_id, child))
            .collect::<Vec<_>>();
        let mut children = vec![Vec::new(); self.tasks.len()];
        for (child, parent) in parents.iter().enumerate() {
            if let Some(parent) = parent {
                children[*parent].push(child);
            }
        }

        let mut rows = Vec::with_capacity(self.tasks.len());
        let mut visited = HashSet::with_capacity(self.tasks.len());
        let search = matches.map(|matches| {
            let mut visible = HashSet::new();
            for (index, task) in self.tasks.iter().enumerate() {
                if matches(task) {
                    let mut current = Some(index);
                    while let Some(index) = current {
                        if !visible.insert(index) {
                            break;
                        }
                        current = parents[index];
                    }
                }
            }
            visible
        });
        for root in (0..self.tasks.len()).filter(|index| parents[*index].is_none()) {
            self.append_visible_tree_rows(
                root,
                0,
                &children,
                search.as_ref(),
                &mut visited,
                &mut rows,
            );
        }

        WorkflowTaskTree {
            rows,
            parents,
            children,
        }
    }

    fn append_visible_tree_rows(
        &self,
        task_index: usize,
        depth: usize,
        children: &[Vec<usize>],
        search: Option<&HashSet<usize>>,
        visited: &mut HashSet<usize>,
        rows: &mut Vec<WorkflowTaskTreeRow>,
    ) {
        if search.is_some_and(|visible| !visible.contains(&task_index))
            || !visited.insert(task_index)
        {
            return;
        }
        let expanded = search.map_or_else(
            || self.expanded_task_ids.contains(&self.tasks[task_index].id),
            |visible| {
                children[task_index]
                    .iter()
                    .any(|child| visible.contains(child))
            },
        );
        let has_children = !children[task_index].is_empty();
        rows.push(WorkflowTaskTreeRow {
            task_index,
            depth,
            has_children,
            expanded,
        });
        if expanded {
            for child in &children[task_index] {
                self.append_visible_tree_rows(*child, depth + 1, children, search, visited, rows);
            }
        }
    }

    #[cfg(test)]
    fn replace_task_tree_for_test(&mut self, tasks: Vec<BackgroundTaskSummary>) {
        self.replace_tasks(tasks);
    }

    #[cfg(test)]
    fn visible_task_rows_for_test(&self) -> Vec<(&str, usize)> {
        self.visible_tasks()
            .into_iter()
            .map(|row| (row.task.id.as_str(), row.depth))
            .collect()
    }

    #[cfg(test)]
    fn select_task_id_for_test(&mut self, task_id: &str) {
        self.select_task_id(task_id);
    }
}

fn valid_parent_index(
    tasks: &[BackgroundTaskSummary],
    task_index_by_id: &HashMap<&str, usize>,
    child: usize,
) -> Option<usize> {
    let parent_id = tasks.get(child)?.parent_task_id.as_deref()?;
    let parent = *task_index_by_id.get(parent_id)?;
    if parent == child {
        return None;
    }

    let mut cursor = parent;
    let mut seen = HashSet::new();
    loop {
        if cursor == child || !seen.insert(cursor) {
            return None;
        }
        let Some(ancestor_id) = tasks[cursor].parent_task_id.as_deref() else {
            return Some(parent);
        };
        let Some(ancestor) = task_index_by_id.get(ancestor_id).copied() else {
            return Some(parent);
        };
        cursor = ancestor;
    }
}

impl AppState {
    pub fn show_agents(&mut self) {
        self.panel_mode = PanelMode::Agents;
        self.agent_workspace
            .reconcile(self.workflow_panel.agent_display_tasks());
    }

    pub(crate) fn select_previous_agent(&mut self) {
        self.agent_workspace
            .select_previous(self.workflow_panel.agent_display_tasks());
    }

    pub(crate) fn select_next_agent(&mut self) {
        self.agent_workspace
            .select_next(self.workflow_panel.agent_display_tasks());
    }

    pub(crate) fn agent_selected_index(&self) -> usize {
        self.agent_workspace.selected()
    }

    pub(crate) fn agent_rows(&self) -> Vec<AgentWorkspaceRow<'_>> {
        self.agent_workspace
            .rows(self.workflow_panel.agent_display_tasks())
    }

    pub(crate) fn selected_agent_row(&self) -> Option<AgentWorkspaceRow<'_>> {
        self.agent_workspace
            .selected_row(self.workflow_panel.agent_display_tasks())
    }

    pub(crate) fn select_next_agent_dock_task(&mut self) {
        let visible = self.agent_dock_ids();
        let next = match self.agent_dock_selected_task_id.as_deref() {
            None => visible.first().cloned(),
            Some(selected) => visible
                .iter()
                .position(|task_id| task_id == selected)
                .and_then(|index| visible.get(index.saturating_add(1)))
                .cloned()
                .or_else(|| visible.last().cloned()),
        };
        self.agent_dock_selected_task_id = next;
    }

    pub(crate) fn select_previous_agent_dock_task(&mut self) {
        let visible = self.agent_dock_ids();
        self.agent_dock_selected_task_id = self
            .agent_dock_selected_task_id
            .as_deref()
            .and_then(|selected| visible.iter().position(|task_id| task_id == selected))
            .and_then(|index| index.checked_sub(1))
            .and_then(|index| visible.get(index).cloned())
            .or_else(|| {
                self.conversation_target()
                    .task_id()
                    .and_then(|_| visible.first().cloned())
            });
    }

    pub(crate) fn conversation_includes_dock(&self) -> bool {
        self.console_layout() == crate::console::ConsoleLayout::Off
    }

    pub(crate) fn agent_dock_focus(&self) -> Option<AgentDockFocus<'_>> {
        self.conversation_includes_dock()
            .then(|| self.retained_agent_dock_focus())
    }

    fn retained_agent_dock_focus(&self) -> AgentDockFocus<'_> {
        AgentDockFocus {
            selected: self.agent_dock_selected_task_id.as_deref(),
            viewed: self.conversation_target().task_id(),
        }
    }

    pub(crate) fn selected_agent_dock_task(&self) -> Option<&BackgroundTaskSummary> {
        let focus = self.retained_agent_dock_focus();
        let selected = focus.selected?;
        self.agent_display_tasks()
            .iter()
            .find(|task| task.id == selected && focus.includes(task))
    }

    fn agent_dock_ids(&self) -> Vec<String> {
        let focus = self.retained_agent_dock_focus();
        self.agent_display_tasks()
            .iter()
            .filter(|task| focus.includes(task))
            .map(|task| task.id.clone())
            .collect()
    }

    pub(crate) fn select_agent_workspace_row(&mut self, index: usize) -> bool {
        self.agent_workspace
            .select_index(self.workflow_panel.agent_display_tasks(), index)
    }

    pub(crate) fn select_agent_workspace_task(&mut self, task_id: &str) -> bool {
        self.agent_workspace
            .select_task(self.workflow_panel.agent_display_tasks(), task_id)
    }

    pub fn select_previous_workflow_task(&mut self) {
        self.workflow_panel.select_previous();
    }

    pub fn select_next_workflow_task(&mut self) {
        self.workflow_panel.select_next();
    }

    pub(crate) fn agent_display_tasks(&self) -> &[BackgroundTaskSummary] {
        self.workflow_panel.agent_display_tasks()
    }

    pub(crate) fn refresh_agent_display_tasks(&mut self) {
        self.workflow_panel.agent_display_tasks = self
            .schedules
            .as_ref()
            .filter(|view| !view.live.is_empty())
            .map(|view| {
                sort_workflow_tasks_for_panel(
                    self.workflow_panel
                        .tasks()
                        .iter()
                        .cloned()
                        .chain(
                            view.live
                                .iter()
                                .map(crate::surface_projection::scheduled_run_summary),
                        )
                        .collect(),
                )
            });
        self.agent_workspace
            .reconcile(self.workflow_panel.agent_display_tasks());
        if self.selected_agent_dock_task().is_none() {
            self.agent_dock_selected_task_id = None;
        }
    }

    pub(crate) fn workflow_tasks(&self) -> &[BackgroundTaskSummary] {
        self.workflow_panel.tasks()
    }

    /// The shell tasks of the task list, which `workflow_tasks` leaves out.
    pub(crate) fn command_tasks(&self) -> &[BackgroundTaskSummary] {
        self.workflow_panel.command_tasks()
    }

    #[cfg(test)]
    pub(crate) fn workflow_selected_index(&self) -> usize {
        self.workflow_panel.selected()
    }

    pub(crate) fn workflow_visible_tasks(&self) -> Vec<WorkflowVisibleTask<'_>> {
        self.workflow_panel.visible_tasks()
    }

    pub(crate) fn selected_workflow_task(&self) -> Option<&BackgroundTaskSummary> {
        self.workflow_panel.selected_task()
    }

    pub(crate) fn handle_workflow_tree_key(&mut self, key_code: KeyCode) -> TaskTreeKeyResult {
        self.workflow_panel.handle_tree_key(key_code)
    }

    pub(crate) fn reset_workflow_panel(&mut self) {
        self.workflow_panel.reset_for_session();
        self.agent_workspace.reset_for_session();
    }

    pub fn open_selected_background_approval_dialog(&mut self) -> bool {
        let Some(task) = self.selected_workflow_task().cloned() else {
            return false;
        };
        self.open_background_approval_dialog(&task)
    }

    /// Opens the approval a background task is waiting on, the first one when
    /// several are: the tasks dock counts these without listing them as rows.
    pub(crate) fn open_pending_background_approval_dialog(&mut self) -> bool {
        let Some(task) = self
            .workflow_tasks()
            .iter()
            .find(|task| is_pending_background_approval(task))
            .cloned()
        else {
            return false;
        };
        self.workflow_panel.select_task_id(&task.id);
        self.open_background_approval_dialog(&task)
    }

    pub(crate) fn open_background_approval_dialog(&mut self, task: &BackgroundTaskSummary) -> bool {
        if task.status != orca_core::task_types::TaskStatus::ApprovalRequired {
            return false;
        }
        let Some(pending_tool_call) = task.pending_tool_call.as_ref() else {
            return false;
        };

        let id = pending_tool_call.id.clone();
        let tool = pending_tool_call.name.clone();
        let target = pending_tool_call.target.clone();
        let background_task_id = task.id.clone();
        let preview = pending_tool_call.arguments.clone();
        let options = ApprovalDialog::options_for(&tool, target.as_deref());
        self.set_status(AppStatus::WaitingApproval);
        self.approval_dialog = Some(ApprovalDialog {
            id,
            interaction: None,
            tool,
            target,
            permission_kind: None,
            background_task_id: Some(background_task_id),
            selected: 0,
            options,
            diff: Some(preview),
            diff_scroll: 0,
        });
        true
    }

    pub(crate) fn push_pending_workflow_notification(
        &mut self,
        notification: PendingWorkflowNotification,
    ) -> bool {
        push_pending_workflow_notification_unique(
            &mut self.pending_workflow_notifications,
            notification,
        )
    }

    pub fn show_conversation(&mut self) {
        self.panel_mode = PanelMode::Conversation;
    }

    /// Flip the tasks dock between collapsed and expanded. Unlike
    /// `show_agents`, this never touches `panel_mode`: the
    /// dock lives in the activity area above the composer and layers over
    /// the transcript instead of replacing it.
    pub fn toggle_tasks_dock(&mut self) {
        self.tasks_dock_expanded = !self.tasks_dock_expanded;
    }

    pub fn collapse_tasks_dock(&mut self) {
        self.tasks_dock_expanded = false;
    }

    /// Whether the dock is both expanded and actually on screen right now.
    /// `tasks_dock_expanded` alone is just the user's toggle state; the dock
    /// only renders in the activity area under `PanelMode::Conversation` or
    /// `PanelMode::Agents` (`activity_lines`, `ui.rs`) — e.g. `/workflows`
    /// covers it without clearing the flag. Anything that needs to know
    /// whether the dock is visible (rendering, Esc handling) must go
    /// through this method rather than reading `tasks_dock_expanded`
    /// directly, so the two can never independently drift apart.
    pub fn tasks_dock_visible(&self) -> bool {
        self.conversation_includes_dock()
            && self.tasks_dock_expanded
            && matches!(self.panel_mode, PanelMode::Conversation | PanelMode::Agents)
    }

    pub(crate) fn apply_workflow_tasks_update(&mut self, tasks: Vec<BackgroundTaskSummary>) {
        self.update_workflow_panel(tasks);
        self.announce_visible_agent_lines();
    }

    pub(crate) fn update_workflow_panel(&mut self, tasks: Vec<BackgroundTaskSummary>) {
        // Only update the parent snapshot when Main is focused. While a child
        // is attached the background_workflow_tasks holds the parent baseline
        // used by apply_surface_projection_state for dock merging; overwriting
        // it with incoming projection data would corrupt the sibling-switch
        // invariant established by ChildProjectionReset.
        if self.conversation_target().task_id().is_none() {
            self.background_workflow_tasks = tasks.clone();
        }
        let was_suppressing_background_output = self.suppress_background_main_session_output;
        let has_backgrounded_running_main_session =
            tasks.iter().any(is_backgrounded_running_main_session);
        let had_backgrounded_approval_main_session = self
            .workflow_tasks()
            .iter()
            .any(is_backgrounded_approval_main_session);
        let has_backgrounded_approval_main_session =
            tasks.iter().any(is_backgrounded_approval_main_session);
        self.suppress_background_main_session_output = has_backgrounded_running_main_session;
        if has_backgrounded_running_main_session {
            self.set_status(AppStatus::Idle);
        }
        let should_reveal_background_task =
            has_backgrounded_running_main_session && !was_suppressing_background_output;
        let should_reveal_background_approval =
            has_backgrounded_approval_main_session && !had_backgrounded_approval_main_session;
        let selected_was_backgrounded_main_session = self
            .selected_workflow_task()
            .is_some_and(is_backgrounded_running_main_session);
        let selected_task_id = self.selected_workflow_task().map(|task| task.id.clone());
        self.replace_dock_tasks(tasks);
        self.refresh_open_task_transcript();
        if should_reveal_background_approval {
            // A background approval must surface without stealing the
            // transcript: expand the dock in place rather than switching
            // panel_mode to the full Workflows panel.
            self.tasks_dock_expanded = true;
            if let Some(task_id) = self
                .workflow_tasks()
                .iter()
                .find(|task| is_backgrounded_approval_main_session(task))
                .map(|task| task.id.clone())
            {
                self.workflow_panel.select_task_id(&task_id);
            }
        } else if should_reveal_background_task {
            self.tasks_dock_expanded = true;
            if let Some(task_id) = self
                .workflow_tasks()
                .iter()
                .find(|task| is_backgrounded_running_main_session(task))
                .map(|task| task.id.clone())
            {
                self.workflow_panel.select_task_id(&task_id);
            }
        } else if let Some(selected_task_id) = selected_task_id
            && let Some(selected_task) = self.selected_workflow_task()
            && selected_task.id == selected_task_id
        {
            let selected_is_now_foregrounded = selected_was_backgrounded_main_session
                && is_foregrounded_running_main_session(selected_task);
            if selected_is_now_foregrounded && self.tasks_dock_expanded {
                self.tasks_dock_expanded = false;
            }
        }
        self.learn_command_ends_from_tasks();
    }

    pub(crate) fn announce_visible_agent_lines(&mut self) {
        if !self.side_conversation_visible {
            self.sync_subagent_transcript_messages();
            self.emit_subagent_terminal_notices();
        }
    }

    pub(crate) fn visible_conversation_tasks(&self) -> &[BackgroundTaskSummary] {
        if self.conversation_target().task_id().is_some() {
            &self.focused_workflow_tasks
        } else {
            self.workflow_tasks()
        }
    }

    fn emit_subagent_terminal_notices(&mut self) {
        let notices = self
            .visible_conversation_tasks()
            .iter()
            .filter(|task| task.task_type == TaskType::Subagent)
            .filter_map(|task| {
                if self.announced_subagent_terminals.contains(&task.id) {
                    return None;
                }
                Some((task.id.clone(), crate::subagent_lines::ended(task)?))
            })
            .collect::<Vec<_>>();
        for (id, notice) in notices {
            self.announced_subagent_terminals.insert(id);
            self.finish_assistant_stream();
            self.push_message(ChatMessage::System {
                text: notice,
                expanded: false,
            });
        }
    }

    /// Refresh only the agent/task workspace from an inactive attachment.
    /// The focused child transcript remains the visible conversation.
    pub(crate) fn apply_background_tasks_update(&mut self, tasks: Vec<BackgroundTaskSummary>) {
        if self.conversation_target().task_id().is_some() {
            self.background_workflow_tasks = tasks.clone();
            self.update_workflow_panel(crate::state_reducer::merge_background_task_snapshots(
                &tasks,
                &self.focused_workflow_tasks,
            ));
            return;
        }
        self.background_workflow_tasks = tasks.clone();
        self.replace_dock_tasks(tasks);
        self.learn_command_ends_from_tasks();
    }

    fn replace_dock_tasks(&mut self, tasks: Vec<BackgroundTaskSummary>) {
        let selected_run = crate::surfaces::goals_workflows::selected_run(self);
        self.workflow_panel.replace_tasks(tasks);
        if let Some(task_id) = selected_run {
            crate::surfaces::goals_workflows::restore_run_selection(self, &task_id);
        }
        self.refresh_agent_display_tasks();
    }

    #[cfg(test)]
    pub(crate) fn replace_workflow_tasks_for_test(&mut self, tasks: Vec<BackgroundTaskSummary>) {
        self.workflow_panel.replace_tasks(tasks);
        self.refresh_agent_display_tasks();
    }

    #[cfg(test)]
    pub(crate) fn apply_workflow_tasks_for_test(&mut self, tasks: Vec<BackgroundTaskSummary>) {
        self.apply_workflow_tasks_update(tasks);
    }

    #[cfg(test)]
    pub(crate) fn select_workflow_index_for_test(&mut self, selected: usize) {
        self.workflow_panel.select_index(selected);
    }

    fn refresh_open_task_transcript(&mut self) {
        let Some(current) = self.task_transcript.as_ref() else {
            return;
        };
        let Some(expected_revision) = self
            .workflow_panel
            .tasks()
            .iter()
            .find(|task| task.id == current.request.task_id)
            .and_then(|task| task.publication_revision)
            .filter(|revision| *revision > current.request.expected_revision)
        else {
            return;
        };
        let request = TaskTranscriptRequest {
            task_id: current.request.task_id.clone(),
            expected_revision,
        };
        if let Some(view) = self.task_transcript.as_mut() {
            view.request = request.clone();
        }
        let _ = self.event_tx.send(UserAction::ReadTaskTranscript(request));
    }
}

pub(crate) fn push_pending_workflow_notification_unique(
    queue: &mut VecDeque<PendingWorkflowNotification>,
    notification: PendingWorkflowNotification,
) -> bool {
    if queue.iter().any(|pending| pending.id == notification.id) {
        return false;
    }
    queue.push_back(notification);
    true
}

pub(crate) fn sort_workflow_tasks_for_panel(
    mut tasks: Vec<BackgroundTaskSummary>,
) -> Vec<BackgroundTaskSummary> {
    // A row keeps its place whatever it does. Summaries that carry the
    // order their tasks were submitted in (`sequence`) come first, in that
    // order; the rest follow by creation, then task id. The hosted TUI's
    // rows all come from the surface projection, which carries no sequence
    // (`workflow_task_summaries` sets 0), so there they are in creation
    // order, and two created in the same millisecond are in task id order.
    tasks.sort_by(|left, right| {
        (left.sequence == 0)
            .cmp(&(right.sequence == 0))
            .then_with(|| left.sequence.cmp(&right.sequence))
            .then_with(|| left.created_at_ms.cmp(&right.created_at_ms))
            .then_with(|| left.id.cmp(&right.id))
    });
    tasks
}

fn is_backgrounded_running_main_session(task: &BackgroundTaskSummary) -> bool {
    task.task_type == orca_core::task_types::TaskType::MainSession
        && task.status == orca_core::task_types::TaskStatus::Running
        && task.is_backgrounded
}

/// A task other than a subagent that waits on a tool approval; the tasks dock
/// counts these on its approval row, and Enter or a click there opens one.
pub(crate) fn is_pending_background_approval(task: &BackgroundTaskSummary) -> bool {
    task.task_type != orca_core::task_types::TaskType::Subagent
        && task.status == orca_core::task_types::TaskStatus::ApprovalRequired
        && task.pending_tool_call.is_some()
}

fn is_backgrounded_approval_main_session(task: &BackgroundTaskSummary) -> bool {
    task.task_type == orca_core::task_types::TaskType::MainSession
        && task.status == orca_core::task_types::TaskStatus::ApprovalRequired
        && task.is_backgrounded
        && task.pending_tool_call.is_some()
}

fn is_foregrounded_running_main_session(task: &BackgroundTaskSummary) -> bool {
    task.task_type == orca_core::task_types::TaskType::MainSession
        && task.status == orca_core::task_types::TaskStatus::Running
        && !task.is_backgrounded
}

#[cfg(test)]
mod tests {
    use orca_core::task_types::TaskLifetime;
    use orca_core::task_types::{BackgroundTaskSummary, TaskStatus, TaskType};

    use super::{TaskTreeKeyResult, WorkflowPanelState};
    use crate::protocol::TaskTranscriptRequest;

    fn workflow_task(id: &str, activity_at_ms: i64) -> BackgroundTaskSummary {
        BackgroundTaskSummary {
            id: id.to_string(),
            parent_task_id: None,
            task_type: TaskType::Workflow,
            status: TaskStatus::Running,
            is_backgrounded: false,
            lifetime: TaskLifetime::Task,
            description: id.to_string(),
            created_at_ms: activity_at_ms,
            sequence: 0,
            started_at_ms: Some(activity_at_ms),
            completed_at_ms: None,
            command: None,
            agent_type: None,
            server: None,
            tool: None,
            pending_tool_call: None,
            name: Some(id.to_string()),
            workflow_run_id: Some(format!("run-{id}")),
            phase_count: Some(1),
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
            subagent_child_thread_id: None,
            subagent_batch_id: None,
            subagent_batch_size: None,
            subagent_turn: None,
            last_activity_at_ms: Some(activity_at_ms),
            continuation: None,
            result: None,
            error: None,
            retry_count: 0,
            output_truncated: false,
            publication_revision: None,
        }
    }

    fn sequenced_task(
        id: &str,
        sequence: u64,
        status: TaskStatus,
        activity_at_ms: i64,
    ) -> BackgroundTaskSummary {
        let mut task = workflow_task(id, activity_at_ms);
        task.sequence = sequence;
        task.status = status;
        task
    }

    fn ids(tasks: &[BackgroundTaskSummary]) -> Vec<&str> {
        tasks.iter().map(|task| task.id.as_str()).collect()
    }

    #[test]
    fn agents_keep_the_order_they_were_started_in() {
        let a = sequenced_task("a", 1, TaskStatus::Running, 10);
        let b = sequenced_task("b", 2, TaskStatus::Completed, 99);
        let c = sequenced_task("c", 3, TaskStatus::ApprovalRequired, 50);
        let sorted = super::sort_workflow_tasks_for_panel(vec![c.clone(), b.clone(), a.clone()]);
        assert_eq!(ids(&sorted), ["a", "b", "c"]);

        // Activity does not move a row.
        let mut a_later = a.clone();
        a_later.last_activity_at_ms = Some(500);
        let sorted = super::sort_workflow_tasks_for_panel(vec![b, c, a_later]);
        assert_eq!(ids(&sorted), ["a", "b", "c"]);
    }

    #[test]
    fn tasks_with_no_sequence_follow_in_creation_order() {
        let mut x = sequenced_task("x", 0, TaskStatus::Running, 5);
        x.created_at_ms = 5;
        let mut y = sequenced_task("y", 0, TaskStatus::Running, 3);
        y.created_at_ms = 3;
        let mut a = sequenced_task("a", 1, TaskStatus::Running, 9);
        a.created_at_ms = 9;
        let sorted = super::sort_workflow_tasks_for_panel(vec![x, y, a]);
        assert_eq!(ids(&sorted), ["a", "y", "x"]);
    }

    #[test]
    fn workflow_panel_owner_sorts_preserves_selection_and_clears() {
        let mut panel = WorkflowPanelState::default();
        let started = |id: &str, sequence: u64, activity_at_ms: i64| {
            let mut task = workflow_task(id, activity_at_ms);
            task.sequence = sequence;
            task
        };
        panel.replace_tasks(vec![started("later", 2, 20), started("first", 1, 10)]);
        panel.select_index(1);
        assert_eq!(
            panel.selected_task().map(|task| task.id.as_str()),
            Some("later")
        );

        panel.replace_tasks(vec![started("later", 2, 30), started("new", 3, 40)]);
        assert_eq!(
            panel.selected_task().map(|task| task.id.as_str()),
            Some("later")
        );

        panel.select_index(usize::MAX);
        assert_eq!(panel.selected(), 1);
        assert_eq!(
            panel.selected_task().map(|task| task.id.as_str()),
            Some("new")
        );

        panel.reset_for_session();
        panel.select_index(usize::MAX);
        assert!(panel.tasks().is_empty());
        assert_eq!(panel.selected(), 0);
    }

    #[test]
    fn task_tree_flattens_only_expanded_children_and_repairs_selection_by_id() {
        let mut panel = WorkflowPanelState::default();
        panel.replace_task_tree_for_test(vec![
            workflow_task_with_parent("root", None),
            workflow_task_with_parent("child", Some("root")),
            workflow_task_with_parent("grandchild", Some("child")),
            workflow_task_with_parent("sibling", None),
        ]);

        assert_eq!(
            panel.visible_task_rows_for_test(),
            vec![("root", 0), ("sibling", 0)]
        );
        panel.select_task_id_for_test("root");
        assert_eq!(
            panel.handle_tree_key(crossterm::event::KeyCode::Right),
            TaskTreeKeyResult::Handled
        );
        assert_eq!(
            panel.visible_task_rows_for_test(),
            vec![("root", 0), ("child", 1), ("sibling", 0)]
        );
        assert_eq!(
            panel.selected_task().map(|task| task.id.as_str()),
            Some("child")
        );

        panel.replace_task_tree_for_test(vec![
            workflow_task_with_parent("sibling", None),
            workflow_task_with_parent("root", None),
            workflow_task_with_parent("child", Some("root")),
            workflow_task_with_parent("grandchild", Some("child")),
        ]);
        assert_eq!(
            panel.selected_task().map(|task| task.id.as_str()),
            Some("child")
        );
    }

    #[test]
    fn task_tree_left_collapses_before_selecting_parent() {
        let mut panel = WorkflowPanelState::default();
        panel.replace_task_tree_for_test(vec![
            workflow_task_with_parent("root", None),
            workflow_task_with_parent("child", Some("root")),
        ]);
        panel.select_task_id_for_test("root");
        assert_eq!(
            panel.handle_tree_key(crossterm::event::KeyCode::Right),
            TaskTreeKeyResult::Handled
        );
        assert_eq!(
            panel.selected_task().map(|task| task.id.as_str()),
            Some("child")
        );
        assert_eq!(
            panel.handle_tree_key(crossterm::event::KeyCode::Left),
            TaskTreeKeyResult::Handled
        );
        assert_eq!(
            panel.selected_task().map(|task| task.id.as_str()),
            Some("root")
        );
        assert_eq!(
            panel.handle_tree_key(crossterm::event::KeyCode::Left),
            TaskTreeKeyResult::Handled
        );
        assert_eq!(
            panel.selected_task().map(|task| task.id.as_str()),
            Some("root")
        );
        assert_eq!(panel.visible_task_rows_for_test(), vec![("root", 0)]);
    }

    #[test]
    fn task_tree_keeps_malformed_parent_references_visible_as_roots() {
        let mut panel = WorkflowPanelState::default();
        panel.replace_task_tree_for_test(vec![
            workflow_task_with_parent("missing-parent", Some("not-present")),
            workflow_task_with_parent("cycle-a", Some("cycle-b")),
            workflow_task_with_parent("cycle-b", Some("cycle-a")),
        ]);

        assert_eq!(
            panel.visible_task_rows_for_test(),
            vec![("cycle-a", 0), ("cycle-b", 0), ("missing-parent", 0)]
        );
    }

    #[test]
    fn child_enter_returns_typed_request_without_a_transcript_path() {
        let mut panel = WorkflowPanelState::default();
        let mut child = workflow_task_with_parent("child", None);
        child.task_type = TaskType::Subagent;
        child.publication_revision = Some(7);
        panel.replace_task_tree_for_test(vec![child]);

        assert_eq!(
            panel.handle_tree_key(crossterm::event::KeyCode::Enter),
            TaskTreeKeyResult::OpenTranscript(TaskTranscriptRequest {
                task_id: "child".to_string(),
                expected_revision: 7,
            })
        );
    }

    #[test]
    fn child_without_a_publication_revision_does_not_issue_an_unfenced_request() {
        let mut panel = WorkflowPanelState::default();
        let mut child = workflow_task_with_parent("child", None);
        child.task_type = TaskType::Subagent;
        panel.replace_task_tree_for_test(vec![child]);

        assert_eq!(
            panel.handle_tree_key(crossterm::event::KeyCode::Enter),
            TaskTreeKeyResult::Handled
        );
    }

    fn workflow_task_with_parent(id: &str, parent_task_id: Option<&str>) -> BackgroundTaskSummary {
        let mut task = workflow_task(id, 1);
        task.parent_task_id = parent_task_id.map(str::to_string);
        task
    }
}
