use std::borrow::Cow;
use std::collections::HashSet;

use chrono::{DateTime, Utc};
use orca_core::task_types::TaskStatus;
use orca_runtime::history::SessionSummary;
use ratatui::{Frame, layout::Rect, text::Line};
use unicode_width::UnicodeWidthStr;

use crate::agent_workspace::{AgentWorkspaceRow, agent_workspace_rows};
use crate::chrome::{self, HINT_SEPARATOR, MetaField, TREE_COLLAPSED, TREE_EXPANDED};
use crate::session_catalog::{ProjectKey, SessionCatalog};
use crate::theme::Theme;
use crate::types::AppState;

pub(crate) const SHORTCUTS: &[(char, &str)] = &[('r', "retry")];

#[derive(Default)]
pub(crate) struct ThreadsState {
    pub catalog: Option<SessionCatalog>,
    pub loading: super::catalog_loading::CatalogLoading,
    pub query: String,
    pub query_cursor: usize,
    pub selected: usize,
    pub selection_moved: bool,
    pub selected_id: Option<RowIdentity>,
    pub scroll: usize,
    pub current_project_collapsed: bool,
    previous_rows: Vec<RowIdentity>,
    pub expanded: HashSet<ProjectKey>,
    pub reveal_selection: bool,
    pub hits: Vec<(Rect, RowIdentity)>,
    pub page_height: u16,
    pub notice: Option<String>,
}

#[derive(Clone, Copy, Eq, PartialEq)]
pub(crate) enum ConsoleEntry {
    GoalsWorkflows,
    Skills,
    Mcp,
    Settings,
    Usage,
}

impl ConsoleEntry {
    const ALL: [Self; 5] = [
        Self::GoalsWorkflows,
        Self::Skills,
        Self::Mcp,
        Self::Settings,
        Self::Usage,
    ];

    fn label(self) -> &'static str {
        match self {
            Self::GoalsWorkflows => "Goals & workflows",
            Self::Skills => "Skills",
            Self::Mcp => "MCP",
            Self::Settings => "Settings",
            Self::Usage => "Usage",
        }
    }
}

#[derive(Clone, Eq, PartialEq)]
pub(crate) enum RowIdentity {
    NewThread,
    Project(ProjectKey),
    CurrentProject,
    Current,
    Saved(String),
    Agent(String),
    Entry(ConsoleEntry),
}

pub(crate) enum ThreadRow<'a> {
    NewThread,
    Project {
        key: Cow<'a, ProjectKey>,
        label: &'a str,
        count: usize,
        expanded: bool,
        current: bool,
    },
    Current {
        session_id: Option<&'a str>,
    },
    Session {
        summary: &'a SessionSummary,
        current: bool,
        context: bool,
    },
    Agent {
        task: AgentWorkspaceRow<'a>,
    },
    SavedChild {
        summary: &'a SessionSummary,
    },
    Entry(ConsoleEntry),
}

impl ThreadRow<'_> {
    pub(crate) fn identity(&self) -> RowIdentity {
        match self {
            Self::NewThread => RowIdentity::NewThread,
            Self::Project { current: true, .. } => RowIdentity::CurrentProject,
            Self::Project { key, .. } => RowIdentity::Project(key.as_ref().clone()),
            Self::Current {
                session_id: Some(id),
            } => RowIdentity::Saved((*id).into()),
            Self::Current { session_id: None } => RowIdentity::Current,
            Self::Session { summary, .. } | Self::SavedChild { summary } => {
                RowIdentity::Saved(crate::session_picker_actions::session_selector(summary))
            }
            Self::Agent { task } => match task.identity() {
                crate::agent_workspace::AgentWorkspaceIdentity::Task(id) => RowIdentity::Agent(id),
                crate::agent_workspace::AgentWorkspaceIdentity::WorkflowAgent {
                    call_id, ..
                } => RowIdentity::Agent(call_id),
            },
            Self::Entry(entry) => RowIdentity::Entry(*entry),
        }
    }

    pub fn height(&self) -> u16 {
        match self {
            Self::Session { .. } | Self::Current { .. } => 2,
            _ => 1,
        }
    }
}

impl ThreadsState {
    pub(crate) fn selected_index(&self, rows: &[ThreadRow<'_>]) -> Option<usize> {
        let locate = |id: &RowIdentity| rows.iter().position(|row| row.identity() == *id);
        if let Some(id) = &self.selected_id {
            locate(id).or_else(|| {
                let previous = self
                    .previous_rows
                    .iter()
                    .position(|row| row == id)
                    .unwrap_or(self.selected);
                self.previous_rows[..previous.min(self.previous_rows.len())]
                    .iter()
                    .rev()
                    .find_map(locate)
                    .or(Some(0))
            })
        } else {
            Some(self.selected.min(rows.len().saturating_sub(1)))
        }
    }
}

pub(crate) fn thread_rows<'a>(
    state: &'a AppState,
    threads: &'a ThreadsState,
) -> Vec<ThreadRow<'a>> {
    let mut rows = vec![ThreadRow::NewThread];
    let needle = threads.query.to_lowercase();
    let current_id = state.current_session_id();
    let current_title = state
        .current_session_title()
        .unwrap_or("Current conversation");
    let matches = |title: &str| title.to_lowercase().contains(&needle);
    let projects = threads
        .catalog
        .as_ref()
        .map_or_else(Vec::new, SessionCatalog::projects);
    let has_current = projects.iter().any(|project| project.current);
    if !has_current && matches(current_title) {
        let key = ProjectKey::Saved(state.workspace_path.clone());
        let expanded = !needle.is_empty() || !threads.current_project_collapsed;
        rows.push(ThreadRow::Project {
            key: Cow::Owned(key),
            label: &state.workspace_path,
            count: 1,
            expanded,
            current: true,
        });
        if expanded {
            rows.push(ThreadRow::Current {
                session_id: current_id,
            });
            push_agents(state, &mut rows);
        }
    }
    for project in projects {
        let show_live = project.current
            && matches(current_title)
            && !project
                .sessions
                .iter()
                .any(|session| Some(session.session_id.as_str()) == current_id);
        let sessions: Vec<_> = project
            .sessions
            .into_iter()
            .filter_map(|session| {
                let context = !matches(&session.title);
                let children = threads.catalog.as_ref().map_or_else(Vec::new, |catalog| {
                    catalog
                        .children_of(&session.session_id)
                        .into_iter()
                        .filter(|child| !context || matches(&child.title))
                        .collect::<Vec<_>>()
                });
                (!context || !children.is_empty()).then_some((session, context, children))
            })
            .collect();
        if sessions.is_empty() && !show_live {
            continue;
        }
        let expanded = !needle.is_empty()
            || if project.current {
                !threads.current_project_collapsed
            } else {
                threads.expanded.contains(project.key.as_ref())
            };
        rows.push(ThreadRow::Project {
            key: project.key,
            label: project.label,
            count: sessions.len() + usize::from(show_live),
            expanded,
            current: project.current,
        });
        if !expanded {
            continue;
        }
        if show_live {
            rows.push(ThreadRow::Current {
                session_id: current_id,
            });
            push_agents(state, &mut rows);
        }
        for (summary, context, children) in sessions {
            let current = Some(summary.session_id.as_str()) == current_id;
            rows.push(ThreadRow::Session {
                summary,
                current,
                context,
            });
            if current && !context {
                push_agents(state, &mut rows);
            } else {
                rows.extend(
                    children
                        .into_iter()
                        .map(|summary| ThreadRow::SavedChild { summary }),
                );
            }
        }
    }
    rows.extend(ConsoleEntry::ALL.into_iter().map(ThreadRow::Entry));
    rows
}

fn push_agents<'a>(state: &'a AppState, rows: &mut Vec<ThreadRow<'a>>) {
    rows.extend(
        agent_workspace_rows(state.visible_conversation_tasks())
            .into_iter()
            .filter(|task| matches!(task, AgentWorkspaceRow::Subagent { .. }))
            .map(|task| ThreadRow::Agent { task }),
    );
}

fn row_lines(
    row: &ThreadRow<'_>,
    state: &AppState,
    theme: &Theme,
    selected: bool,
    width: u16,
    now: DateTime<Utc>,
) -> Vec<Line<'static>> {
    let single =
        |title: &str| vec![chrome::item_lines(theme, selected, None, title, &[], width)[0].clone()];
    let child = |title: &str, status: &str| {
        let suffix = format!("{HINT_SEPARATOR}{status}");
        let budget = usize::from(width).saturating_sub(4 + suffix.width());
        let title =
            chrome::truncate_renderer_width(&crate::command_surface::single_line(title), budget);
        single(&format!("  {title}{suffix}"))
    };
    let current_marker = || chrome::surface_item_marker(theme.accent_style());
    match row {
        ThreadRow::NewThread => single("+ New thread"),
        ThreadRow::Entry(entry) => single(entry.label()),
        ThreadRow::Project {
            label,
            count,
            expanded,
            ..
        } => {
            let tree = if *expanded {
                TREE_EXPANDED
            } else {
                TREE_COLLAPSED
            };
            let suffix = if *expanded {
                String::new()
            } else {
                format!("{HINT_SEPARATOR}{count}")
            };
            let budget = usize::from(width).saturating_sub(2 + tree.width() + suffix.width());
            let label = chrome::truncate_renderer_width(
                &crate::command_surface::single_line(label),
                budget,
            );
            single(&format!("{tree}{label}{suffix}"))
        }
        ThreadRow::Current { .. } => chrome::item_lines(
            theme,
            selected,
            Some(current_marker()),
            state
                .current_session_title()
                .unwrap_or("Current conversation"),
            &[MetaField {
                text: state.model_name.clone(),
                priority: 1,
            }],
            width,
        )
        .to_vec(),
        ThreadRow::Session {
            summary,
            current,
            context,
        } => {
            let mut meta = vec![MetaField {
                text: chrome::relative_time(summary.updated_at, now),
                priority: 2,
            }];
            if let Some(model) = &summary.model {
                meta.push(MetaField {
                    text: model.clone(),
                    priority: 1,
                });
            }
            let mut lines = chrome::item_lines(
                theme,
                selected,
                current.then(current_marker),
                &crate::command_surface::single_line(&summary.title),
                &meta,
                width,
            )
            .to_vec();
            if *context {
                for span in &mut lines[0].spans {
                    span.style = span.style.patch(theme.muted_style());
                }
            }
            lines
        }
        ThreadRow::Agent {
            task: AgentWorkspaceRow::Subagent { task, .. },
        } => {
            let status = if task.status.is_active() {
                "running"
            } else if task.status == TaskStatus::Completed {
                "done"
            } else {
                "failed"
            };
            child(&task.description, status)
        }
        ThreadRow::Agent { .. } => Vec::new(),
        ThreadRow::SavedChild { summary } => child(
            &summary.title,
            &chrome::relative_time(summary.updated_at, now),
        ),
    }
}

pub(crate) fn render(frame: &mut Frame, area: Rect, state: &mut AppState, theme: &Theme) {
    super::catalog_loading::request(state, false);
    let mut console = state.console.take().expect("console is open");
    let focused = console.focus == super::ConsoleFocus::Threads;
    let threads = &mut console.threads;
    let mut y = area.y;
    let rows = thread_rows(state, threads);
    let selected = threads.selected_index(&rows);
    let notice = threads.notice.as_deref().map_or_else(Vec::new, |notice| {
        crate::display_text::wrap_to_display_width(notice, usize::from(area.width))
    });
    let content_bottom = area.bottom().saturating_sub(notice.len() as u16);
    let page_height = content_bottom.saturating_sub(area.y + 3);
    let mut scroll = threads.scroll.min(rows.len().saturating_sub(1));
    if let Some(selected) = selected
        && (threads.reveal_selection || selected != threads.selected)
    {
        scroll = scroll.min(selected);
        while scroll < selected
            && rows[scroll.max(1)..=selected]
                .iter()
                .map(|row| usize::from(row.height()))
                .sum::<usize>()
                > usize::from(page_height)
        {
            scroll += 1;
        }
    }
    let now = Utc::now();
    let mut hits = Vec::new();
    frame.render_widget(
        Line::styled("Threads", theme.accent_style()),
        Rect::new(area.x, y, area.width, 1),
    );
    y += 1;
    frame.render_widget(
        row_lines(
            &rows[0],
            state,
            theme,
            focused && selected == Some(0),
            area.width,
            now,
        )[0]
        .clone(),
        Rect::new(area.x, y, area.width, 1),
    );
    hits.push((Rect::new(area.x, y, area.width, 1), RowIdentity::NewThread));
    y += 1;
    frame.render_widget(
        chrome::search_line(
            theme,
            &threads.query,
            "Search threads",
            threads.query_cursor,
            focused,
            area.width,
        ),
        Rect::new(area.x, y, area.width, 1),
    );
    y += 1;
    for (index, row) in rows.iter().enumerate().skip(scroll.max(1)) {
        if row.height() > content_bottom.saturating_sub(y) {
            break;
        }
        let area = Rect::new(area.x, y, area.width, row.height());
        frame.render_widget(
            ratatui::widgets::Paragraph::new(row_lines(
                row,
                state,
                theme,
                focused && selected == Some(index),
                area.width,
                now,
            )),
            area,
        );
        hits.push((area, row.identity()));
        y += row.height();
    }
    for (offset, line) in notice.into_iter().enumerate() {
        frame.render_widget(
            Line::styled(line, theme.muted_style()),
            Rect::new(area.x, content_bottom + offset as u16, area.width, 1),
        );
    }
    let previous_rows: Vec<_> = rows.iter().map(ThreadRow::identity).collect();
    if let Some(selected) = selected {
        let id = previous_rows[selected].clone();
        threads.selected = selected;
        threads.selected_id = Some(id);
    }
    threads.previous_rows = previous_rows;
    threads.scroll = scroll;
    threads.reveal_selection = false;
    threads.hits = hits;
    threads.page_height = page_height;
    state.console = Some(console);
}
