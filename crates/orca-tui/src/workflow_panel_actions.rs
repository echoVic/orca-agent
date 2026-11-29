use crossterm::event::KeyCode;
use orca_core::task_types::{BackgroundTaskSummary, TaskStatus, TaskType};

use crate::background_tasks::is_terminal_task_status;
use crate::command_surface::SurfaceOutcome;
use crate::protocol::UserAction;
use crate::types::AppState;
use crate::workflow_panel::{TaskTreeKeyResult, WorkflowVisibleTask};

#[derive(Clone, Copy)]
pub(crate) enum WorkflowAction {
    Approve,
    ReadTranscript,
    Stop,
    Foreground,
    Expand,
    Collapse,
}

impl WorkflowAction {
    pub(crate) const ALL: [Self; 6] = [
        Self::Approve,
        Self::ReadTranscript,
        Self::Stop,
        Self::Foreground,
        Self::Expand,
        Self::Collapse,
    ];

    pub(crate) fn key(self) -> char {
        match self {
            Self::Approve => 'a',
            Self::ReadTranscript => 'r',
            Self::Stop => 's',
            Self::Foreground => 'f',
            Self::Expand => 'x',
            Self::Collapse => 'z',
        }
    }

    pub(crate) fn available(self, row: &WorkflowVisibleTask<'_>) -> bool {
        let task = row.task;
        match self {
            Self::Approve => has_approval(task),
            Self::ReadTranscript => {
                task.task_type == TaskType::Subagent
                    && task.publication_revision.is_some()
                    && !has_approval(task)
            }
            Self::Stop => !is_terminal_task_status(task.status),
            Self::Foreground => {
                task.task_type == TaskType::MainSession
                    && task.status == TaskStatus::Running
                    && task.is_backgrounded
            }
            Self::Expand => row.has_children,
            Self::Collapse => row.expanded || row.depth > 0,
        }
    }
}

pub(crate) fn run(
    state: &mut AppState,
    task: BackgroundTaskSummary,
    action: WorkflowAction,
) -> (SurfaceOutcome, Option<String>) {
    let outcome = match action {
        WorkflowAction::Approve => {
            if state.open_background_approval_dialog(&task) {
                SurfaceOutcome::Close
            } else {
                SurfaceOutcome::Stay
            }
        }
        WorkflowAction::ReadTranscript => {
            state.workflow_panel.ensure_task_visible(&task.id);
            state.workflow_panel.select_task_id(&task.id);
            let TaskTreeKeyResult::OpenTranscript(request) =
                state.handle_workflow_tree_key(KeyCode::Enter)
            else {
                return (SurfaceOutcome::Stay, None);
            };
            state.show_agents();
            state.select_agent_workspace_task(&task.id);
            state.begin_task_transcript_request(request.clone());
            SurfaceOutcome::CloseAndDispatch(UserAction::ReadTaskTranscript(request))
        }
        WorkflowAction::Stop => SurfaceOutcome::Dispatch(UserAction::StopTask { task_id: task.id }),
        WorkflowAction::Foreground => {
            SurfaceOutcome::CloseAndDispatch(UserAction::ForegroundTask { task_id: task.id })
        }
        WorkflowAction::Expand | WorkflowAction::Collapse => {
            state.workflow_panel.ensure_task_visible(&task.id);
            state.workflow_panel.select_task_id(&task.id);
            state.handle_workflow_tree_key(match action {
                WorkflowAction::Expand => KeyCode::Right,
                _ => KeyCode::Left,
            });
            return (
                SurfaceOutcome::Stay,
                state.selected_workflow_task().map(|task| task.id.clone()),
            );
        }
    };
    (outcome, None)
}

fn has_approval(task: &BackgroundTaskSummary) -> bool {
    task.status == TaskStatus::ApprovalRequired && task.pending_tool_call.is_some()
}
