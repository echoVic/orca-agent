use orca_runtime::runtime_host::AlarmControl;
use orca_runtime::{Alarm, AlarmHold, AlarmsView, MAX_UNATTENDED_ALARM_WAKES};
use ratatui::text::Line;

use super::SurfaceCommand;
use crate::command_surface::{
    CommandSurface, ConfirmRequest, SurfaceData, SurfaceItem, SurfaceKind, SurfaceOutcome,
    SurfaceView, open_surface, single_line,
};
use crate::protocol::UserAction;
use crate::types::AppState;

pub(super) const SHORTCUTS: &[(char, &str)] = &[('d', "cancel the alarm")];

pub(crate) fn open(state: &mut AppState) {
    open_surface(state, SurfaceKind::Schedule, 0, "", SurfaceData::Schedule);
}

fn matching<'a>(alarms: Option<&'a AlarmsView>, query: &str) -> impl Iterator<Item = &'a Alarm> {
    let query = query.to_lowercase();
    alarms
        .filter(|view| !view.read_only)
        .into_iter()
        .flat_map(|view| &view.alarms)
        .filter(move |alarm| {
            query.is_empty()
                || alarm.id.contains(&query)
                || alarm.note.to_lowercase().contains(&query)
        })
}

pub(crate) fn update_selection(state: &mut AppState, previous: Option<&AlarmsView>) {
    let Some(surface) = state
        .command_surface
        .as_mut()
        .filter(|surface| surface.kind == SurfaceKind::Schedule)
    else {
        return;
    };
    let old = matching(previous, &surface.query).nth(surface.selected);
    let mut new = None;
    for (index, alarm) in matching(state.alarms.as_ref(), &surface.query).enumerate() {
        // Keep the same alarm across insertions and removals. If it left the list,
        // the final match is the new selection.
        new = Some(alarm);
        surface.selected = index;
        if old.is_none_or(|old| old.id == alarm.id) {
            break;
        }
    }
    if new.is_none() {
        surface.selected = 0;
        surface.detail_open = false;
    }
    surface.scroll = surface.scroll.min(surface.selected);
    if old != new {
        surface.detail_scroll = 0;
    }
    state.surface_geometry = None;
}

fn alarm_time<Tz: chrono::TimeZone>(due: i64, now_ms: Option<i64>, zone: &Tz) -> String
where
    Tz::Offset: std::fmt::Display,
{
    let time = format_due_time(due, now_ms, zone);
    let Some(now) = now_ms else {
        return time;
    };
    if due >= now {
        let minutes = due.saturating_sub(now).saturating_add(59_999) / 60_000;
        match minutes {
            0..=119 => format!("{time} (in {minutes} min)"),
            _ => format!("{time} (in {} h {} min)", minutes / 60, minutes % 60),
        }
    } else {
        let minutes = now.saturating_sub(due) / 60_000;
        match minutes {
            0 => format!("{time} (on time)"),
            1..=119 => format!("{time} ({minutes} min late)"),
            _ => format!("{time} ({} h {} min late)", minutes / 60, minutes % 60),
        }
    }
}

pub(crate) fn format_due_time<Tz: chrono::TimeZone>(
    due_ms: i64,
    now_ms: Option<i64>,
    zone: &Tz,
) -> String
where
    Tz::Offset: std::fmt::Display,
{
    const DAY_MS: u64 = 24 * 60 * 60 * 1000;
    let format = if now_ms.is_some_and(|now| due_ms.abs_diff(now) < DAY_MS) {
        "%H:%M"
    } else {
        "%b %-d %H:%M"
    };
    chrono::DateTime::from_timestamp_millis(due_ms).map_or_else(
        || due_ms.to_string(),
        |due| due.with_timezone(zone).format(format).to_string(),
    )
}

#[cfg(test)]
mod tests {
    use super::alarm_time;

    #[test]
    fn schedule_words_waits_of_two_hours_or_more_in_hours() {
        for (minutes, expected) in [
            (119, "01:59 (in 119 min)"),
            (120, "02:00 (in 2 h 0 min)"),
            (2558, "Jan 2 18:38 (in 42 h 38 min)"),
        ] {
            assert_eq!(
                alarm_time(minutes * 60_000, Some(0), &chrono::Utc),
                expected
            );
        }
    }
}

pub(super) fn view(state: &AppState, surface: &CommandSurface) -> SurfaceView {
    let alarms = state.alarms.as_ref();
    let now_ms = state.alarm_now_ms.as_ref().and_then(|now| now());
    let due_text = |due| {
        #[cfg(test)]
        if let Some(zone) = state.alarm_time_zone {
            return alarm_time(due, now_ms, &zone);
        }
        alarm_time(due, now_ms, &chrono::Local)
    };
    let mut selected = None;
    let items = matching(alarms, &surface.query)
        .enumerate()
        .map(|(index, alarm)| {
            if index == surface.selected {
                selected = Some(alarm);
            }
            SurfaceItem {
                id: alarm.id.clone(),
                title: format!(
                    "{} · {} · {}",
                    alarm.id,
                    due_text(alarm.due_at_ms),
                    single_line(&alarm.note),
                ),
                meta: vec![],
                marker: None,
                group: None,
            }
        })
        .collect();
    let hold = alarms
        .filter(|view| !view.read_only)
        .and_then(|view| view.hold);
    let title_note = hold.map(|hold| match hold {
        AlarmHold::Limit => format!("Held after {MAX_UNATTENDED_ALARM_WAKES} wakes without you"),
        AlarmHold::Interrupted => "Waiting for your next message".into(),
    });
    let empty_text = match alarms {
        None => "Alarms are available only in the main conversation of the terminal UI.",
        Some(view) if view.read_only => {
            "This conversation's alarms were saved by a newer version of Orca."
        }
        Some(view) if view.alarms.is_empty() => {
            "No alarms are pending. The agent sets one with its alarm tool."
        }
        Some(_) => "No alarms match.",
    };
    SurfaceView {
        title: SurfaceKind::Schedule.title().into(),
        title_note,
        form_error: None,
        tabs: vec![],
        search_placeholder: "Search alarms".into(),
        items,
        empty_text: empty_text.into(),
        detail: selected.map_or_else(Vec::new, |alarm| {
            alarm
                .note
                .lines()
                .map(|line| Line::from(line.to_owned()))
                .collect()
        }),
        hints: hold.iter().map(|_| "Enter to continue".into()).collect(),
    }
}

pub(super) fn on_command(
    state: &AppState,
    surface: &CommandSurface,
    command: SurfaceCommand,
) -> SurfaceOutcome {
    let alarms = state.alarms.as_ref();
    match command {
        SurfaceCommand::Primary
            if alarms.is_some_and(|view| !view.read_only && view.hold.is_some()) =>
        {
            SurfaceOutcome::Dispatch(UserAction::AlarmControl(AlarmControl::Continue))
        }
        SurfaceCommand::Shortcut('d') => matching(alarms, &surface.query)
            .nth(surface.selected)
            .map_or(SurfaceOutcome::Stay, |alarm| {
                SurfaceOutcome::Confirm(ConfirmRequest {
                    title: format!("Cancel alarm {}?", alarm.id),
                    body: alarm.note.lines().map(str::to_owned).collect(),
                    confirm_label: "Cancel alarm".into(),
                    action: UserAction::AlarmControl(AlarmControl::Cancel {
                        id: alarm.id.clone(),
                    })
                    .into(),
                })
            }),
        _ => SurfaceOutcome::Stay,
    }
}
