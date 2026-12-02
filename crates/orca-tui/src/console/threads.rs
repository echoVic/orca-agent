use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::ops::Deref;
use std::sync::Arc;

use chrono::{DateTime, Utc};
use orca_runtime::history::SessionSummary;
use ratatui::{Frame, layout::Rect, text::Line};
use unicode_width::UnicodeWidthStr;

use crate::chrome::{self, HINT_SEPARATOR, MetaField, TREE_COLLAPSED, TREE_EXPANDED};
use crate::session_catalog::{ProjectKey, SessionCatalog};
use crate::theme::Theme;
use crate::types::AppState;

pub(crate) const SHORTCUTS: &[(char, &str)] = &[('r', "retry")];

#[derive(Default)]
pub(crate) struct ThreadsState {
    pub catalog: Option<SessionCatalog>,
    #[cfg(test)]
    pub projection_builds: std::cell::Cell<usize>,
    pub loading: super::catalog_loading::CatalogLoading,
    pub query: String,
    pub query_cursor: usize,
    pub selected: usize,
    pub selection_moved: bool,
    pub resume_query: bool,
    pub new_thread_notice: bool,
    pub selected_id: Option<RowIdentity>,
    pub scroll: usize,
    pub current_project_collapsed: bool,
    previous_rows: Option<Arc<ThreadRows>>,
    projection: RefCell<Option<ThreadProjection>>,
    pub expanded: HashSet<ProjectKey>,
    pub search_collapsed: HashSet<ProjectKey>,
    pub reveal_selection: bool,
    pub hits: Vec<(Rect, RowIdentity)>,
    pub page_height: u16,
    pub notice: Option<String>,
}

#[derive(Clone, Copy, Eq, Hash, PartialEq)]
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

#[derive(Clone, Eq, Hash, PartialEq)]
pub(crate) enum RowIdentity {
    NewThread,
    Project(ProjectKey),
    CurrentProject,
    Current(Option<String>),
    Saved(String),
    Entry(ConsoleEntry),
}

pub(crate) enum ThreadRow {
    NewThread,
    Project {
        key: ProjectKey,
        label: String,
        count: usize,
        expanded: bool,
        current: bool,
    },
    Current {
        session_id: Option<String>,
    },
    Session {
        summary: Arc<SessionSummary>,
        current: bool,
    },
    Entry(ConsoleEntry),
}

impl ThreadRow {
    pub(crate) fn identity(&self) -> RowIdentity {
        match self {
            Self::NewThread => RowIdentity::NewThread,
            Self::Project { current: true, .. } => RowIdentity::CurrentProject,
            Self::Project { key, .. } => RowIdentity::Project(key.clone()),
            Self::Current { session_id } => RowIdentity::Current(session_id.clone()),
            Self::Session { summary, .. } => RowIdentity::Saved(
                crate::session_picker_actions::session_catalog_identity(summary).to_owned(),
            ),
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

pub(crate) struct ThreadRows {
    rows: Vec<ThreadRow>,
    identities: Vec<RowIdentity>,
    positions: HashMap<RowIdentity, usize>,
}

impl Deref for ThreadRows {
    type Target = [ThreadRow];

    fn deref(&self) -> &Self::Target {
        &self.rows
    }
}

struct ThreadProjection {
    catalog: Option<u64>,
    workspace: String,
    query: String,
    current_id: Option<String>,
    title: Option<String>,
    current_project_collapsed: bool,
    expanded: HashSet<ProjectKey>,
    search_collapsed: HashSet<ProjectKey>,
    rows: Arc<ThreadRows>,
}

impl ThreadRows {
    pub(crate) fn position(&self, id: &RowIdentity) -> Option<usize> {
        self.positions.get(id).copied()
    }
}

impl ThreadsState {
    pub(crate) fn selected_index(&self, rows: &ThreadRows) -> Option<usize> {
        let locate = |id: &RowIdentity| rows.positions.get(id).copied();
        if let Some(id) = &self.selected_id {
            locate(id).or_else(|| {
                self.previous_rows
                    .as_ref()
                    .and_then(|previous| {
                        let index = previous.positions.get(id).copied().unwrap_or(self.selected);
                        previous.identities[..index.min(previous.len())]
                            .iter()
                            .rev()
                            .find_map(locate)
                    })
                    .or(Some(0))
            })
        } else {
            Some(self.selected.min(rows.len().saturating_sub(1)))
        }
    }
}

pub(crate) fn main_session(
    state: &AppState,
) -> &crate::surface_projection::SurfaceSessionProjectionState {
    if state.conversation_target().task_id().is_some() {
        &state.main_session_behind_child
    } else {
        &state.surface_session
    }
}

pub(crate) fn thread_rows(state: &AppState, threads: &ThreadsState) -> Arc<ThreadRows> {
    let catalog = threads.catalog.as_ref().map(SessionCatalog::revision);
    let current_id = main_session(state).session_id();
    let title = main_session(state).title();
    let mut cache = threads.projection.borrow_mut();
    if let Some(previous) = cache.as_ref()
        && previous.catalog == catalog
        && previous.workspace == state.workspace_path
        && previous.query == threads.query
        && previous.current_id.as_deref() == current_id
        && previous.title.as_deref() == title
        && previous.current_project_collapsed == threads.current_project_collapsed
        && previous.expanded == threads.expanded
        && previous.search_collapsed == threads.search_collapsed
    {
        return previous.rows.clone();
    }
    let rows = build_rows(state, threads);
    let identities: Vec<_> = rows.iter().map(ThreadRow::identity).collect();
    let mut positions = HashMap::with_capacity(identities.len());
    for (index, (row, id)) in rows.iter().zip(&identities).enumerate() {
        positions.entry(id.clone()).or_insert(index);
        if let ThreadRow::Session {
            summary,
            current: true,
            ..
        } = row
        {
            positions
                .entry(RowIdentity::Current(Some(summary.session_id.clone())))
                .or_insert(index);
        }
    }
    let rows = Arc::new(ThreadRows {
        rows,
        identities,
        positions,
    });
    *cache = Some(ThreadProjection {
        catalog,
        workspace: state.workspace_path.clone(),
        query: threads.query.clone(),
        current_id: current_id.map(str::to_owned),
        title: title.map(str::to_owned),
        current_project_collapsed: threads.current_project_collapsed,
        expanded: threads.expanded.clone(),
        search_collapsed: threads.search_collapsed.clone(),
        rows: rows.clone(),
    });
    rows
}

fn build_rows(state: &AppState, threads: &ThreadsState) -> Vec<ThreadRow> {
    #[cfg(test)]
    threads
        .projection_builds
        .set(threads.projection_builds.get() + 1);
    let mut rows = vec![ThreadRow::NewThread];
    let needle = threads.query.to_lowercase();
    let current_id = main_session(state).session_id();
    let current_title = main_session(state)
        .title()
        .unwrap_or("Current conversation");
    let matches = |title: &str| title.to_lowercase().contains(&needle);
    let projects = threads
        .catalog
        .as_ref()
        .map_or_else(Vec::new, SessionCatalog::projects);
    let unique_current_id = current_id.filter(|&id| {
        projects
            .iter()
            .flat_map(|project| &project.sessions)
            .filter(|session| session.session_id == id)
            .take(2)
            .count()
            == 1
    });
    let has_current = projects.iter().any(|project| project.current);
    if !has_current && matches(current_title) {
        let key = ProjectKey::Saved(state.workspace_path.clone());
        let expanded = if needle.is_empty() {
            !threads.current_project_collapsed
        } else {
            !threads.search_collapsed.contains(&key)
        };
        rows.push(ThreadRow::Project {
            key,
            label: state.workspace_path.clone(),
            count: 1,
            expanded,
            current: true,
        });
        if expanded {
            rows.push(ThreadRow::Current {
                session_id: current_id.map(str::to_owned),
            });
        }
    }
    for project in projects {
        let show_live = project.current
            && matches(current_title)
            && !project
                .sessions
                .iter()
                .any(|session| Some(session.session_id.as_str()) == unique_current_id);
        let sessions: Vec<_> = project
            .sessions
            .into_iter()
            .filter(|session| matches(&session.title))
            .collect();
        if sessions.is_empty() && !show_live {
            continue;
        }
        let expanded = if !needle.is_empty() {
            !threads.search_collapsed.contains(project.key.as_ref())
        } else if project.current {
            !threads.current_project_collapsed
        } else {
            threads.expanded.contains(project.key.as_ref())
        };
        rows.push(ThreadRow::Project {
            key: project.key.into_owned(),
            label: project.label.to_owned(),
            count: sessions.len() + usize::from(show_live),
            expanded,
            current: project.current,
        });
        if !expanded {
            continue;
        }
        if show_live {
            rows.push(ThreadRow::Current {
                session_id: current_id.map(str::to_owned),
            });
        }
        for summary in sessions {
            let current = Some(summary.session_id.as_str()) == unique_current_id;
            rows.push(ThreadRow::Session {
                summary: Arc::new(summary.clone()),
                current,
            });
        }
    }
    rows.extend(ConsoleEntry::ALL.into_iter().map(ThreadRow::Entry));
    rows
}

fn row_lines(
    row: &ThreadRow,
    state: &AppState,
    theme: &Theme,
    selected: bool,
    width: u16,
    now: DateTime<Utc>,
) -> Vec<Line<'static>> {
    let single =
        |title: &str| vec![chrome::item_lines(theme, selected, None, title, &[], width)[0].clone()];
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
            let display = crate::display_text::path_for_display(std::path::Path::new(label));
            let label = chrome::truncate_renderer_width(
                &crate::command_surface::single_line(&display),
                budget,
            );
            single(&format!("{tree}{label}{suffix}"))
        }
        ThreadRow::Current { .. } => chrome::item_lines(
            theme,
            selected,
            Some(current_marker()),
            main_session(state)
                .title()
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
    if selected != Some(0) {
        threads.new_thread_notice = false;
    }
    let new_thread_notice = if threads.new_thread_notice {
        crate::display_text::wrap_to_display_width(
            "The current conversation is still running. Finish or stop it to start a new thread.",
            usize::from(area.width),
        )
    } else {
        Vec::new()
    };
    let notice = threads.notice.as_deref().map_or_else(Vec::new, |notice| {
        crate::display_text::wrap_to_display_width(notice, usize::from(area.width))
    });
    let content_bottom = area.bottom().saturating_sub(notice.len() as u16);
    let page_height = content_bottom.saturating_sub(area.y + 3 + new_thread_notice.len() as u16);
    let mut scroll = threads.scroll.min(rows.len().saturating_sub(1));
    if let Some(selected) = selected
        && (threads.reveal_selection || selected != threads.selected)
    {
        let mut remaining = page_height.saturating_sub(rows[selected].height());
        let first = scroll.max(1).min(selected);
        scroll = selected;
        for index in (first..selected).rev() {
            let Some(next) = remaining.checked_sub(rows[index].height()) else {
                break;
            };
            remaining = next;
            scroll = index;
        }
    }
    let now = Utc::now();
    let mut hits = Vec::new();
    frame.render_widget(
        Line::styled(
            if state.conversation_target().task_id().is_some() {
                "Threads · Esc to return to main"
            } else {
                "Threads"
            },
            theme.accent_style(),
        ),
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
    for line in new_thread_notice {
        frame.render_widget(
            Line::styled(line, theme.muted_style()),
            Rect::new(area.x, y, area.width, 1),
        );
        y += 1;
    }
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
    if let Some(selected) = selected {
        let id = rows.identities[selected].clone();
        threads.selected = selected;
        threads.selected_id = Some(id);
    }
    threads.previous_rows = Some(rows);
    threads.scroll = scroll;
    threads.reveal_selection = false;
    threads.hits = hits;
    threads.page_height = page_height;
    state.console = Some(console);
}
