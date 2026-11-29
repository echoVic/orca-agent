use std::path::Path;

use orca_core::config::RunConfig;
use orca_core::goal_types::{ThreadGoalStatus, goal_status_label};
use orca_core::task_types::BackgroundTaskSummary;
use ratatui::text::Line;

use super::SurfaceCommand;
use crate::chrome::MetaField;
use crate::command_surface::{
    CommandSurface, ConfirmRequest, ItemMarker, SurfaceData, SurfaceItem, SurfaceKind,
    SurfaceOutcome, SurfaceView, open_surface, single_line,
};
use crate::protocol::UserAction;
use crate::types::AppState;
use crate::workflow_panel::WorkflowVisibleTask;
use crate::workflow_panel_actions::{self, WorkflowAction};

pub(crate) const GOAL: usize = 0;
pub(crate) const WORKFLOWS: usize = 1;
pub(crate) const SCRIPTS: usize = 2;
pub(super) const SHORTCUTS: &[(char, &str)] = &[
    ('e', "edit the goal"),
    ('t', "pause or resume the goal"),
    ('d', "clear the goal"),
    ('a', "review approval"),
    ('r', "read the transcript"),
    ('s', "stop the run"),
    ('f', "bring the run to the foreground"),
    ('x', "expand the run"),
    ('z', "collapse or go to the parent run"),
];

pub(crate) struct GoalsWorkflowsState {
    saved: Vec<(String, &'static str)>,
    scripts: String,
}

pub(crate) fn open(state: &mut AppState, config: &RunConfig, cwd: &Path, tab: usize) {
    let data = GoalsWorkflowsState {
        saved: crate::commands::discover_saved_workflows(cwd),
        scripts: crate::script_prompt::format_scripts(config),
    };
    let selected = if tab == WORKFLOWS
        && let Some(task) = state.selected_workflow_task()
        && let Some(index) = workflow_rows(state, &data, "")
            .iter()
            .position(|row| matches!(row, WorkflowRow::Run(row) if row.task.id == task.id))
    {
        index
    } else {
        0
    };
    open_surface(
        state,
        SurfaceKind::GoalsWorkflows,
        tab,
        "",
        SurfaceData::GoalsWorkflows(data),
    );
    state.command_surface.as_mut().unwrap().selected = selected;
}

#[cfg(test)]
pub(crate) fn open_workflows_for_test(state: &mut AppState) {
    open(
        state,
        &crate::test_support::test_run_config(),
        Path::new(&state.workspace_path.clone()),
        WORKFLOWS,
    );
}

enum WorkflowRow<'a> {
    Saved { name: &'a str, scope: &'a str },
    Run(WorkflowVisibleTask<'a>),
}

pub(crate) fn selected_run(state: &AppState) -> Option<String> {
    let surface = state
        .command_surface
        .as_ref()
        .filter(|surface| surface.tab == WORKFLOWS)?;
    let SurfaceData::GoalsWorkflows(data) = &surface.data else {
        return None;
    };
    match workflow_rows(state, data, &surface.query).get(surface.selected)? {
        WorkflowRow::Run(row) => Some(row.task.id.clone()),
        WorkflowRow::Saved { .. } => None,
    }
}

pub(crate) fn restore_run_selection(state: &mut AppState, task_id: &str) {
    let Some(mut surface) = state.command_surface.take() else {
        return;
    };
    if let SurfaceData::GoalsWorkflows(data) = &surface.data {
        let rows = workflow_rows(state, data, &surface.query);
        let index = rows
            .iter()
            .position(|row| matches!(row, WorkflowRow::Run(row) if row.task.id == task_id));
        surface.selected =
            index.unwrap_or_else(|| surface.selected.min(rows.len().saturating_sub(1)));
        if index.is_none() {
            surface.detail_scroll = 0;
        }
    }
    state.command_surface = Some(surface);
}

fn task_title(task: &BackgroundTaskSummary) -> &str {
    task.name.as_deref().unwrap_or(task.description.as_str())
}

fn workflow_rows<'a>(
    state: &'a AppState,
    data: &'a GoalsWorkflowsState,
    query: &str,
) -> Vec<WorkflowRow<'a>> {
    let query = query.to_lowercase();
    let runs = if query.is_empty() {
        state.workflow_visible_tasks()
    } else {
        state
            .workflow_panel
            .visible_tasks_matching(Some(&|task: &BackgroundTaskSummary| {
                task_title(task).to_lowercase().contains(&query)
                    || crate::ui::task_status_label(task.status).contains(&query)
            }))
    };
    data.saved
        .iter()
        .filter(|(name, scope)| name.to_lowercase().contains(&query) || scope.contains(&query))
        .map(|(name, scope)| WorkflowRow::Saved { name, scope })
        .chain(runs.into_iter().map(WorkflowRow::Run))
        .collect()
}

fn meta(text: impl Into<String>, priority: u8) -> MetaField {
    MetaField {
        text: text.into(),
        priority,
    }
}

fn hint(key: char) -> String {
    let verb = SHORTCUTS
        .iter()
        .find(|(binding, _)| *binding == key)
        .unwrap()
        .1;
    format!("Ctrl+{} to {verb}", key.to_ascii_uppercase())
}

fn goal_view(state: &AppState, surface: &CommandSurface, view: &mut SurfaceView) {
    let Some(goal) = state.current_goal() else {
        view.empty_text = "No goal is set. Use /goal <objective> to set one.".into();
        return;
    };
    view.empty_text = "No goal matches your search.".into();
    let status = goal_status_label(goal.status);
    let query = surface.query.to_lowercase();
    if !goal.objective.to_lowercase().contains(&query) && !status.contains(&query) {
        return;
    }
    view.items.push(SurfaceItem {
        id: goal.session_id.clone(),
        title: single_line(&goal.objective),
        meta: vec![meta(status, 5)],
        marker: match goal.status {
            ThreadGoalStatus::Active => Some(ItemMarker::Running),
            ThreadGoalStatus::Complete => Some(ItemMarker::Ok),
            _ => Some(ItemMarker::Warning),
        },
        group: None,
    });
    view.detail.extend(
        goal.objective
            .lines()
            .map(|line| Line::from(line.to_owned())),
    );
    let used = grouped_tokens(goal.tokens_used);
    let unit = if goal.token_budget.unwrap_or(goal.tokens_used) == 1 {
        "token"
    } else {
        "tokens"
    };
    let tokens = match goal.token_budget {
        Some(budget) => format!("{used} / {} {unit}", grouped_tokens(budget)),
        None => format!("{used} {unit}"),
    };
    let elapsed = match goal.time_used_seconds {
        seconds @ 60..=3599 => format!("{} min", seconds / 60),
        seconds => orca_core::goal_types::format_goal_elapsed_seconds(seconds),
    };
    view.detail
        .push(Line::from(format!("{tokens} · {elapsed}")));
    view.hints.extend([hint('e'), hint('d')]);
    if !goal.status.is_terminal() {
        let verb = if goal.status == ThreadGoalStatus::Active {
            "pause"
        } else {
            "resume"
        };
        view.hints.insert(1, format!("Ctrl+T to {verb} the goal"));
    }
}

fn grouped_tokens(tokens: i64) -> String {
    let digits = tokens.max(0).to_string();
    let mut grouped = String::new();
    for (index, digit) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            grouped.push(',');
        }
        grouped.push(digit);
    }
    grouped
}

fn workflows_view(
    state: &AppState,
    surface: &CommandSurface,
    data: &GoalsWorkflowsState,
    view: &mut SurfaceView,
) {
    let rows = workflow_rows(state, data, &surface.query);
    view.empty_text = if surface.query.is_empty() {
        "There are no saved workflows or runs yet."
    } else {
        "No workflows match your search."
    }
    .into();
    view.items = rows
        .iter()
        .map(|row| match row {
            WorkflowRow::Saved { name, scope } => SurfaceItem {
                id: format!("saved:{name}"),
                title: (*name).into(),
                meta: vec![meta(*scope, 5)],
                marker: None,
                group: Some("Saved workflows".into()),
            },
            WorkflowRow::Run(row) => {
                let tree_marker = match (row.has_children, row.expanded) {
                    (true, true) => crate::chrome::TREE_EXPANDED,
                    (true, false) => crate::chrome::TREE_COLLAPSED,
                    _ => "",
                };
                SurfaceItem {
                    id: format!("run:{}", row.task.id),
                    title: format!(
                        "{}{tree_marker}{}",
                        "  ".repeat(row.depth),
                        single_line(task_title(row.task))
                    ),
                    meta: vec![
                        meta(crate::ui::task_status_label(row.task.status), 5),
                        meta(crate::ui::task_type_label(row.task), 4),
                        meta(crate::ui::task_detail_label(row.task), 3),
                    ],
                    marker: None,
                    group: Some("Runs".into()),
                }
            }
        })
        .collect();
    match rows.get(surface.selected) {
        Some(WorkflowRow::Saved { name, .. }) => {
            view.detail
                .push(Line::from(format!("/workflow:{name} <arguments>")));
            view.hints.push("Enter to fill in the command".into());
        }
        Some(WorkflowRow::Run(row)) => {
            view.detail = crate::ui::workflow_surface_detail(row.task);
            for action in WorkflowAction::ALL {
                if action.available(row) {
                    view.hints.push(hint(action.key()));
                }
            }
        }
        None => {}
    }
}

pub(super) fn view(
    state: &AppState,
    surface: &CommandSurface,
    data: &GoalsWorkflowsState,
) -> SurfaceView {
    let mut view = SurfaceView {
        title: "Goals & workflows".into(),
        title_note: None,
        form_error: None,
        tabs: vec!["goal".into(), "workflows".into(), "scripts".into()],
        search_placeholder: format!("Search {}", ["goals", "workflows", "scripts"][surface.tab]),
        items: vec![],
        empty_text: "No scripts match your search.".into(),
        detail: vec![],
        hints: vec![],
    };
    match surface.tab {
        GOAL => goal_view(state, surface, &mut view),
        WORKFLOWS => workflows_view(state, surface, data, &mut view),
        SCRIPTS => {
            let mut lines = data.scripts.lines();
            if let Some(title) = lines.next()
                && data
                    .scripts
                    .to_lowercase()
                    .contains(&surface.query.to_lowercase())
            {
                view.items.push(SurfaceItem {
                    id: "scripts".into(),
                    title: title.into(),
                    meta: vec![],
                    marker: None,
                    group: None,
                });
                view.detail
                    .extend(lines.map(|line| Line::from(line.to_owned())));
            }
        }
        _ => unreachable!("goals and workflows tab"),
    }
    view.hints.push("Tab to switch tabs".into());
    view
}

pub(super) fn on_command(
    state: &mut AppState,
    surface: &mut CommandSurface,
    command: SurfaceCommand,
) -> SurfaceOutcome {
    let SurfaceData::GoalsWorkflows(data) = &surface.data else {
        return SurfaceOutcome::Stay;
    };
    match surface.tab {
        GOAL => {
            if goal_is_filtered(state, surface) {
                return SurfaceOutcome::Stay;
            }
            let Some(goal) = state.current_goal() else {
                return SurfaceOutcome::Stay;
            };
            match command {
                SurfaceCommand::Shortcut('e') => {
                    SurfaceOutcome::CloseAndPrefill("/goal edit ".into())
                }
                SurfaceCommand::Shortcut('t') if goal.status == ThreadGoalStatus::Active => {
                    SurfaceOutcome::Dispatch(UserAction::GoalPause)
                }
                SurfaceCommand::Shortcut('t') if !goal.status.is_terminal() => {
                    SurfaceOutcome::Dispatch(UserAction::GoalResume)
                }
                SurfaceCommand::Shortcut('d') => SurfaceOutcome::Confirm(ConfirmRequest {
                    title: "Clear the goal?".into(),
                    body: vec![single_line(&goal.objective)],
                    confirm_label: "Clear goal".into(),
                    action: UserAction::GoalClear.into(),
                }),
                _ => SurfaceOutcome::Stay,
            }
        }
        WORKFLOWS => {
            match (
                workflow_rows(state, data, &surface.query).get(surface.selected),
                command,
            ) {
                (Some(WorkflowRow::Saved { name, .. }), SurfaceCommand::Primary) => {
                    SurfaceOutcome::CloseAndPrefill(format!("/workflow:{name} "))
                }
                (Some(WorkflowRow::Run(row)), SurfaceCommand::Shortcut(key)) => {
                    let Some(action) = WorkflowAction::ALL
                        .into_iter()
                        .find(|action| action.key() == key && action.available(row))
                    else {
                        return SurfaceOutcome::Stay;
                    };
                    let task = row.task.clone();
                    let (outcome, selection) = workflow_panel_actions::run(state, task, action);
                    if let Some(task_id) = selection
                    && let Some(index) = workflow_rows(state, data, &surface.query).iter().position(|row| matches!(row, WorkflowRow::Run(row) if row.task.id == task_id))
                {
                    surface.selected = index;
                }
                    outcome
                }
                _ => SurfaceOutcome::Stay,
            }
        }
        _ => SurfaceOutcome::Stay,
    }
}

fn goal_is_filtered(state: &AppState, surface: &CommandSurface) -> bool {
    let query = surface.query.to_lowercase();
    state.current_goal().is_some_and(|goal| {
        !goal.objective.to_lowercase().contains(&query)
            && !goal_status_label(goal.status).contains(&query)
    })
}
