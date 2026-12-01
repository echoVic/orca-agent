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

#[derive(Default)]
pub(crate) struct ThreadsState {
    pub catalog: Option<SessionCatalog>,
    pub query: String,
    pub query_cursor: usize,
    pub selected: usize,
    pub scroll: usize,
    pub collapsed: HashSet<ProjectKey>,
    pub expanded: HashSet<ProjectKey>,
    pub reveal_selection: bool,
    pub hits: Vec<(Rect, usize)>,
    pub page_height: u16,
    pub notice: Option<String>,
}

#[derive(Clone, Copy)]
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

pub(crate) enum ThreadRow<'a> {
    NewThread,
    Project {
        key: Cow<'a, ProjectKey>,
        label: &'a str,
        count: usize,
        expanded: bool,
        current: bool,
    },
    Current,
    Session {
        summary: &'a SessionSummary,
        current: bool,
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
    pub fn height(&self) -> u16 {
        match self {
            Self::Session { .. } | Self::Current => 2,
            _ => 1,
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
        let expanded = !needle.is_empty() || !threads.collapsed.contains(&key);
        rows.push(ThreadRow::Project {
            key: Cow::Owned(key),
            label: &state.workspace_path,
            count: 1,
            expanded,
            current: true,
        });
        if expanded {
            rows.push(ThreadRow::Current);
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
            .filter(|session| matches(&session.title))
            .collect();
        if sessions.is_empty() && !show_live {
            continue;
        }
        let expanded = !needle.is_empty()
            || if project.current {
                !threads.collapsed.contains(project.key.as_ref())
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
            rows.push(ThreadRow::Current);
            push_agents(state, &mut rows);
        }
        for summary in sessions {
            let current = Some(summary.session_id.as_str()) == current_id;
            rows.push(ThreadRow::Session { summary, current });
            if current {
                push_agents(state, &mut rows);
            } else if let Some(catalog) = threads.catalog.as_ref() {
                rows.extend(
                    catalog
                        .children_of(&summary.session_id)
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
        ThreadRow::Current => chrome::item_lines(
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
        ThreadRow::Session { summary, current } => {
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
            chrome::item_lines(
                theme,
                selected,
                current.then(current_marker),
                &crate::command_surface::single_line(&summary.title),
                &meta,
                width,
            )
            .to_vec()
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
    let mut console = state.console.take().expect("console is open");
    let focused = console.focus == super::ConsoleFocus::Threads;
    let threads = &mut console.threads;
    if threads.catalog.is_none() && threads.notice.is_none() {
        threads.load_catalog(&state.workspace_path);
    }
    let mut y = area.y;
    let rows = thread_rows(state, threads);
    let selected = threads.selected.min(rows.len().saturating_sub(1));
    let notice = threads.notice.clone();
    let content_bottom = area.bottom().saturating_sub(u16::from(notice.is_some()));
    let page_height = content_bottom.saturating_sub(area.y + 3);
    let mut scroll = threads.scroll.min(rows.len().saturating_sub(1));
    if threads.reveal_selection {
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
            focused && selected == 0,
            area.width,
            now,
        )[0]
        .clone(),
        Rect::new(area.x, y, area.width, 1),
    );
    hits.push((Rect::new(area.x, y, area.width, 1), 0));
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
                focused && selected == index,
                area.width,
                now,
            )),
            area,
        );
        hits.push((area, index));
        y += row.height();
    }
    if let Some(notice) = notice {
        frame.render_widget(
            Line::styled(
                chrome::truncate_renderer_width(&notice, usize::from(area.width)),
                theme.muted_style(),
            ),
            Rect::new(area.x, content_bottom, area.width, 1),
        );
    }
    threads.selected = selected;
    threads.scroll = scroll;
    threads.reveal_selection = false;
    threads.hits = hits;
    threads.page_height = page_height;
    state.console = Some(console);
}

impl ThreadsState {
    pub fn load_catalog(&mut self, workspace: &str) {
        #[cfg(test)]
        if !crate::session_catalog::has_test_pages() {
            return;
        }
        let query = (!self.query.is_empty()).then_some(self.query.as_str());
        match SessionCatalog::open(workspace, query, false) {
            Ok(catalog) => {
                self.catalog = Some(catalog);
                self.notice = None;
            }
            Err(error) => {
                self.notice = Some(format!("Could not load saved conversations: {error}"))
            }
        }
    }
}
