use std::sync::atomic::{AtomicU64, Ordering};

use chrono::{DateTime, FixedOffset, Local, Timelike, Utc};
use orca_core::approval_types::ApprovalMode;
use orca_core::config::ReasoningEffort;
use orca_core::model::FLASH_MODEL;
use orca_runtime::pricing::rates::{self, is_peak};

use super::SurfaceCommand;
use crate::chrome::MetaField;
use crate::command_surface::{
    CommandSurface, FormField, FormFieldKind, SurfaceData, SurfaceForm, SurfaceItem, SurfaceKind,
    SurfaceOutcome, SurfaceView, open_surface,
};
use crate::full_access_confirmation_actions::send_settings_change;
use crate::transcript_state::ChatMessage;
use crate::types::AppState;

pub(super) const SHORTCUTS: &[(char, &str)] = &[];
const EFFORTS: [ReasoningEffort; 3] = [
    ReasoningEffort::Low,
    ReasoningEffort::High,
    ReasoningEffort::Max,
];
const MODES: [ApprovalMode; 4] = [
    ApprovalMode::Suggest,
    ApprovalMode::AutoEdit,
    ApprovalMode::FullAuto,
    ApprovalMode::Plan,
];

#[derive(Default)]
pub(crate) struct ModelModeState {
    pending: Option<u64>,
    #[cfg(test)]
    pub(crate) clock: Option<DateTime<Utc>>,
    #[cfg(test)]
    pub(crate) clock_offset: Option<FixedOffset>,
}

pub(crate) fn open(state: &mut AppState, focus: usize) {
    open_surface(state, SurfaceKind::ModelMode, 0, "");
    let surface = state.command_surface.as_mut().unwrap();
    surface.data = SurfaceData::ModelMode(ModelModeState::default());
    let mut models: Vec<String> = crate::commands::available_models()
        .iter()
        .map(|model| (*model).into())
        .collect();
    if !models.contains(&state.model_name) {
        models.push(state.model_name.clone());
    }
    surface.form = Some(SurfaceForm {
        title: "".into(),
        fields: vec![
            choice("Model", models, &state.model_name, false),
            choice(
                "effort",
                EFFORTS
                    .iter()
                    .map(|effort| effort.as_str().into())
                    .collect(),
                state.reasoning_effort.as_str(),
                true,
            ),
            choice(
                "mode",
                MODES.iter().map(|mode| mode.as_str().into()).collect(),
                state.approval_mode.as_str(),
                true,
            ),
        ],
        focus,
    });
}

fn choice(label: &str, options: Vec<String>, current: &str, inline: bool) -> FormField {
    let selected = options
        .iter()
        .position(|option| option == current)
        .unwrap_or_default();
    FormField {
        label: label.into(),
        kind: FormFieldKind::Choice {
            options,
            selected,
            inline,
        },
    }
}

fn peak_label(now: DateTime<Utc>, local: Option<FixedOffset>) -> String {
    let peak = is_peak(now);
    let next_hour = now
        .with_minute(0)
        .unwrap()
        .with_second(0)
        .unwrap()
        .with_nanosecond(0)
        .unwrap()
        + chrono::TimeDelta::hours(1);
    let boundary = std::iter::successors(Some(next_hour), |hour| {
        hour.checked_add_signed(chrono::TimeDelta::hours(1))
    })
    .find(|hour| is_peak(*hour) != peak)
    .expect("pricing changes on a working day");
    fn boundary_time<Tz: chrono::TimeZone>(now: DateTime<Tz>, boundary: DateTime<Tz>) -> String
    where
        Tz::Offset: std::fmt::Display,
    {
        let format = if now.date_naive() == boundary.date_naive() {
            "%H:%M"
        } else {
            "%a %H:%M"
        };
        boundary.format(format).to_string()
    }
    let time = local.map_or_else(
        || boundary_time(now.with_timezone(&Local), boundary.with_timezone(&Local)),
        |offset| boundary_time(now.with_timezone(&offset), boundary.with_timezone(&offset)),
    );
    let label = if peak {
        "Peak · prices are doubled"
    } else {
        "Off-peak · half price"
    };
    format!("{label} until {time}")
}

pub(super) fn view(surface: &CommandSurface, _data: &ModelModeState) -> SurfaceView {
    #[cfg(test)]
    let now = _data.clock.unwrap_or_else(rates::off_peak_instant);
    #[cfg(not(test))]
    let now = Utc::now();
    #[cfg(test)]
    let offset = _data
        .clock_offset
        .or_else(|| FixedOffset::east_opt(8 * 3600));
    #[cfg(not(test))]
    let offset = None;
    let multiplier = rates::time_of_use_multiplier(now);
    let models = surface
        .form
        .as_ref()
        .and_then(|form| form.fields.first())
        .and_then(|field| match &field.kind {
            FormFieldKind::Choice { options, .. } => Some(options.as_slice()),
            _ => None,
        })
        .unwrap_or_default();
    let items = models
        .iter()
        .map(|model| {
            let rates = rates::builtin_rates()
                .into_iter()
                .find(|(name, _)| *name == model)
                .map(|(_, price)| price);
            let meta = if let Some(price) = rates {
                vec![MetaField {
                    text: format!(
                        "${}/M in · ${} cached · ${}/M out",
                        price.input_cache_miss * multiplier,
                        price.input_cache_hit * multiplier,
                        price.output * multiplier
                    ),
                    priority: 1,
                }]
            } else if model == "auto" {
                vec![MetaField {
                    text: format!("{FLASH_MODEL} for the main conversation"),
                    priority: 1,
                }]
            } else {
                Vec::new()
            };
            SurfaceItem {
                id: model.clone(),
                title: model.clone(),
                meta,
                marker: None,
                group: None,
            }
        })
        .collect();
    SurfaceView {
        title: SurfaceKind::ModelMode.title().into(),
        title_note: Some(peak_label(now, offset)),
        form_error: None,
        tabs: vec![],
        search_placeholder: String::new(),
        items,
        empty_text: String::new(),
        detail: vec![],
        hints: vec![
            "↑↓ to choose model".into(),
            "←→ to change effort or mode".into(),
            "Tab to move between fields".into(),
            "Enter to apply".into(),
        ],
    }
}

pub(super) fn on_command(
    state: &mut AppState,
    surface: &mut CommandSurface,
    command: SurfaceCommand,
) -> SurfaceOutcome {
    if !matches!(command, SurfaceCommand::SubmitForm) {
        return SurfaceOutcome::Stay;
    }
    let SurfaceData::ModelMode(data) = &mut surface.data else {
        return SurfaceOutcome::Stay;
    };
    if data.pending.is_some() {
        return SurfaceOutcome::Stay;
    }
    let Some(form) = &surface.form else {
        return SurfaceOutcome::Stay;
    };
    let [model, effort, mode] = form.fields.as_slice() else {
        return SurfaceOutcome::Stay;
    };
    let FormFieldKind::Choice {
        options, selected, ..
    } = &model.kind
    else {
        return SurfaceOutcome::Stay;
    };
    let model = options[*selected].clone();
    let FormFieldKind::Choice {
        selected: effort, ..
    } = effort.kind
    else {
        return SurfaceOutcome::Stay;
    };
    let FormFieldKind::Choice { selected: mode, .. } = mode.kind else {
        return SurfaceOutcome::Stay;
    };
    let effort = EFFORTS[effort];
    let mode = MODES[mode];
    let model = (model != state.model_name).then_some(model);
    let effort = (effort != state.reasoning_effort).then_some(effort);
    let mode = (mode != state.approval_mode).then_some(mode);
    if model.is_none() && effort.is_none() && mode.is_none() {
        return SurfaceOutcome::Close;
    }
    static NEXT_ID: AtomicU64 = AtomicU64::new(1);
    let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    data.pending = Some(id);
    surface.notice = None;
    send_settings_change(
        state,
        &state.event_tx.clone(),
        model,
        effort,
        mode,
        Some(id),
    );
    SurfaceOutcome::Stay
}

pub(crate) fn settings_reply(state: &mut AppState, id: u64, result: Result<(), String>) {
    let surface = state.command_surface.as_mut().filter(
        |surface| matches!(&surface.data, SurfaceData::ModelMode(data) if data.pending == Some(id)),
    );
    match result {
        Ok(()) => {
            if surface.is_some() {
                state.clear_command_surface();
            }
            state.push_message(ChatMessage::System {
                text: format!(
                    "Model: {} · {} · {}",
                    state.model_name,
                    state.reasoning_effort.as_str(),
                    state.approval_mode.as_str()
                ),
                expanded: false,
            });
        }
        Err(message) => {
            if let Some(surface) = surface {
                if let SurfaceData::ModelMode(data) = &mut surface.data {
                    data.pending = None;
                }
                surface.notice = Some(message);
            }
        }
    }
}
