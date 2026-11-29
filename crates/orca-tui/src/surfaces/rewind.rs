use std::collections::HashMap;

use orca_core::rewind::{RewindCheckpointView, RewindMode, RewindReport};
use ratatui::text::Line;

use super::SurfaceCommand;
use crate::chrome::MetaField;
use crate::command_surface::{
    ChoiceLayout, CommandSurface, FormField, FormFieldKind, ItemMarker, SurfaceData, SurfaceForm,
    SurfaceItem, SurfaceKind, SurfaceOutcome, SurfaceView, open_surface,
};
use crate::protocol::UserAction;
use crate::rewind_actions::{rewind_mode_label, rewind_mode_unavailable_reason};
use crate::rewind_panel::{diff_preview_lines, preview_text, relative_time};
use crate::theme::Theme;
use crate::types::{AppState, AppStatus, RewindState};

const BUSY: &str = "Rewind is available when the turn finishes.";

pub(super) const SHORTCUTS: &[(char, &str)] = &[];

pub(crate) struct RewindSurfaceState {
    list: CheckpointList,
    previews: HashMap<String, Option<Result<RewindReport, String>>>,
    confirm: Option<(String, RewindMode)>,
}

pub(crate) enum CheckpointList {
    WaitingForTurn,
    Loading,
    Disabled,
    Loaded(Vec<RewindCheckpointView>),
}

impl CheckpointList {
    fn rows(&self) -> &[RewindCheckpointView] {
        match self {
            Self::Loaded(rows) => rows,
            _ => &[],
        }
    }
}

pub(crate) fn open(state: &mut AppState, list: CheckpointList) {
    open_surface(
        state,
        SurfaceKind::Rewind,
        0,
        "",
        SurfaceData::Rewind(RewindSurfaceState {
            list,
            previews: HashMap::new(),
            confirm: None,
        }),
    );
    request_preview(state);
}

pub(crate) fn request_list_when_idle(state: &mut AppState) {
    if let Some(surface) = &mut state.command_surface
        && let SurfaceData::Rewind(data) = &mut surface.data
        && matches!(data.list, CheckpointList::WaitingForTurn)
    {
        data.list = CheckpointList::Loading;
        let _ = state.event_tx.send(UserAction::ListRewindCheckpoints);
    }
}

pub(crate) fn receive_list(state: &mut AppState, list: CheckpointList) {
    if state.blocking_layer().is_none() {
        open(state, list);
    } else if let Some(surface) = &mut state.command_surface
        && let SurfaceData::Rewind(data) = &mut surface.data
        && matches!(data.list, CheckpointList::Loading)
    {
        data.list = list;
        surface.reset_selection();
        request_preview(state);
    }
}

fn matching<'a>(
    data: &'a RewindSurfaceState,
    query: &str,
) -> impl Iterator<Item = &'a RewindCheckpointView> {
    let query = query.to_lowercase();
    data.list
        .rows()
        .iter()
        .filter(move |view| view.prompt_preview.to_lowercase().contains(&query))
}

pub(crate) fn request_preview(state: &mut AppState) {
    if state.status != AppStatus::Idle
        || state.blocking_layer() != Some(crate::types::BlockingLayer::CommandSurface)
    {
        return;
    }
    let Some(surface) = state.command_surface.as_mut() else {
        return;
    };
    let SurfaceData::Rewind(data) = &mut surface.data else {
        return;
    };
    if surface.form.is_none() {
        data.confirm = None;
    }
    let Some(view) = matching(data, &surface.query)
        .nth(surface.selected)
        .filter(|view| view.files_available)
    else {
        return;
    };
    let target = view.message_id.clone();
    if let std::collections::hash_map::Entry::Vacant(entry) = data.previews.entry(target.clone()) {
        entry.insert(None);
        let _ = state.event_tx.send(UserAction::RewindToCheckpoint {
            target,
            mode: RewindMode::Code,
            dry_run: true,
        });
    }
}

pub(super) fn view(
    state: &AppState,
    surface: &CommandSurface,
    data: &RewindSurfaceState,
    theme: &Theme,
) -> SurfaceView {
    let rows = matching(data, &surface.query).collect::<Vec<_>>();
    let mut items = rows
        .iter()
        .map(|view| {
            let time = relative_time(view);
            let mut meta = Vec::new();
            if !time.is_empty() {
                meta.push(MetaField {
                    text: time,
                    priority: 5,
                });
            }
            meta.push(MetaField {
                text: format!("{} files changed", view.files_changed),
                priority: 4,
            });
            SurfaceItem {
                id: view.message_id.clone(),
                title: preview_text(view),
                meta,
                marker: None,
                group: None,
            }
        })
        .collect();
    if surface.form.is_some() {
        if let Some(checkpoint) = rows.get(surface.selected) {
            items = RewindMode::ALL
                .iter()
                .map(|&mode| {
                    let unavailable = rewind_mode_unavailable_reason(checkpoint, mode);
                    let description = unavailable.clone().unwrap_or_else(|| match mode {
                        RewindMode::Both => "Restore files and rewind the conversation".into(),
                        RewindMode::Conversation => {
                            "Rewind the conversation without changing files".into()
                        }
                        RewindMode::Code => {
                            "Restore files without changing the conversation".into()
                        }
                        RewindMode::SummarizeFrom => {
                            "Summarize the conversation from this point".into()
                        }
                        RewindMode::SummarizeUpTo => {
                            "Summarize the conversation up to this point".into()
                        }
                    });
                    SurfaceItem {
                        id: mode.as_str().into(),
                        title: rewind_mode_label(mode).into(),
                        meta: vec![MetaField {
                            text: description,
                            priority: 1,
                        }],
                        marker: unavailable.map(|_| ItemMarker::Off),
                        group: None,
                    }
                })
                .collect();
        }
    }
    let mut detail = Vec::new();
    if let Some(view) = rows.get(surface.selected) {
        detail.push(Line::from("Diff preview"));
        match data.previews.get(&view.message_id).and_then(Option::as_ref) {
            Some(Ok(report)) if !report.previews.is_empty() => {
                detail.extend(diff_preview_lines(report, theme));
            }
            Some(Ok(_)) => detail.push(Line::from("There are no file changes to preview.")),
            Some(Err(error)) => detail.push(Line::from(error.clone())),
            None if view.files_available => detail.push(Line::from("Loading the file diff…")),
            None => detail.push(Line::from(
                "This checkpoint has no available file snapshot.",
            )),
        }
    }
    let empty_text = if state.status != AppStatus::Idle {
        BUSY
    } else {
        match &data.list {
            CheckpointList::WaitingForTurn | CheckpointList::Loading => "Loading checkpoints…",
            CheckpointList::Disabled => "Rewind is off in this session's settings.",
            CheckpointList::Loaded(rows) if rows.is_empty() => {
                "No checkpoints yet. They appear after Orca edits files."
            }
            CheckpointList::Loaded(_) => "No checkpoints match your search.",
        }
    };
    let hints = if surface.form.is_some() {
        vec!["↑↓ to choose an action".into(), "Enter to continue".into()]
    } else if rows.is_empty() {
        vec![]
    } else {
        vec!["Enter to choose a restore action".into()]
    };
    SurfaceView {
        title: "Rewind".into(),
        title_note: None,
        form_error: None,
        tabs: vec![],
        search_placeholder: "Search checkpoints".into(),
        items,
        empty_text: empty_text.into(),
        detail,
        hints,
    }
}

pub(super) fn on_command(
    state: &mut AppState,
    surface: &mut CommandSurface,
    command: SurfaceCommand,
) -> SurfaceOutcome {
    let SurfaceData::Rewind(data) = &mut surface.data else {
        return SurfaceOutcome::Stay;
    };
    let Some(view) = matching(data, &surface.query).nth(surface.selected) else {
        return SurfaceOutcome::Stay;
    };
    if state.status != AppStatus::Idle {
        return SurfaceOutcome::Notice(BUSY.into());
    }
    match command {
        SurfaceCommand::Primary => {
            surface.notice = None;
            surface.form = Some(SurfaceForm {
                title: format!("Rewind to #{} · {}", view.ordinal + 1, preview_text(view)),
                fields: vec![FormField {
                    label: "Action".into(),
                    kind: FormFieldKind::Choice {
                        options: RewindMode::ALL
                            .iter()
                            .map(|&mode| rewind_mode_label(mode).into())
                            .collect(),
                        selected: 0,
                        layout: ChoiceLayout::Items,
                    },
                }],
                focus: 0,
            });
            SurfaceOutcome::Stay
        }
        SurfaceCommand::SubmitForm if data.confirm.is_none() => {
            let Some(FormFieldKind::Choice { selected, .. }) = surface
                .form
                .as_ref()
                .and_then(|form| form.fields.first())
                .map(|field| &field.kind)
            else {
                return SurfaceOutcome::Stay;
            };
            let mode = RewindMode::ALL[*selected];
            if let Some(reason) = rewind_mode_unavailable_reason(view, mode) {
                return SurfaceOutcome::Notice(format!(
                    "Cannot rewind to #{} with this action: {reason}.",
                    view.ordinal + 1
                ));
            }
            let target = view.message_id.clone();
            if mode.includes_files() {
                data.confirm = Some((target.clone(), mode));
                surface.notice = Some("Preparing the restore preview…".into());
                if mode == RewindMode::Code
                    && data.previews.get(&target).is_some_and(Option::is_none)
                {
                    return SurfaceOutcome::Stay;
                }
                SurfaceOutcome::Dispatch(UserAction::RewindToCheckpoint {
                    target,
                    mode,
                    dry_run: true,
                })
            } else {
                if mode.is_summarize() {
                    state.set_status(AppStatus::Compacting);
                }
                SurfaceOutcome::CloseAndDispatch(UserAction::RewindToCheckpoint {
                    target,
                    mode,
                    dry_run: false,
                })
            }
        }
        _ => SurfaceOutcome::Stay,
    }
}

pub(crate) fn receive_preview(
    state: &mut AppState,
    target: String,
    mode: RewindMode,
    result: Result<RewindReport, String>,
) {
    let can_confirm = state.status == AppStatus::Idle
        && state.blocking_layer() == Some(crate::types::BlockingLayer::CommandSurface);
    let Some(surface) = state.command_surface.as_mut() else {
        return;
    };
    let SurfaceData::Rewind(data) = &mut surface.data else {
        return;
    };
    if mode == RewindMode::Code
        && let Some(preview) = data.previews.get_mut(&target)
    {
        *preview = Some(result.clone());
    }
    if surface.form.is_some()
        && data
            .confirm
            .as_ref()
            .is_some_and(|waiting| waiting.0 == target && waiting.1 == mode)
    {
        data.confirm = None;
        match result {
            Ok(report) if can_confirm => {
                let Some(checkpoint) = data
                    .list
                    .rows()
                    .iter()
                    .find(|view| view.message_id == target)
                else {
                    return;
                };
                state.confirm_visible = false;
                state.rewind = Some(RewindState {
                    checkpoint: Some(checkpoint.clone()),
                    mode,
                    show_preview: !report.previews.is_empty(),
                    report,
                    selected: 0,
                    preview_scroll: 0,
                    pending: false,
                    error: None,
                });
                surface.notice = None;
            }
            Ok(_) => surface.notice = Some(BUSY.into()),
            Err(error) => surface.notice = Some(error),
        }
    }
}

pub(crate) fn confirmation_pending(surface: &CommandSurface) -> bool {
    matches!(&surface.data, SurfaceData::Rewind(data) if data.confirm.is_some())
}
