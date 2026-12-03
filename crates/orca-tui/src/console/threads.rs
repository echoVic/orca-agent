use std::cell::RefCell;
use std::cmp::Reverse;
use std::collections::{HashMap, HashSet};
use std::ops::Deref;
use std::sync::Arc;

use chrono::{DateTime, Utc};
use orca_runtime::history::SessionSummary;
use ratatui::{
    Frame,
    layout::Rect,
    text::{Line, Span},
};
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
    pub search: Option<ThreadSearch>,
    pub opened_result: Option<OpenedResult>,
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
    pub search_area: Option<Rect>,
    pub page_height: u16,
    pub notice: Option<String>,
}

pub(crate) struct OpenedResult {
    pub summary: Arc<SessionSummary>,
    pub row: Option<Arc<SessionSummary>>,
}

pub(crate) struct ThreadSearch {
    pub return_selection: Option<RowIdentity>,
    pub return_index: usize,
    pub return_scroll: usize,
    pub catalog: Option<SessionCatalog>,
    pub loading: super::catalog_loading::CatalogLoading,
    pub clicked: Option<RowIdentity>,
    pub opening: Option<Arc<SessionSummary>>,
    pub preview_requested: bool,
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
    Search,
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
    searching: bool,
    opened_row: Option<Arc<SessionSummary>>,
    rows: Arc<ThreadRows>,
}

impl ThreadRows {
    pub(crate) fn position(&self, id: &RowIdentity) -> Option<usize> {
        self.positions.get(id).copied()
    }
}

impl ThreadsState {
    pub(crate) fn visible_catalog(&self) -> Option<&SessionCatalog> {
        self.search
            .as_ref()
            .and_then(|search| search.catalog.as_ref())
            .or(self.catalog.as_ref())
    }

    pub(crate) fn selected_index(&self, rows: &ThreadRows) -> Option<usize> {
        if rows.is_empty() {
            return None;
        }
        let locate = |id: &RowIdentity| rows.positions.get(id).copied();
        if self.search.is_some() {
            return Some(self.selected_id.as_ref().and_then(locate).unwrap_or(0));
        }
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
    let catalog = threads.visible_catalog().map(SessionCatalog::revision);
    let opened_row = threads
        .opened_result
        .as_ref()
        .and_then(|opened| opened.row.as_ref());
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
        && previous.searching == threads.search.is_some()
        && match (&previous.opened_row, opened_row) {
            (Some(left), Some(right)) => Arc::ptr_eq(left, right),
            (None, None) => true,
            _ => false,
        }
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
        searching: threads.search.is_some(),
        opened_row: opened_row.cloned(),
        rows: rows.clone(),
    });
    rows
}

fn build_rows(state: &AppState, threads: &ThreadsState) -> Vec<ThreadRow> {
    #[cfg(test)]
    threads
        .projection_builds
        .set(threads.projection_builds.get() + 1);
    if threads.search.is_some() {
        return search_rows(state, threads);
    }

    let mut rows = vec![ThreadRow::NewThread];
    let current_id = main_session(state).session_id();
    let current_title = main_session(state)
        .title()
        .unwrap_or("Current conversation");
    let needle = threads.query.to_lowercase();
    let matches = |title: &str| title.to_lowercase().contains(&needle);
    let opened_row = threads
        .opened_result
        .as_ref()
        .and_then(|opened| opened.row.as_deref());
    let projects = threads.catalog.as_ref().map_or_else(Vec::new, |catalog| {
        catalog.threads_projects(opened_row, |session| matches(&session.title))
    });
    let unique_current_id = current_id.filter(|&id| {
        projects
            .iter()
            .flat_map(|project| &project.sessions)
            .filter(|session| session.session_id == id)
            .take(2)
            .count()
            == 1
    });
    if !projects.iter().any(|project| project.current) && matches(current_title) {
        let expanded = !threads.current_project_collapsed;
        rows.push(ThreadRow::Project {
            key: ProjectKey::Saved(state.workspace_path.clone()),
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
        let expanded = if !needle.is_empty() {
            !threads.search_collapsed.contains(project.key.as_ref())
        } else if project.current {
            !threads.current_project_collapsed
        } else {
            threads.expanded.contains(project.key.as_ref())
                || opened_row.is_some_and(|opened| {
                    project
                        .sessions
                        .iter()
                        .any(|session| session.session_id == opened.session_id)
                })
        };
        rows.push(ThreadRow::Project {
            key: project.key.into_owned(),
            label: project.label.to_owned(),
            count: project.sessions.len() + usize::from(show_live),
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
        rows.extend(
            project
                .sessions
                .into_iter()
                .map(|summary| ThreadRow::Session {
                    summary: Arc::new(summary.clone()),
                    current: Some(summary.session_id.as_str()) == unique_current_id,
                }),
        );
    }
    rows.extend(ConsoleEntry::ALL.into_iter().map(ThreadRow::Entry));
    rows
}

fn search_rows(state: &AppState, threads: &ThreadsState) -> Vec<ThreadRow> {
    let needle = threads.query.to_lowercase();
    let matches = |title: &str| title.to_lowercase().contains(&needle);
    let live = main_session(state);
    let current_id = live.session_id();
    let catalog = threads.visible_catalog();
    let sessions = catalog.map_or(&[][..], SessionCatalog::sessions);
    let unique_current_id = current_id.filter(|&id| {
        sessions
            .iter()
            .filter(|session| session.session_id == id)
            .take(2)
            .count()
            == 1
    });
    let mut matches_in_order: Vec<_> = sessions
        .iter()
        .filter(|session| matches(&session.title))
        .collect();
    if let Some(catalog) = catalog {
        matches_in_order.sort_by_key(|session| {
            (
                !catalog.is_project(session, &state.workspace_path),
                Reverse(session.updated_at),
                &session.session_id,
            )
        });
    }
    let live_matches = matches(live.title().unwrap_or("Current conversation"));
    let saved_live_matches = matches_in_order
        .iter()
        .any(|session| Some(session.session_id.as_str()) == unique_current_id);
    let mut rows = Vec::with_capacity(matches_in_order.len() + 1);
    if live_matches && !saved_live_matches {
        rows.push(ThreadRow::Current {
            session_id: current_id.map(str::to_owned),
        });
    }
    rows.extend(
        matches_in_order
            .into_iter()
            .map(|summary| ThreadRow::Session {
                summary: Arc::new(summary.clone()),
                current: Some(summary.session_id.as_str()) == unique_current_id,
            }),
    );
    rows
}

fn search_result_lines(
    row: &ThreadRow,
    state: &AppState,
    threads: &ThreadsState,
    theme: &Theme,
    selected: bool,
    width: u16,
    now: DateTime<Utc>,
) -> [Line<'static>; 2] {
    let current_title = || {
        main_session(state)
            .title()
            .unwrap_or("Current conversation")
    };
    let project_and_time = |cwd: &str, updated_at| {
        let time = chrome::relative_time(updated_at, now);
        let path = crate::display_text::path_for_display(std::path::Path::new(cwd));
        let budget = usize::from(width).saturating_sub(2 + HINT_SEPARATOR.width() + time.width());
        let project = crate::workspace_status::compact_cwd(&path, budget);
        format!("{project}{HINT_SEPARATOR}{time}")
    };
    let (title, current, meta) = match row {
        ThreadRow::Current { .. } => (
            current_title(),
            true,
            project_and_time(&state.workspace_path, now),
        ),
        ThreadRow::Session { summary, current } => {
            let meta = match summary
                .parent_id
                .as_deref()
                .filter(|_| summary.is_child_thread())
            {
                Some(parent_id) => {
                    let parent = threads.visible_catalog().and_then(|catalog| {
                        catalog
                            .sessions()
                            .iter()
                            .find(|candidate| candidate.session_id == parent_id)
                    });
                    let title = parent
                        .map(|parent| parent.title.as_str())
                        .or_else(|| {
                            (main_session(state).session_id() == Some(parent_id))
                                .then(current_title)
                        })
                        .unwrap_or("saved conversation");
                    format!("agent of {}", crate::command_surface::single_line(title))
                }
                None => project_and_time(&summary.cwd, summary.updated_at),
            };
            (summary.title.as_str(), *current, meta)
        }
        _ => unreachable!("search results contain conversations"),
    };
    let title = crate::command_surface::single_line(title);
    let mut lines = chrome::item_lines(
        theme,
        selected,
        current.then(|| chrome::surface_item_marker(theme.accent_style())),
        &title,
        &[MetaField {
            text: meta,
            priority: 1,
        }],
        width,
    );
    if !threads.query.is_empty() {
        let ranges = crate::transcript_search::case_insensitive_ranges(
            &title,
            &threads.query.to_lowercase(),
        );
        let mut indices = Vec::new();
        for range in ranges {
            let start = title[..range.start].chars().count() as u32;
            indices.extend(start..start + title[range].chars().count() as u32);
        }
        chrome::highlight_item_matches(theme, &mut lines[0], &indices);
    }
    lines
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

const SEARCH_HINTS: &[&str] = &["↑↓ to choose", "Enter to open", "Esc to close"];

pub(crate) fn render(frame: &mut Frame, area: Rect, state: &mut AppState, theme: &Theme) {
    super::catalog_loading::request(state, false);
    let focused = state.blocking_layer().is_none()
        && state.console.as_ref().unwrap().focus == super::ConsoleFocus::Threads;
    let mut console = state.console.take().expect("console is open");
    let threads = &mut console.threads;
    let searching = threads.search.is_some();
    let rows = thread_rows(state, threads);
    let selected = threads.selected_index(&rows);
    if selected != Some(0) || searching {
        threads.new_thread_notice = false;
    }
    let now = Utc::now();
    let mut hits = Vec::new();
    let mut y = area.y;
    frame.render_widget(
        Line::styled("Threads", theme.accent_style()),
        Rect::new(area.x, y, area.width, 1),
    );
    y += 1;
    if !searching {
        let new_thread_area = Rect::new(area.x, y, area.width, 1);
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
            new_thread_area,
        );
        hits.push((new_thread_area, RowIdentity::NewThread));
        y += 1;
        if threads.new_thread_notice {
            for line in crate::display_text::wrap_to_display_width(
                "The current conversation is still running. Finish or stop it to start a new thread.",
                usize::from(area.width),
            ) {
                frame.render_widget(
                    Line::styled(line, theme.muted_style()),
                    Rect::new(area.x, y, area.width, 1),
                );
                y += 1;
            }
        }
    }
    let search_area = Rect::new(area.x, y, area.width, 1);
    threads.search_area = Some(search_area);
    y += if searching {
        render_search(
            frame,
            search_area,
            threads,
            theme,
            focused,
            super::catalog_loading::search_pending(state, threads),
            rows.len(),
        )
    } else {
        frame.render_widget(
            chrome::search_line(theme, "", "Search threads", 0, false, area.width),
            search_area,
        );
        1
    };
    let hints = if searching {
        chrome::hint_sentences(theme, area.width, SEARCH_HINTS)
    } else {
        Vec::new()
    };
    let notice = threads.notice.as_deref().map_or_else(Vec::new, |notice| {
        crate::display_text::wrap_to_display_width(notice, usize::from(area.width))
    });
    let content_bottom = area
        .bottom()
        .saturating_sub((hints.len() + notice.len()) as u16);
    let page_height = content_bottom.saturating_sub(y);
    let first_row = usize::from(!searching);
    let mut scroll = threads.scroll.min(rows.len().saturating_sub(1));
    if let Some(selected) = selected
        && (threads.reveal_selection || selected != threads.selected)
    {
        let mut remaining = page_height.saturating_sub(rows[selected].height());
        let first = scroll.max(first_row).min(selected);
        scroll = selected;
        for index in (first..selected).rev() {
            let Some(next) = remaining.checked_sub(rows[index].height()) else {
                break;
            };
            remaining = next;
            scroll = index;
        }
    }
    for (index, row) in rows.iter().enumerate().skip(scroll.max(first_row)) {
        if row.height() > content_bottom.saturating_sub(y) {
            break;
        }
        let row_area = Rect::new(area.x, y, area.width, row.height());
        let selected = focused && selected == Some(index);
        let lines = if searching {
            search_result_lines(row, state, threads, theme, selected, area.width, now).to_vec()
        } else {
            row_lines(row, state, theme, selected, area.width, now)
        };
        frame.render_widget(ratatui::widgets::Paragraph::new(lines), row_area);
        hits.push((row_area, row.identity()));
        y += row.height();
    }
    if searching {
        hits.push((search_area, RowIdentity::Search));
    }
    for (offset, line) in notice
        .into_iter()
        .map(|line| Line::styled(line, theme.muted_style()))
        .chain(hints)
        .enumerate()
    {
        frame.render_widget(
            line,
            Rect::new(area.x, content_bottom + offset as u16, area.width, 1),
        );
    }
    if let Some(selected) = selected {
        threads.selected = selected;
        threads.selected_id = Some(rows.identities[selected].clone());
    }
    threads.previous_rows = Some(rows);
    threads.scroll = scroll;
    threads.reveal_selection = false;
    threads.hits = hits;
    threads.page_height = page_height;
    state.console = Some(console);
}

fn render_search(
    frame: &mut Frame,
    area: Rect,
    threads: &ThreadsState,
    theme: &Theme,
    focused: bool,
    pending: bool,
    count: usize,
) -> u16 {
    const PLACEHOLDER: &str = "Search conversations";
    let status = if pending {
        "Searching…".to_owned()
    } else if count == 0 {
        "No matches".to_owned()
    } else {
        format!("{count} matches")
    };
    let wrap_status = threads.query.is_empty()
        && PLACEHOLDER.width() + status.width() + 4 > usize::from(area.width);
    let status_width = status.width() as u16;
    let input_width = if wrap_status {
        area.width
    } else {
        area.width.saturating_sub(status_width + 2)
    };
    let (line, cursor) = chrome::search_line_with_cursor(
        theme,
        &threads.query,
        PLACEHOLDER,
        threads.query_cursor,
        focused,
        input_width,
    );
    frame.render_widget(
        line,
        Rect {
            width: input_width,
            ..area
        },
    );
    let status_area = Rect::new(
        area.right().saturating_sub(status_width),
        area.y + u16::from(wrap_status),
        status_width,
        1,
    );
    frame.render_widget(
        Line::from(Span::styled(status, theme.muted_style())),
        status_area,
    );
    if let Some(cursor) = cursor {
        frame.set_cursor_position((area.x + cursor, area.y));
    }
    1 + u16::from(wrap_status)
}
