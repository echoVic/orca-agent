use std::sync::atomic::{AtomicU64, Ordering};

use chrono::Utc;
use orca_runtime::history::{SessionSummary, SessionSummaryPage, StoredSessionHealth};
use orca_runtime::surface::RuntimeSurfaceHostHandle;
use ratatui::text::Line;

use super::SurfaceCommand;
use crate::chrome::{MetaField, relative_time};
use crate::command_surface::{
    CommandSurface, ConfirmRequest, FormField, FormFieldKind, SurfaceData, SurfaceForm,
    SurfaceItem, SurfaceKind, SurfaceOutcome, SurfaceView, open_surface,
};
use crate::protocol::{TuiEvent, UserAction};
#[cfg(test)]
pub(crate) use crate::session_catalog::with_pages;
use crate::session_catalog::{CatalogProject, SessionCatalog, read_page};
use crate::session_picker_actions::{
    SessionPickerAction, available_session_actions_with_health, blocked_storage_message,
    recoverable_storage_message, session_catalog_identity, session_selector,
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

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct SessionFilters {
    all_projects: bool,
    show_test_sessions: bool,
    archived: bool,
}

pub(crate) struct SessionsSurfaceState {
    filters: SessionFilters,
    catalog: SessionCatalog,
    initial_load: Option<u64>,
    rename_target: Option<String>,
}

#[doc(hidden)]
#[derive(Clone, Debug)]
pub struct SavedCatalogCompletion {
    token: u64,
    filters: SessionFilters,
    query: String,
    result: Result<SessionCatalog, String>,
}

static NEXT_LOAD_TOKEN: AtomicU64 = AtomicU64::new(1);

pub(crate) fn open_at_launch(state: &mut AppState) {
    let Ok(page) = read_page(0, None, false) else {
        return;
    };
    show_session_page(state, page);
    let mut surface = state.command_surface.take().unwrap();
    ensure_matches(state, &mut surface, 0);
    if matches!(&surface.data, SurfaceData::Sessions(data) if !data.catalog.backfill_complete())
        && RuntimeSurfaceHostHandle::wait_for_saved_session_index().is_ok()
    {
        reload(&mut surface);
        ensure_matches(state, &mut surface, 0);
    }
    if matches!(&surface.data, SurfaceData::Sessions(data) if !data.catalog.sessions().is_empty()) {
        state.command_surface = Some(surface);
    }
}

pub(crate) fn show_session_page(state: &mut AppState, page: SessionSummaryPage) {
    let catalog = SessionCatalog::from_page(&state.workspace_path, page);
    open_surface(
        state,
        SurfaceKind::Sessions,
        0,
        "",
        SurfaceData::Sessions(SessionsSurfaceState {
            filters: SessionFilters::default(),
            catalog,
            initial_load: None,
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
    if let Some(events) = &state.console_event_tx {
        load_in_background(&mut surface, &state.workspace_path, events);
    } else {
        reload(&mut surface);
        ensure_matches(state, &mut surface, 0);
    }
    state.command_surface = Some(surface);
}

fn load_in_background(
    surface: &mut CommandSurface,
    workspace: &str,
    events: &crossbeam_channel::Sender<TuiEvent>,
) {
    let SurfaceData::Sessions(data) = &mut surface.data else {
        return;
    };
    let token = NEXT_LOAD_TOKEN.fetch_add(1, Ordering::Relaxed);
    let filters = data.filters;
    let query = surface.query.clone();
    let workspace = workspace.to_owned();
    let events = events.clone();
    let mut catalog = data.catalog.clone();
    let worker = std::thread::Builder::new()
        .name("orca-tui-saved-catalog".into())
        .spawn(move || {
            let search = (!query.is_empty()).then_some(query.as_str());
            let load = || -> std::io::Result<SessionCatalog> {
                catalog.reload(search, filters.archived)?;
                while !catalog.backfill_complete() {
                    RuntimeSurfaceHostHandle::wait_for_saved_session_index()?;
                    catalog.reload(search, filters.archived)?;
                }
                while catalog_projects(&workspace, &catalog, filters, &query).is_empty()
                    && catalog.load_more()?
                {}
                Ok(catalog)
            };
            let result = load().map_err(|error| error.to_string());
            let _ = events.send(TuiEvent::SavedCatalogLoaded(Box::new(
                SavedCatalogCompletion {
                    token,
                    filters,
                    query,
                    result,
                },
            )));
        });
    data.initial_load = worker.ok().map(|_| token);
    if data.initial_load.is_none() {
        surface.notice = Some("Could not start loading saved conversations.".into());
    }
}

pub(crate) fn apply_catalog(state: &mut AppState, completion: SavedCatalogCompletion) {
    let Some(surface) = &mut state.command_surface else {
        return;
    };
    let SurfaceData::Sessions(data) = &mut surface.data else {
        return;
    };
    if data.initial_load != Some(completion.token) {
        return;
    }
    data.initial_load = None;
    if (data.filters != completion.filters || surface.query != completion.query)
        && let Some(events) = &state.console_event_tx
    {
        load_in_background(surface, &state.workspace_path, events);
        return;
    }
    match completion.result {
        Ok(catalog) => data.catalog = catalog,
        Err(error) => surface.notice = Some(format!("Could not load saved conversations: {error}")),
    }
    surface.reset_selection();
    state.surface_geometry = None;
}

pub(crate) fn reload(surface: &mut CommandSurface) {
    let SurfaceData::Sessions(data) = &mut surface.data else {
        return;
    };
    if data.initial_load.is_some() {
        return;
    }
    let query = (!surface.query.is_empty()).then_some(surface.query.as_str());
    match data.catalog.reload(query, data.filters.archived) {
        Ok(()) => {}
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
    if step < 0
        || !matches!(&surface.data, SurfaceData::Sessions(data) if data.initial_load.is_none())
    {
        return;
    }
    let id = selected_id(state, surface);
    let query = (!surface.query.is_empty()).then(|| surface.query.clone());
    if let SurfaceData::Sessions(data) = &mut surface.data
        && !data.catalog.backfill_complete()
        && let Ok(page) = read_page(0, query.as_deref(), data.filters.archived)
        && page.backfill_complete
    {
        data.catalog.replace_page(page);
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
        match data.catalog.load_more() {
            Ok(true) => {}
            Ok(false) => break,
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
        if data.initial_load.is_some()
            && let Some(events) = &state.console_event_tx
        {
            load_in_background(surface, &state.workspace_path, events);
        } else if surface.query.is_empty() && !data.filters.archived {
            data.catalog.replace_page(SessionSummaryPage {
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

fn matching<'a>(
    workspace_path: &'a str,
    data: &'a SessionsSurfaceState,
    query: &str,
) -> Vec<&'a SessionSummary> {
    matching_projects(workspace_path, data, query)
        .into_iter()
        .flat_map(|project| project.sessions)
        .collect()
}

fn matching_projects<'a>(
    workspace_path: &'a str,
    data: &'a SessionsSurfaceState,
    query: &str,
) -> Vec<CatalogProject<'a>> {
    catalog_projects(workspace_path, &data.catalog, data.filters, query)
}

fn catalog_projects<'a>(
    workspace_path: &'a str,
    catalog: &'a SessionCatalog,
    filters: SessionFilters,
    query: &str,
) -> Vec<CatalogProject<'a>> {
    let needle = query.to_lowercase();
    catalog.projects_matching(workspace_path, |session| {
        (filters.show_test_sessions || session.provider != "mock")
            && (filters.all_projects || catalog.is_project(session, workspace_path))
            && (needle.is_empty() || session.title.to_lowercase().contains(&needle))
    })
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
    let projects = matching_projects(&state.workspace_path, data, &surface.query);
    let rows = projects.iter().flat_map(|project| {
        project
            .sessions
            .iter()
            .map(move |session| (*session, project.label))
    });
    let now = Utc::now();
    let items = rows
        .clone()
        .map(|(session, group)| {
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
    let selected = rows
        .clone()
        .nth(surface.selected)
        .map(|(session, _)| session);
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
        title: if data.filters.archived && data.filters.all_projects {
            "Sessions · archived · all projects"
        } else if data.filters.archived {
            "Sessions · archived · this project"
        } else if data.filters.all_projects {
            "Sessions · all projects"
        } else {
            "Sessions · this project"
        }
        .into(),
        tabs: vec![],
        search_placeholder: "Search saved conversations".into(),
        items,
        empty_text: if data.initial_load.is_some() {
            "Loading saved conversations…"
        } else if !data.catalog.backfill_complete() {
            "Saved conversations are still being indexed."
        } else if !surface.query.is_empty() {
            "No saved conversations match."
        } else if data.filters.archived {
            "No archived conversations."
        } else if data.filters.all_projects {
            "No saved conversations."
        } else {
            "No saved conversations in this project. Ctrl+A shows all projects."
        }
        .into(),
        detail,
        hints: (!data.filters.archived && selected.is_some())
            .then(|| "Enter to resume".into())
            .into_iter()
            .chain(
                SHORTCUTS
                    .iter()
                    .filter(|(binding, _)| {
                        matches!(binding, 'a' | 't' | 'g')
                            || (selected.is_some()
                                && (!data.filters.archived || matches!(binding, 'e' | 'y')))
                    })
                    .map(|(binding, hint)| {
                        let hint = match (
                            *binding,
                            data.filters.all_projects,
                            data.filters.show_test_sessions,
                        ) {
                            ('e', _, _) if data.filters.archived => "unarchive",
                            ('g', _, _) if data.filters.archived => "show active conversations",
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
            data.filters.archived = !data.filters.archived;
            data.catalog.reset(data.filters.archived);
            surface.notice = None;
            surface.reset_selection();
            reload(surface);
            ensure_matches(state, surface, 0);
            return SurfaceOutcome::Stay;
        }
        SurfaceCommand::Shortcut('a') => {
            data.filters.all_projects = !data.filters.all_projects;
        }
        SurfaceCommand::Shortcut('t') => {
            data.filters.show_test_sessions = !data.filters.show_test_sessions;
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
            if data.filters.archived && !matches!(command, SurfaceCommand::Shortcut('y')) {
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
                    let action = if action == Resume {
                        UserAction::ResumeSavedSession { session_id }
                    } else {
                        UserAction::ForkSavedSession { session_id }
                    };
                    state.enter_running_for_command(&action);
                    SurfaceOutcome::CloseAndDispatch(action)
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
