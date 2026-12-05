use std::collections::HashSet;

use crossbeam_channel::Sender;
use orca_core::task_types::{BackgroundTaskSummary, TaskStatus, TaskType};
use orca_runtime::history::SessionSummary;
use ratatui::{
    Frame,
    layout::{Position, Rect},
    text::{Line, Span},
};
use unicode_width::UnicodeWidthStr;

use super::{ConsoleFocus, DetailsTab, preview, review};
use crate::agent_workspace::{AgentWorkspaceRow, agent_workspace_rows};
use crate::chrome::{self, HINT_SEPARATOR, TREE_COLLAPSED, TREE_EXPANDED};
use crate::protocol::UserAction;
use crate::session_picker_actions::session_catalog_identity;
use crate::theme::Theme;
use crate::types::AppState;

const BACKGROUND_LIMIT: usize = 5;

#[derive(Clone, Eq, PartialEq)]
enum RowId {
    Detail(DetailsTab),
    Subagents,
    Background,
    LiveAgent(String),
    SavedAgent(String),
    Task(String),
    ToggleBackgroundLimit,
}

#[derive(Default)]
pub(crate) struct OverviewState {
    selected: Option<RowId>,
    scroll: usize,
    subagents_collapsed: bool,
    background_collapsed: bool,
    background_expanded: bool,
    hits: Vec<(Rect, RowId)>,
    pub(crate) shell_output: Option<ShellOutput>,
}

pub(crate) struct ShellOutput {
    id: String,
    pub(crate) scroll: super::details::DetailsScroll,
}

enum Row<'a> {
    Detail(DetailsTab, String),
    Section(RowId, &'static str, usize, bool),
    LiveAgent(&'a BackgroundTaskSummary),
    SavedAgent(&'a SessionSummary),
    Task(&'a BackgroundTaskSummary),
    ToggleBackgroundLimit(bool),
}

impl Row<'_> {
    fn id(&self) -> RowId {
        match self {
            Self::Detail(tab, _) => RowId::Detail(*tab),
            Self::Section(id, ..) => id.clone(),
            Self::LiveAgent(task) => RowId::LiveAgent(task.id.clone()),
            Self::SavedAgent(summary) => {
                RowId::SavedAgent(session_catalog_identity(summary).to_owned())
            }
            Self::Task(task) => RowId::Task(task.id.clone()),
            Self::ToggleBackgroundLimit(_) => RowId::ToggleBackgroundLimit,
        }
    }
}

fn rows(state: &AppState) -> Vec<Row<'_>> {
    let console = state.console.as_ref().expect("console is open");
    let review = console.review.last_stats.map_or_else(|| "No changes".to_owned(), |(added, removed, partial)| {
        if added == 0 && removed == 0 && !partial && matches!(&console.review.state, review::ReviewState::Ready(snapshot) if snapshot.files.is_empty()) {
            "No changes".to_owned()
        } else {
            format!("{}+{added} −{removed}", if partial { "≥" } else { "" })
        }
    });
    let mut rows = vec![Row::Detail(DetailsTab::Review, review)];
    if let Some((_, plan, _)) =
        super::details::latest_plan(state).filter(|(_, plan, _)| !plan.is_empty())
    {
        let noun = if plan.len() == 1 { "step" } else { "steps" };
        rows.push(Row::Detail(
            DetailsTab::Plan,
            format!("{} {noun}", plan.len()),
        ));
    }
    let usage = state.usage();
    let spend = crate::surfaces::usage_status::money(usage.estimated_cost_usd);
    let cache = super::details::cache_percent(usage.cache_tokens, usage.input_tokens);
    rows.push(Row::Detail(
        DetailsTab::Usage,
        format!("{spend}{HINT_SEPARATOR}cache {cache:.0}%"),
    ));

    let previewed_id = preview::overview_session_id(state);
    let child_open = state.conversation_target().task_id();
    let active_tasks = if previewed_id.is_some() {
        &[]
    } else if child_open.is_some() {
        &state.background_workflow_tasks
    } else {
        state.agent_display_tasks()
    };
    let workspace = agent_workspace_rows(active_tasks);
    let live: Vec<_> = workspace
        .iter()
        .filter_map(|row| match row {
            AgentWorkspaceRow::Subagent { task, .. } => Some(*task),
            _ => None,
        })
        .collect();
    let live_children: HashSet<_> = live
        .iter()
        .filter_map(|task| task.subagent_child_thread_id.as_deref())
        .collect();
    let catalog = if previewed_id.is_some() {
        console.threads.visible_catalog()
    } else {
        console.threads.catalog.as_ref()
    };
    let saved: Vec<_> = catalog
        .into_iter()
        .zip(previewed_id.or_else(|| crate::console::threads::main_session(state).session_id()))
        .flat_map(|(catalog, id)| catalog.children_of(id))
        .filter(|summary| !live_children.contains(summary.session_id.as_str()))
        .collect();
    let count = live.len() + saved.len();
    if count > 0 {
        let collapsed = console.overview.subagents_collapsed;
        rows.push(Row::Section(
            RowId::Subagents,
            "Subagents",
            count,
            collapsed,
        ));
        if !collapsed {
            rows.extend(live.into_iter().map(Row::LiveAgent));
            rows.extend(saved.into_iter().map(Row::SavedAgent));
        }
    }

    let background = workspace.iter().filter_map(|row| match row {
        AgentWorkspaceRow::BackgroundTask { task, .. } => Some(*task),
        _ => None,
    });
    // Main-conversation shell commands live alongside the task workspace's list.
    let shell = state.command_tasks().iter().filter(|_| {
        previewed_id.is_none()
            && (child_open.is_some() || state.conversation_target().task_id().is_none())
    });
    let mut background: Vec<_> = background.chain(shell).collect();
    background.sort_by(|left, right| {
        (left.created_at_ms, &left.id).cmp(&(right.created_at_ms, &right.id))
    });
    if !background.is_empty() {
        let collapsed = console.overview.background_collapsed;
        let count = background.len();
        rows.push(Row::Section(
            RowId::Background,
            "Background tasks",
            count,
            collapsed,
        ));
        if !collapsed {
            let expanded = console.overview.background_expanded;
            if !expanded {
                background.truncate(BACKGROUND_LIMIT);
            }
            rows.extend(background.into_iter().map(Row::Task));
            if count > BACKGROUND_LIMIT {
                rows.push(Row::ToggleBackgroundLimit(expanded));
            }
        }
    }
    rows
}

pub(crate) fn task_status(status: TaskStatus) -> &'static str {
    if status == TaskStatus::Completed {
        "done"
    } else {
        crate::ui::task_status_label(status)
    }
}

fn task_name(task: &BackgroundTaskSummary) -> &str {
    task.name.as_deref().unwrap_or(&task.description)
}

fn task_line(task: &BackgroundTaskSummary, width: u16, open: bool) -> String {
    let status = task_status(task.status);
    let suffix = if open {
        format!("{HINT_SEPARATOR}{status}{HINT_SEPARATOR}open")
    } else {
        format!("{HINT_SEPARATOR}{status}")
    };
    let width = usize::from(width).saturating_sub(6 + suffix.width());
    let name = crate::command_surface::single_line(task_name(task));
    format!(
        "  {}{suffix}",
        chrome::truncate_renderer_width(&name, width)
    )
}

impl OverviewState {
    pub(crate) fn clear_hits(&mut self) {
        self.hits.clear();
    }

    fn index(&self, rows: &[Row<'_>]) -> usize {
        self.selected
            .as_ref()
            .and_then(|id| rows.iter().position(|row| row.id() == *id))
            .unwrap_or(0)
    }
}

pub(crate) fn render(frame: &mut Frame, area: Rect, state: &mut AppState, theme: &Theme) {
    let console = state.console.as_ref().unwrap();
    let child_open = state.conversation_target().task_id();
    let rows = rows(state);
    let selected = console.overview.index(&rows);
    let focused = console.focus == ConsoleFocus::Details;
    let height = usize::from(area.height.saturating_sub(1));
    let scroll = console
        .overview
        .scroll
        .min(selected)
        .max(selected.saturating_add(1).saturating_sub(height));
    let mut hits = Vec::new();
    frame.render_widget(
        Line::styled("Overview", theme.accent_style()),
        Rect { height: 1, ..area },
    );
    for (index, row) in rows.iter().enumerate().skip(scroll).take(height) {
        let y = area.y + 1 + (index - scroll) as u16;
        let rect = Rect::new(area.x, y, area.width, 1);
        let mut marker = None;
        let title = match row {
            Row::Detail(tab, summary) => format!("{}{HINT_SEPARATOR}{summary}", tab.label()),
            Row::Section(_, name, count, collapsed) => {
                let tree = if *collapsed {
                    TREE_COLLAPSED
                } else {
                    TREE_EXPANDED
                };
                format!("{tree}{name}{HINT_SEPARATOR}{count}")
            }
            Row::LiveAgent(task) | Row::Task(task) => {
                marker = Some(chrome::surface_item_marker(
                    theme.task_status_style(task.status),
                ));
                task_line(task, area.width, child_open == Some(task.id.as_str()))
            }
            Row::SavedAgent(summary) => {
                format!("  {}", crate::command_surface::single_line(&summary.title))
            }
            Row::ToggleBackgroundLimit(true) => "  Show fewer".to_owned(),
            Row::ToggleBackgroundLimit(false) => "  See all".to_owned(),
        };
        let [line, _] = chrome::item_lines(
            theme,
            focused && index == selected,
            marker,
            &title,
            &[],
            area.width,
        );
        frame.render_widget(line, rect);
        hits.push((rect, row.id()));
    }
    let overview = &mut state.console.as_mut().unwrap().overview;
    overview.hits = hits;
    overview.scroll = scroll;
}

pub(crate) fn move_selection(state: &mut AppState, step: isize) {
    let rows = rows(state);
    let index = state.console.as_ref().unwrap().overview.index(&rows);
    let next = index.saturating_add_signed(step).min(rows.len() - 1);
    let id = rows[next].id();
    state.console.as_mut().unwrap().overview.selected = Some(id);
}

pub(crate) fn select_task_section(state: &mut AppState) {
    let rows = rows(state);
    let id = [RowId::Background, RowId::Subagents]
        .into_iter()
        .find(|id| {
            rows.iter()
                .any(|row| matches!(row, Row::Section(section, ..) if section == id))
        })
        .unwrap_or_else(|| rows[0].id());
    let overview = &mut state.console.as_mut().unwrap().overview;
    match id {
        RowId::Background => overview.background_collapsed = false,
        RowId::Subagents => overview.subagents_collapsed = false,
        _ => {}
    }
    overview.selected = Some(id);
}

pub(crate) fn open_selected(state: &mut AppState, action_tx: &Sender<UserAction>) {
    let rows = rows(state);
    let index = state.console.as_ref().unwrap().overview.index(&rows);
    let id = rows[index].id();
    activate(state, id, action_tx);
}

pub(crate) fn click(state: &mut AppState, position: Position, action_tx: &Sender<UserAction>) {
    let hit = state
        .console
        .as_ref()
        .unwrap()
        .overview
        .hits
        .iter()
        .find(|(area, _)| area.contains(position))
        .map(|(_, id)| id.clone());
    if let Some(id) = hit {
        activate(state, id, action_tx);
    }
}

fn activate(state: &mut AppState, id: RowId, action_tx: &Sender<UserAction>) {
    let rows = rows(state);
    let Some(row) = rows.into_iter().find(|row| row.id() == id) else {
        return;
    };
    let saved = match row {
        Row::SavedAgent(summary) => Some(summary.clone()),
        _ => None,
    };
    let shell = matches!(row, Row::Task(task) if task.task_type == TaskType::Shell);
    let console = state.console.as_mut().unwrap();
    if !shell {
        console.overview.shell_output = None;
    }
    console.overview.selected = Some(id.clone());
    match id {
        RowId::Detail(tab) => {
            console.details_tab = tab;
            if tab == DetailsTab::Review {
                review::refresh(state);
            }
        }
        RowId::Subagents => console.overview.subagents_collapsed ^= true,
        RowId::Background => console.overview.background_collapsed ^= true,
        RowId::LiveAgent(id) => {
            console.focus = ConsoleFocus::Center;
            preview::sync_preview(state);
            if state.conversation_target().task_id() == Some(id.as_str()) {
                state.clear_task_transcript();
                state.show_conversation();
            } else {
                crate::agent_workspace_actions::open_agent_task(state, action_tx, &id);
            }
        }
        RowId::SavedAgent(_) => {
            console.focus = ConsoleFocus::Center;
            preview::open_saved_agent(state, &saved.expect("saved agent row"));
        }
        RowId::Task(id) => {
            console.focus = ConsoleFocus::Center;
            if shell {
                console.overview.shell_output = Some(ShellOutput {
                    id,
                    scroll: Default::default(),
                });
            } else {
                state.show_agents();
                preview::close_saved_agent(state);
                preview::sync_preview(state);
                state.select_agent_workspace_task(&id);
            }
        }
        RowId::ToggleBackgroundLimit => console.overview.background_expanded ^= true,
    }
}

pub(crate) fn child_header(state: &AppState, theme: &Theme, width: u16) -> Option<Line<'static>> {
    let id = state.conversation_target().task_id()?;
    let (name, status) = if let Some(label) = state
        .child_input
        .as_ref()
        .and_then(|context| context.scheduled_label.as_deref())
    {
        (
            label,
            if state.status == crate::types::AppStatus::Running {
                "running"
            } else {
                "idle"
            },
        )
    } else {
        let task = state.workflow_tasks().iter().find(|task| task.id == id)?;
        (task_name(task), task_status(task.status))
    };
    let suffix = format!("{HINT_SEPARATOR}{status}");
    let prefix = "← Main · ";
    let budget = usize::from(width).saturating_sub(prefix.width() + suffix.width());
    let name = crate::command_surface::single_line(name);
    let name = chrome::truncate_renderer_width(&name, budget);
    let heading = format!("{prefix}{name}{suffix}");
    let hint = "Esc to return";
    let gap = usize::from(width).saturating_sub(chrome::renderer_cell_width(&heading) + hint.len());
    let mut line = Line::styled(heading, theme.accent_style());
    if gap >= 2 {
        line.spans.push(Span::raw(" ".repeat(gap)));
        line.spans.push(Span::styled(hint, theme.muted_style()));
    }
    Some(line)
}

pub(crate) fn child_header_hit(state: &AppState, position: Position) -> bool {
    state.conversation_target().task_id().is_some()
        && state.console.as_ref().is_some_and(|console| {
            console
                .child_header_area
                .is_some_and(|area| area.contains(position))
        })
}

pub(crate) fn shell_output_open(state: &AppState) -> bool {
    state.console_layout() != super::ConsoleLayout::Off
        && state
            .console
            .as_ref()
            .unwrap()
            .overview
            .shell_output
            .is_some()
}

pub(crate) fn close_shell_output(state: &mut AppState) -> bool {
    state
        .console
        .as_mut()
        .is_some_and(|console| console.overview.shell_output.take().is_some())
}

pub(crate) fn render_shell_output(
    frame: &mut Frame,
    area: Rect,
    state: &mut AppState,
    theme: &Theme,
) {
    state.viewport.stack_area = Some(area);
    let id = state
        .console
        .as_ref()
        .unwrap()
        .overview
        .shell_output
        .as_ref()
        .unwrap()
        .id
        .as_str();
    let task = state.command_tasks().iter().find(|task| task.id == id);
    let title = task.map_or(id, task_name);
    let heading = format!("← Main · {}", crate::command_surface::single_line(title));
    frame.render_widget(
        chrome::preview_banner(theme, &heading, area.width),
        Rect { height: 1, ..area },
    );
    let body = Rect {
        y: area.y + 1,
        height: area.height.saturating_sub(1),
        ..area
    };
    let message =
        state
            .transcript
            .messages
            .iter()
            .enumerate()
            .rev()
            .find_map(|(index, message)| {
                state
                    .command_row_task(index)
                    .is_some_and(|(task_id, _)| task_id == id)
                    .then_some(message)
            });
    let lines = if let Some(message) = message {
        crate::ui::build_lines_for_message_after(
            None,
            message,
            theme,
            usize::from(body.width),
            state.tick,
            true,
            None,
        )
    } else {
        vec![chrome::group_line(theme, "No command output yet.")]
    };
    let output = state
        .console
        .as_mut()
        .unwrap()
        .overview
        .shell_output
        .as_mut()
        .unwrap();
    let offset = output.scroll.fit(lines.len(), body.height);
    let visible = lines
        .into_iter()
        .skip(offset)
        .take(usize::from(body.height))
        .collect::<Vec<_>>();
    frame.render_widget(ratatui::widgets::Paragraph::new(visible), body);
}

#[cfg(test)]
mod tests {
    use super::{Row, rows};
    use orca_runtime::schedules::{LiveRun, SchedulesView};

    #[test]
    fn recurring_run_uses_its_start_time_in_both_agent_lists() {
        let run = LiveRun {
            task_id: "s1".into(),
            task_name: "Commit digest".into(),
            run_id: "run".into(),
            agent_task_id: "task-scheduled-run".into(),
            thread_id: Some("run-thread".into()),
            started_at_ms: 20,
        };
        let mut ordinary = crate::surface_projection::scheduled_run_summary(&run);
        ordinary.id = "ordinary".into();
        ordinary.description = "Ordinary agent".into();
        ordinary.created_at_ms = 10;
        ordinary.started_at_ms = Some(10);
        ordinary.subagent_child_thread_id = Some("ordinary-thread".into());
        let mut state = crate::types::AppState::new(
            crossbeam_channel::unbounded().0,
            "test".into(),
            "mock".into(),
            "/tmp".into(),
        );
        state.console = Some(Default::default());
        let background = serde_json::from_value(serde_json::json!({
            "id": "workflow", "type": "workflow", "status": "running",
            "description": "Background job", "createdAtMs": 5, "publicationRevision": 1,
        }))
        .unwrap();
        state.replace_workflow_tasks_for_test(vec![ordinary, background]);
        state.update(crate::protocol::TuiEvent::SchedulesUpdated(Some(
            SchedulesView {
                live: vec![run],
                ..Default::default()
            },
        )));
        let overview: Vec<_> = rows(&state)
            .into_iter()
            .filter_map(|row| match row {
                Row::LiveAgent(task) => Some((task.description.as_str(), task.started_at_ms)),
                _ => None,
            })
            .collect();
        let workspace: Vec<_> = state
            .agent_rows()
            .into_iter()
            .filter_map(|row| match row {
                crate::agent_workspace::AgentWorkspaceRow::Subagent { task, .. } => {
                    Some((task.description.as_str(), task.started_at_ms))
                }
                _ => None,
            })
            .collect();
        let expected = [
            ("Ordinary agent", Some(10)),
            ("Commit digest · scheduled", Some(20)),
        ];
        assert_eq!(overview, expected);
        assert_eq!(workspace, expected);
        assert!(
            rows(&state).iter().any(|row| {
                matches!(row, Row::Task(task) if task.description == "Background job")
            })
        );

        state.update(crate::protocol::TuiEvent::SchedulesUpdated(Some(
            SchedulesView::default(),
        )));
        let overview = rows(&state);
        assert!(overview.iter().any(|row| {
            matches!(row, Row::LiveAgent(task) if task.description == "Ordinary agent")
        }));
        assert!(!overview.iter().any(|row| {
            matches!(row, Row::LiveAgent(task) if task.description == "Commit digest · scheduled")
        }));
    }
}
