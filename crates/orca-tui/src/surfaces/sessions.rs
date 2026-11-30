/// Human-friendly age of `updated_at` relative to `now`: `just now` under a
/// minute, minutes and hours out to a day, `yesterday` for the next day, and
/// whole days after that. `now` is a parameter so the mapping stays
/// deterministic under test; the renderer always passes `Utc::now()`.
fn relative_time(updated_at: DateTime<Utc>, now: DateTime<Utc>) -> String {
    let seconds = (now - updated_at).num_seconds();
    if seconds < 60 {
        "just now".to_string()
    } else if seconds < 60 * 60 {
        format!("{} min ago", seconds / 60)
    } else if seconds < 24 * 60 * 60 {
        format!("{} h ago", seconds / 3600)
    } else if seconds < 48 * 60 * 60 {
        "yesterday".to_string()
    } else {
        format!("{} d ago", seconds / 86_400)
    }
}

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use orca_runtime::history::{SessionSummary, SessionSummaryPage, StoredSessionHealth};
use orca_runtime::surface::RuntimeSurfaceHostHandle;
use ratatui::text::Line;

use super::SurfaceCommand;
use crate::chrome::MetaField;
use crate::command_surface::{
    CommandSurface, ConfirmRequest, FormField, FormFieldKind, SurfaceData, SurfaceForm,
    SurfaceItem, SurfaceKind, SurfaceOutcome, SurfaceView, open_surface,
};
use crate::protocol::UserAction;
use crate::session_picker_actions::{
    SESSION_PICKER_PAGE_SIZE, SessionPickerAction, available_session_actions_with_health,
    blocked_storage_message, recoverable_storage_message, session_catalog_identity,
    session_selector,
};
use crate::transcript_state::ChatMessage;
use crate::types::{AppState, AppStatus};

pub(super) const SHORTCUTS: &[(char, &str)] = &[
    ('f', "fork"),
    ('r', "rename"),
    ('e', "archive"),
    ('d', "delete"),
    ('y', "copy the ID"),
    ('a', "show all projects"),
    ('t', "show test sessions"),
    ('g', "show archived conversations"),
];

pub(crate) struct SessionsSurfaceState {
    all_projects: bool,
    show_test_sessions: bool,
    archived: bool,
    page: SessionSummaryPage,
    project_keys: HashMap<String, ProjectKey>,
    rename_target: Option<String>,
}

#[derive(PartialEq, Eq, PartialOrd, Ord, Hash)]
enum ProjectKey {
    Canonical(PathBuf),
    Saved(String),
}

fn cache_project_key(keys: &mut HashMap<String, ProjectKey>, cwd: &str) {
    keys.entry(cwd.to_owned())
        .or_insert_with(|| match Path::new(cwd).canonicalize() {
            Ok(path) => ProjectKey::Canonical(path),
            Err(_) => ProjectKey::Saved(cwd.to_owned()),
        });
}

impl SessionsSurfaceState {
    fn replace_page(&mut self, page: SessionSummaryPage) {
        for session in &page.sessions {
            cache_project_key(&mut self.project_keys, &session.cwd);
        }
        self.page = page;
    }
}

pub(crate) fn open_at_launch(state: &mut AppState) {
    let Ok(page) = read_page(0, None, false) else {
        return;
    };
    show_session_page(state, page);
    let mut surface = state.command_surface.take().unwrap();
    ensure_matches(state, &mut surface, 0);
    if matches!(&surface.data, SurfaceData::Sessions(data) if !data.page.backfill_complete)
        && RuntimeSurfaceHostHandle::wait_for_saved_session_index().is_ok()
    {
        reload(&mut surface);
        ensure_matches(state, &mut surface, 0);
    }
    if matches!(&surface.data, SurfaceData::Sessions(data) if !data.page.sessions.is_empty()) {
        state.command_surface = Some(surface);
    }
}

pub(crate) fn show_session_page(state: &mut AppState, mut page: SessionSummaryPage) {
    page.sessions.retain(|session| !session.archived);
    let mut seen = HashSet::new();
    page.sessions
        .retain(|session| seen.insert(session_key(session).to_owned()));
    let mut project_keys = HashMap::new();
    cache_project_key(&mut project_keys, &state.workspace_path);
    for session in &page.sessions {
        cache_project_key(&mut project_keys, &session.cwd);
    }
    open_surface(
        state,
        SurfaceKind::Sessions,
        0,
        "",
        SurfaceData::Sessions(SessionsSurfaceState {
            all_projects: false,
            show_test_sessions: false,
            archived: false,
            page,
            project_keys,
            rename_target: None,
        }),
    );
}

pub(crate) fn open(state: &mut AppState, query: &str) {
    let empty = SessionSummaryPage {
        sessions: Vec::new(),
        next_offset: None,
        backfill_complete: true,
    };
    show_session_page(state, empty);
    let mut surface = state.command_surface.take().unwrap();
    surface.insert_query(&crate::command_surface::single_line(query));
    reload(&mut surface);
    ensure_matches(state, &mut surface, 0);
    state.command_surface = Some(surface);
}

fn read_page(
    offset: usize,
    query: Option<&str>,
    archived: bool,
) -> std::io::Result<SessionSummaryPage> {
    #[cfg(test)]
    if let Some(page) =
        TEST_PAGES.with_borrow_mut(|pages| pages.as_mut().and_then(|pages| pages.pop_front()))
    {
        assert_eq!(page.0, offset);
        return Ok(page.1);
    }
    if archived {
        RuntimeSurfaceHostHandle::list_saved_session_page_with_archived(
            offset,
            SESSION_PICKER_PAGE_SIZE,
            query,
        )
    } else {
        RuntimeSurfaceHostHandle::list_saved_session_page(offset, SESSION_PICKER_PAGE_SIZE, query)
    }
}

#[cfg(test)]
thread_local! {
    static TEST_PAGES: std::cell::RefCell<Option<std::collections::VecDeque<(usize, SessionSummaryPage)>>> = const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
pub(crate) fn with_pages(
    pages: impl IntoIterator<Item = (usize, SessionSummaryPage)>,
    run: impl FnOnce(),
) {
    struct ClearPages;
    impl Drop for ClearPages {
        fn drop(&mut self) {
            TEST_PAGES.with_borrow_mut(|pages| *pages = None);
        }
    }
    TEST_PAGES.with_borrow_mut(|current| *current = Some(pages.into_iter().collect()));
    let _clear = ClearPages;
    run();
}

pub(crate) fn reload(surface: &mut CommandSurface) {
    let SurfaceData::Sessions(data) = &mut surface.data else {
        return;
    };
    let query = (!surface.query.is_empty()).then_some(surface.query.as_str());
    match read_page(0, query, data.archived) {
        Ok(page) => data.replace_page(page),
        Err(error) => surface.notice = Some(format!("Could not load saved conversations: {error}")),
    }
}

pub(crate) fn selected_id(state: &AppState, surface: &CommandSurface) -> Option<String> {
    let SurfaceData::Sessions(data) = &surface.data else {
        return None;
    };
    matching(&state.workspace_path, data, &surface.query)
        .get(surface.selected)
        .map(|session| session_catalog_identity(session).to_owned())
}

fn relocate(state: &AppState, surface: &mut CommandSurface, id: Option<&str>) -> (usize, bool) {
    let SurfaceData::Sessions(data) = &surface.data else {
        return (0, false);
    };
    let rows = matching(&state.workspace_path, data, &surface.query);
    let position = id.and_then(|id| {
        rows.iter()
            .position(|session| session_catalog_identity(session) == id)
    });
    surface.selected = position.unwrap_or(0);
    (rows.len(), id.is_none() || position.is_some())
}

pub(crate) fn ensure_matches(state: &AppState, surface: &mut CommandSurface, step: isize) {
    if step < 0 || !matches!(surface.data, SurfaceData::Sessions(_)) {
        return;
    }
    let id = selected_id(state, surface);
    let query = (!surface.query.is_empty()).then(|| surface.query.clone());
    if let SurfaceData::Sessions(data) = &mut surface.data
        && !data.page.backfill_complete
        && let Ok(page) = read_page(0, query.as_deref(), data.archived)
        && page.backfill_complete
    {
        data.replace_page(page);
    }
    loop {
        let (count, found) = relocate(state, surface, id.as_deref());
        if found
            && ((step == 0 && count != 0) || surface.selected.saturating_add_signed(step) < count)
        {
            break;
        }
        let SurfaceData::Sessions(data) = &mut surface.data else {
            break;
        };
        let Some(offset) = data.page.next_offset else {
            break;
        };
        match read_page(offset, query.as_deref(), data.archived) {
            Ok(page) => {
                let mut seen: HashSet<_> = data
                    .page
                    .sessions
                    .iter()
                    .map(|session| session_key(session).to_owned())
                    .collect();
                for session in page.sessions.into_iter().filter(|session| {
                    session.archived == data.archived
                        && seen.insert(session_key(session).to_owned())
                }) {
                    cache_project_key(&mut data.project_keys, &session.cwd);
                    data.page.sessions.push(session);
                }
                data.page.next_offset = page.next_offset.filter(|next| *next > offset);
                data.page.backfill_complete = page.backfill_complete;
            }
            Err(error) => {
                surface.notice = Some(format!("Could not load more conversations: {error}"));
                break;
            }
        }
        if step == isize::MAX && found {
            relocate(state, surface, id.as_deref());
            break;
        }
    }
}

pub(crate) fn refresh(
    state: &mut AppState,
    sessions: Vec<SessionSummary>,
    next_offset: Option<usize>,
    backfill_complete: bool,
    notice: String,
) {
    if let Some(surface) = &mut state.command_surface
        && let SurfaceData::Sessions(data) = &mut surface.data
    {
        if surface.query.is_empty() && !data.archived {
            data.replace_page(SessionSummaryPage {
                sessions,
                next_offset,
                backfill_complete,
            });
        } else {
            reload(surface);
        }
        surface.reset_selection();
        if surface.detail_open
            && let SurfaceData::Sessions(data) = &surface.data
            && matching(&state.workspace_path, data, &surface.query).is_empty()
        {
            surface.detail_open = false;
        }
        surface.notice = Some(notice);
        state.surface_geometry = None;
    } else {
        report(state, notice);
    }
}

pub(crate) fn report(state: &mut AppState, message: String) {
    if let Some(surface) = &mut state.command_surface
        && surface.kind == SurfaceKind::Sessions
    {
        surface.notice = Some(message);
    } else {
        state.push_message(ChatMessage::System {
            text: message,
            expanded: false,
        });
    }
}

fn session_key(session: &SessionSummary) -> &str {
    if session.session_id.is_empty() {
        session_catalog_identity(session)
    } else {
        &session.session_id
    }
}

fn matching<'a>(
    workspace_path: &str,
    data: &'a SessionsSurfaceState,
    query: &str,
) -> Vec<&'a SessionSummary> {
    let needle = query.to_lowercase();
    let workspace_key = data.project_keys.get(workspace_path);
    let mut rows = data
        .page
        .sessions
        .iter()
        .filter(|session| session.archived == data.archived && !session.is_child_thread())
        .filter(|session| data.show_test_sessions || session.provider != "mock")
        .filter(|session| {
            data.all_projects || Some(&data.project_keys[&session.cwd]) == workspace_key
        })
        .filter(|session| needle.is_empty() || session.title.to_lowercase().contains(&needle))
        .collect::<Vec<_>>();
    let mut projects = HashMap::new();
    for session in &rows {
        projects
            .entry(&data.project_keys[&session.cwd])
            .and_modify(|time: &mut DateTime<Utc>| *time = (*time).max(session.updated_at))
            .or_insert(session.updated_at);
    }
    rows.sort_by_key(|session| {
        let key = &data.project_keys[&session.cwd];
        (
            Some(key) != workspace_key,
            std::cmp::Reverse(projects[key]),
            key,
            std::cmp::Reverse(session.updated_at),
            &session.session_id,
        )
    });
    rows
}

fn health_label(health: StoredSessionHealth) -> &'static str {
    match health {
        StoredSessionHealth::Healthy => "Healthy",
        StoredSessionHealth::RecoverableTail => "Recoverable tail",
        StoredSessionHealth::Quarantined => "Quarantined",
        StoredSessionHealth::InspectionLimited => "Inspection limited",
        StoredSessionHealth::NewerVersion => "Newer version",
    }
}

pub(super) fn view(
    state: &AppState,
    surface: &CommandSurface,
    data: &SessionsSurfaceState,
) -> SurfaceView {
    let rows = matching(&state.workspace_path, data, &surface.query);
    let workspace_key = data.project_keys.get(&state.workspace_path);
    let mut group_labels = HashMap::new();
    let now = Utc::now();
    let items = rows
        .iter()
        .map(|session| {
            let key = &data.project_keys[&session.cwd];
            let group = if Some(key) == workspace_key {
                state.workspace_path.as_str()
            } else {
                *group_labels.entry(key).or_insert(session.cwd.as_str())
            };
            let mut meta = vec![MetaField {
                text: relative_time(session.updated_at, now),
                priority: 5,
            }];
            if let Some(model) = &session.model {
                meta.push(MetaField {
                    text: model.clone(),
                    priority: 2,
                });
            }
            if session.health != StoredSessionHealth::Healthy {
                meta.push(MetaField {
                    text: health_label(session.health).into(),
                    priority: 4,
                });
            }
            SurfaceItem {
                id: session_catalog_identity(session).into(),
                title: session.title.clone(),
                meta,
                marker: None,
                group: Some(group.to_owned()),
            }
        })
        .collect();
    let selected = rows.get(surface.selected);
    let detail = selected.map_or_else(Vec::new, |session| {
        [
            session.title.clone(),
            session.cwd.clone(),
            format!("Session ID  {}", session.session_id),
            format!("Provider  {}", session.provider),
            format!("Model  {}", session.model.as_deref().unwrap_or("Default")),
            format!("Updated  {}", relative_time(session.updated_at, now)),
            format!(
                "Mode  {}",
                session
                    .approval_mode
                    .map_or("Default".to_string(), |mode| mode.as_str().to_string())
            ),
            format!("Permission rules  {}", session.permission_rule_count),
            format!("History  {}", health_label(session.health)),
        ]
        .into_iter()
        .map(Line::from)
        .collect()
    });
    SurfaceView {
        title_note: None,
        form_error: None,
        title: if data.archived && data.all_projects {
            "Sessions · archived · all projects"
        } else if data.archived {
            "Sessions · archived · this project"
        } else if data.all_projects {
            "Sessions · all projects"
        } else {
            "Sessions · this project"
        }
        .into(),
        tabs: vec![],
        search_placeholder: "Search saved conversations".into(),
        items,
        empty_text: if !data.page.backfill_complete {
            "Saved conversations are still being indexed."
        } else if !surface.query.is_empty() {
            "No saved conversations match."
        } else if data.archived {
            "No archived conversations."
        } else if data.all_projects {
            "No saved conversations."
        } else {
            "No saved conversations in this project. Ctrl+A shows all projects."
        }
        .into(),
        detail,
        hints: (!data.archived && selected.is_some())
            .then(|| "Enter to resume".into())
            .into_iter()
            .chain(
                SHORTCUTS
                    .iter()
                    .filter(|(binding, _)| {
                        matches!(binding, 'a' | 't' | 'g')
                            || (selected.is_some()
                                && (!data.archived || matches!(binding, 'e' | 'y')))
                    })
                    .map(|(binding, hint)| {
                        let hint = match (*binding, data.all_projects, data.show_test_sessions) {
                            ('e', _, _) if data.archived => "unarchive",
                            ('g', _, _) if data.archived => "show active conversations",
                            ('a', true, _) => "show this project only",
                            ('t', _, true) => "hide test sessions",
                            _ => hint,
                        };
                        format!("Ctrl+{} to {hint}", binding.to_ascii_uppercase())
                    }),
            )
            .collect(),
    }
}

pub(super) fn on_command(
    state: &mut AppState,
    surface: &mut CommandSurface,
    command: SurfaceCommand,
) -> SurfaceOutcome {
    use SessionPickerAction::*;
    let previous_id = selected_id(state, surface);
    let SurfaceData::Sessions(data) = &mut surface.data else {
        return SurfaceOutcome::Stay;
    };
    let idle_only = matches!(
        command,
        SurfaceCommand::Primary | SurfaceCommand::Shortcut('f')
    );
    if idle_only && state.status != AppStatus::Idle {
        return SurfaceOutcome::Notice("Finish or stop the current turn first.".into());
    }
    match command {
        SurfaceCommand::Shortcut('g') => {
            data.archived = !data.archived;
            data.page = SessionSummaryPage {
                sessions: Vec::new(),
                next_offset: None,
                backfill_complete: true,
            };
            surface.notice = None;
            surface.reset_selection();
            reload(surface);
            ensure_matches(state, surface, 0);
            return SurfaceOutcome::Stay;
        }
        SurfaceCommand::Shortcut('a') => {
            data.all_projects = !data.all_projects;
        }
        SurfaceCommand::Shortcut('t') => {
            data.show_test_sessions = !data.show_test_sessions;
        }
        SurfaceCommand::SubmitForm => {
            let Some(session_id) = data.rename_target.clone() else {
                return SurfaceOutcome::Stay;
            };
            let Some(FormFieldKind::Text { value, .. }) = surface
                .form
                .as_ref()
                .and_then(|form| form.fields.first())
                .map(|field| &field.kind)
            else {
                return SurfaceOutcome::Stay;
            };
            let title = value.trim().to_string();
            if title.is_empty() {
                return SurfaceOutcome::Notice("Enter a conversation title.".into());
            }
            surface.form = None;
            data.rename_target = None;
            return SurfaceOutcome::Dispatch(UserAction::RenameSavedSession { session_id, title });
        }
        _ => {
            let rows = matching(&state.workspace_path, data, &surface.query);
            let Some(session) = rows.get(surface.selected).copied() else {
                return SurfaceOutcome::Stay;
            };
            if data.archived && !matches!(command, SurfaceCommand::Shortcut('y')) {
                return if matches!(command, SurfaceCommand::Shortcut('e')) {
                    SurfaceOutcome::Dispatch(UserAction::UnarchiveSavedSession {
                        session_id: session_selector(session),
                    })
                } else {
                    SurfaceOutcome::Stay
                };
            }
            let action = match command {
                SurfaceCommand::Primary => Resume,
                SurfaceCommand::Shortcut('f') => Fork,
                SurfaceCommand::Shortcut('r') => Rename,
                SurfaceCommand::Shortcut('e') => Archive,
                SurfaceCommand::Shortcut('d') => Delete,
                SurfaceCommand::Shortcut('y') => CopySessionId,
                _ => return SurfaceOutcome::Stay,
            };
            if !available_session_actions_with_health(
                state.current_session_id(),
                &session.session_id,
                session.health,
            )
            .contains(&action)
            {
                let notice = if matches!(action, Archive | Delete) {
                    "This is the current conversation.".into()
                } else {
                    blocked_storage_message(session)
                };
                return SurfaceOutcome::Notice(notice);
            }
            let session_id = session_selector(session);
            return match action {
                Resume | Fork => {
                    if session.health == StoredSessionHealth::RecoverableTail {
                        state.push_message(ChatMessage::System {
                            text: recoverable_storage_message(
                                session,
                                if action == Resume { "Resume" } else { "Fork" },
                            ),
                            expanded: false,
                        });
                    }
                    state.enter_running();
                    SurfaceOutcome::CloseAndDispatch(if action == Resume {
                        UserAction::ResumeSavedSession { session_id }
                    } else {
                        UserAction::ForkSavedSession { session_id }
                    })
                }
                Rename => {
                    let placeholder = session.title.clone();
                    data.rename_target = Some(session_id);
                    surface.form = Some(SurfaceForm {
                        title: "Rename conversation".into(),
                        fields: vec![FormField {
                            label: "Title".into(),
                            kind: FormFieldKind::Text {
                                value: String::new(),
                                placeholder,
                                masked: false,
                            },
                        }],
                        focus: 0,
                    });
                    SurfaceOutcome::Stay
                }
                Archive => SurfaceOutcome::Confirm(ConfirmRequest {
                    title: "Archive saved conversation?".into(),
                    body: vec![session.title.clone()],
                    confirm_label: "Archive".into(),
                    action: UserAction::ArchiveSavedSession { session_id }.into(),
                }),
                Delete => SurfaceOutcome::Confirm(ConfirmRequest {
                    title: "Delete saved conversation?".into(),
                    body: vec![session.title.clone()],
                    confirm_label: "Delete".into(),
                    action: UserAction::DeleteSavedSession { session_id }.into(),
                }),
                CopySessionId => {
                    state.stage_clipboard_copy(session_id, std::time::Instant::now());
                    SurfaceOutcome::Stay
                }
            };
        }
    }
    relocate(state, surface, previous_id.as_deref());
    ensure_matches(state, surface, 0);
    SurfaceOutcome::Stay
}
