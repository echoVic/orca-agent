use orca_runtime::runtime_host::AlarmControl;
use orca_runtime::schedules::{
    PausedBy, SchedulesView, Task, TaskState, outcome_word, rule_words, task_details,
};
use orca_runtime::{Alarm, AlarmHold, AlarmsView, MAX_UNATTENDED_ALARM_WAKES};
use ratatui::text::Line;

use super::SurfaceCommand;
use crate::command_surface::{
    CommandSurface, ConfirmRequest, SurfaceData, SurfaceItem, SurfaceKind, SurfaceOutcome,
    SurfaceView, open_surface, single_line,
};
use crate::protocol::{ScheduleCommand, UserAction};
use crate::types::AppState;

pub(super) const SHORTCUTS: &[(char, &str)] = &[
    ('d', "cancel the alarm"),
    ('s', "pause or resume"),
    ('r', "run now"),
];

pub(crate) fn open(state: &mut AppState) {
    open_surface(state, SurfaceKind::Schedule, 0, "", SurfaceData::Schedule);
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Entry<'a> {
    Alarm(&'a Alarm),
    Task(&'a Task),
}

impl Entry<'_> {
    fn id(&self) -> &str {
        match self {
            Self::Alarm(alarm) => &alarm.id,
            Self::Task(task) => &task.id,
        }
    }

    fn order(&self) -> (u8, i64, u64) {
        match self {
            Self::Alarm(alarm) => (0, alarm.due_at_ms, 0),
            Self::Task(task) => {
                let id = task.id.trim_start_matches('s').parse().unwrap_or(u64::MAX);
                match (task.state, task.next_due_at_ms) {
                    (TaskState::Active, Some(due)) => (0, due, id),
                    (TaskState::Active, None) => (1, 0, id),
                    (
                        TaskState::Paused {
                            by: PausedBy::Person,
                        },
                        _,
                    ) => (2, 0, id),
                    (
                        TaskState::Paused {
                            by: PausedBy::Failures,
                        },
                        _,
                    ) => (3, 0, id),
                    (TaskState::Deleted, _) => {
                        unreachable!("the schedule view omits deleted tasks")
                    }
                }
            }
        }
    }
}

fn matching<'a>(
    alarms: Option<&'a AlarmsView>,
    schedules: Option<&'a SchedulesView>,
    query: &str,
) -> Vec<Entry<'a>> {
    let query = query.to_lowercase();
    let alarms = alarms
        .filter(|view| !view.read_only)
        .into_iter()
        .flat_map(|view| &view.alarms)
        .filter(|alarm| {
            query.is_empty()
                || alarm.id.contains(&query)
                || alarm.note.to_lowercase().contains(&query)
        })
        .map(Entry::Alarm);
    let tasks = schedules
        .into_iter()
        .flat_map(|view| &view.tasks)
        .filter(|task| {
            query.is_empty()
                || task.id.contains(&query)
                || task.name.to_lowercase().contains(&query)
                || rule_words(&task.rule).to_lowercase().contains(&query)
        })
        .map(Entry::Task);
    let mut rows: Vec<_> = alarms.chain(tasks).collect();
    // The stable sort preserves the alarm store order at equal due times.
    rows.sort_by_key(Entry::order);
    rows
}

pub(crate) fn update_selection(
    state: &mut AppState,
    previous_alarms: Option<Option<&AlarmsView>>,
    previous_schedules: Option<Option<&SchedulesView>>,
) {
    let Some(surface) = state
        .command_surface
        .as_mut()
        .filter(|surface| surface.kind == SurfaceKind::Schedule)
    else {
        return;
    };
    let alarms = state.alarms.as_ref();
    let schedules = state.schedules.as_ref();
    let old = matching(
        previous_alarms.unwrap_or(alarms),
        previous_schedules.unwrap_or(schedules),
        &surface.query,
    )
    .get(surface.selected)
    .copied();
    let rows = matching(alarms, schedules, &surface.query);
    let mut new = None;
    for (index, entry) in rows.into_iter().enumerate() {
        new = Some(entry);
        surface.selected = index;
        if old.as_ref().is_none_or(|old| old.id() == entry.id()) {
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
        let duration = orca_core::alarm_display::format_alarm_minutes(minutes);
        format!("{time} (in {duration})")
    } else {
        let minutes = now.saturating_sub(due) / 60_000;
        match minutes {
            0 => format!("{time} (on time)"),
            _ => {
                let duration = orca_core::alarm_display::format_alarm_minutes(minutes);
                format!("{time} ({duration} late)")
            }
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
pub(crate) mod tests {
    use super::*;
    use orca_runtime::schedules::{
        LiveRun, Outcome, PausedBy, Rule, RunEnd, ScheduleStore, Task, TaskDraft, TaskMode, Unit,
    };
    use std::sync::Arc;

    pub(crate) fn create_task(store: &ScheduleStore, name: &str, minutes: u32) -> Task {
        let draft = TaskDraft {
            name: name.into(),
            prompt: "Check the repository".into(),
            mode: TaskMode::AutoEdit,
            model: None,
            rule: Rule::Every {
                n: minutes,
                unit: Unit::Minutes,
            },
            run_limit_secs: None,
            failure_limit: None,
        };
        store
            .commit(store.normalize(None, draft, &chrono::Utc).unwrap())
            .unwrap()
    }

    #[test]
    fn recurring_detail_frame_preserves_card_columns_and_prompt_indent() {
        let store = ScheduleStore::restore(None, None);
        store.set_clock(Arc::new(|| 0));
        let mut task = create_task(&store, "Commit digest", 10);
        task.revision += 1;
        task.prompt =
            "Review the changes and summarize the tests and failures before reporting.".into();
        store.commit(task).unwrap();
        let mut state = crate::test_support::test_state();
        state.schedules = Some(store.view());
        state.alarms = Some(AlarmsView {
            alarms: vec![Alarm {
                id: "a1".into(),
                note: "Alarm:    keep old wrapping".into(),
                set_at_ms: 0,
                due_at_ms: 1_000,
            }],
            ..AlarmsView::default()
        });
        open(&mut state);
        let surface = state.command_surface.as_mut().unwrap();
        surface.selected = 1;
        surface.detail_open = true;
        let frame = crate::test_support::frame_string(&mut state, 46, 44);
        let lines: Vec<_> = frame.lines().collect();
        assert!(frame.contains("Name:      Commit digest"), "{frame}");
        let prompt = lines
            .iter()
            .position(|line| line.contains("Each run is given:"))
            .unwrap();
        let column = lines[prompt].find("Each run is given:").unwrap();
        assert!(
            lines[prompt + 1][column..].starts_with("  Review"),
            "{frame}"
        );
        assert!(lines[prompt + 2][column..].starts_with("  "), "{frame}");
        assert!(lines[prompt + 2].contains("reporting."), "{frame}");
        state.command_surface.as_mut().unwrap().selected = 0;
        let frame = crate::test_support::frame_string(&mut state, 46, 44);
        assert!(frame.contains("Alarm: keep old wrapping"), "{frame}");
    }

    #[test]
    fn recurring_schedule_rows_order_search_and_offer_only_applicable_controls() {
        let store = ScheduleStore::restore(None, None);
        store.set_clock(Arc::new(|| 0));
        let failure = create_task(&store, "Nightly tests", 120);
        let person = create_task(&store, "On hold", 60);
        let active = create_task(&store, "Commit digest", 30);
        let running = create_task(&store, "Health check", 90);
        store.pause(&person.id, PausedBy::Person).unwrap();
        let run = store.run_now(&failure.id, &chrono::Utc).unwrap();
        store
            .settle(
                &run.run_id,
                RunEnd {
                    outcome: Outcome::Failed,
                    reason: None,
                    text: None,
                    ended_at_ms: 0,
                    tokens: 0,
                    cost: 0.0,
                    run_session: None,
                },
                &chrono::Utc,
            )
            .unwrap();
        store.pause(&failure.id, PausedBy::Failures).unwrap();
        let run = store.run_now(&running.id, &chrono::Utc).unwrap();
        store.set_live(LiveRun {
            task_id: running.id.clone(),
            task_name: running.name.clone(),
            run_id: run.run_id,
            agent_task_id: "agent".into(),
            thread_id: None,
            started_at_ms: 0,
        });
        let mut state = crate::test_support::test_state();
        state.alarms = Some(AlarmsView {
            alarms: vec![Alarm {
                id: "a1".into(),
                note: "Check CI".into(),
                set_at_ms: 0,
                due_at_ms: 30 * 60_000,
            }],
            ..AlarmsView::default()
        });
        state.schedules = Some(store.view());
        state.alarm_now_ms = Some(Box::new(|| Some(0)));
        state.schedule_now_ms = Some(Box::new(|| Some(60_000)));
        state.alarm_time_zone = chrono::FixedOffset::east_opt(0);
        open(&mut state);
        let mut surface = state.command_surface.take().unwrap();
        let display =
            |state: &AppState, surface: &CommandSurface| super::super::view(state, surface, 120);
        let page = display(&state, &surface);
        assert_eq!(
            page.items
                .iter()
                .map(|item| item.title.as_str())
                .collect::<Vec<_>>(),
            [
                "a1 · 00:30 (in 30 min) · Check CI",
                "s3 · 00:30 (in 29 min) · Commit digest · Every 30 minutes",
                "s4 · 01:30 (in 89 min) · Health check · Every 90 minutes · running",
                "s2 · paused · On hold · Every 60 minutes",
                "s1 · paused after 1 failed runs · Nightly tests · Every 120 minutes · last failed",
            ]
        );
        for (index, expected) in [
            vec!["Ctrl+D to cancel the alarm"],
            vec!["Ctrl+S to pause", "Ctrl+R to run now", "Ctrl+D to delete"],
            vec!["Ctrl+S to pause", "Ctrl+D to delete"],
            vec!["Ctrl+S to resume", "Ctrl+R to run now", "Ctrl+D to delete"],
            vec!["Ctrl+S to resume", "Ctrl+R to run now", "Ctrl+D to delete"],
        ]
        .into_iter()
        .enumerate()
        {
            surface.selected = index;
            let page = display(&state, &surface);
            assert_eq!(
                page.hints
                    .iter()
                    .filter(|hint| ["Ctrl+D ", "Ctrl+S ", "Ctrl+R "]
                        .iter()
                        .any(|prefix| hint.starts_with(prefix)))
                    .map(String::as_str)
                    .collect::<Vec<_>>(),
                expected
            );
        }
        for (query, id) in [
            ("s3", &active.id),
            ("HEALTH CHECK", &running.id),
            ("every 60 minutes", &person.id),
        ] {
            surface.query = query.into();
            surface.selected = 0;
            let page = display(&state, &surface);
            assert_eq!(page.items.len(), 1);
            assert_eq!(&page.items[0].id, id);
        }
        surface.query = "does not exist".into();
        let page = display(&state, &surface);
        assert!(page.items.is_empty());
        assert_eq!(page.empty_text, "Nothing matches.");
        surface.query.clear();
        for (index, running) in [(1, false), (2, true)] {
            surface.selected = index;
            let SurfaceOutcome::Confirm(confirm) =
                on_command(&state, &surface, SurfaceCommand::Shortcut('d'))
            else {
                panic!("expected confirmation")
            };
            assert_eq!(
                confirm.title,
                format!("Delete recurring task s{}?", index + 2)
            );
            assert_eq!(confirm.confirm_label, "Delete task");
            assert_eq!(confirm.body[1], "Its history is kept.");
            assert_eq!(
                confirm.body.get(2).map(String::as_str),
                running.then_some("The current run will continue.")
            );
        }
        state.schedules.as_mut().unwrap().read_only = true;
        let page = display(&state, &surface);
        assert_eq!(
            page.title_note.as_deref(),
            Some("Saved by a newer version of Orca: read-only")
        );
        assert_eq!(page.items.len(), 5);
        assert!(!page.hints.iter().any(|hint| hint.starts_with("Ctrl+D")));
        assert!(matches!(
            on_command(&state, &surface, SurfaceCommand::Shortcut('d')),
            SurfaceOutcome::Stay
        ));
        state.alarms.as_mut().unwrap().hold = Some(AlarmHold::Interrupted);
        let page = display(&state, &surface);
        assert_eq!(
            page.title_note.as_deref(),
            Some("Waiting for your next message · Saved by a newer version of Orca: read-only")
        );
        assert!(matches!(
            on_command(&state, &surface, SurfaceCommand::Primary),
            SurfaceOutcome::Dispatch(UserAction::AlarmControl(AlarmControl::Continue))
        ));
        state.alarms.as_mut().unwrap().hold = None;
        state.alarms.as_mut().unwrap().alarms.clear();
        state.schedules = Some(SchedulesView::default());
        assert_eq!(
            display(&state, &surface).empty_text,
            "Nothing is scheduled. The agent sets an alarm with its alarm tool and proposes a recurring task with its schedule tool."
        );
    }

    #[test]
    fn recurring_schedule_renders_s61_states_and_orders_untimed_tasks_by_id() {
        let store = ScheduleStore::restore(None, None);
        store.set_clock(Arc::new(|| 10 * 60_000));
        let untimed = create_task(&store, "No dates", 10);
        let paused = create_task(&store, "Paused", 10);
        let timed = create_task(&store, "Timed", 10);
        let second_untimed = create_task(&store, "Also no dates", 10);
        store.pause(&paused.id, PausedBy::Person).unwrap();
        let run = store.run_now(&untimed.id, &chrono::Utc).unwrap();
        store.set_live(LiveRun {
            task_id: untimed.id.clone(),
            task_name: untimed.name.clone(),
            run_id: run.run_id.clone(),
            agent_task_id: "agent".into(),
            thread_id: None,
            started_at_ms: 10 * 60_000,
        });
        store
            .settle(
                &run.run_id,
                RunEnd {
                    outcome: Outcome::Report,
                    reason: None,
                    text: None,
                    ended_at_ms: 11 * 60_000,
                    tokens: 0,
                    cost: 0.0,
                    run_session: None,
                },
                &chrono::Utc,
            )
            .unwrap();
        let mut schedules = store.view();
        for task in &mut schedules.tasks {
            if task.id == untimed.id || task.id == second_untimed.id {
                task.next_due_at_ms = None;
            }
        }
        schedules.tasks.reverse();
        let mut state = crate::test_support::test_state();
        state.alarm_time_zone = chrono::FixedOffset::east_opt(0);
        state.schedules = Some(schedules);
        open(&mut state);
        let mut surface = state.command_surface.take().unwrap();
        surface.selected = 1;
        let page = view(&state, &surface);
        assert_eq!(
            page.items
                .iter()
                .map(|item| item.id.as_str())
                .collect::<Vec<_>>(),
            [&timed.id, &untimed.id, &second_untimed.id, &paused.id]
        );
        assert_eq!(
            page.items[1].title,
            "s1 · no next run · No dates · Every 10 minutes · running · last report"
        );
        assert_eq!(
            page.items[2].title,
            "s4 · no next run · Also no dates · Every 10 minutes"
        );
        let detail = page
            .detail
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>();
        assert_eq!(detail[0], "Recurring task s1 · running");
        assert!(detail.contains(&"Next runs: ".to_owned()));
        assert!(!detail.iter().any(|line| line.starts_with("Started:")));
        assert_eq!(
            detail.last().unwrap(),
            "Last run:  1970-01-01 00:10 · report"
        );
        surface.selected = 2;
        let page = view(&state, &surface);
        assert_eq!(
            page.hints,
            ["Ctrl+S to pause", "Ctrl+R to run now", "Ctrl+D to delete"]
        );
    }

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

fn task_is_running(view: Option<&SchedulesView>, task: &Task) -> bool {
    view.is_some_and(|view| view.live.iter().any(|run| run.task_id == task.id))
}

fn schedule_view<Tz: chrono::TimeZone>(
    state: &AppState,
    surface: &CommandSurface,
    zone: &Tz,
) -> SurfaceView
where
    Tz::Offset: std::fmt::Display,
{
    let alarms = state.alarms.as_ref();
    let schedules = state.schedules.as_ref();
    let alarm_now = state.alarm_now_ms.as_ref().and_then(|now| now());
    let task_now = state.schedule_now_ms.as_ref().and_then(|now| now());
    let rows = matching(alarms, schedules, &surface.query);
    let items = rows
        .iter()
        .map(|entry| {
            let title = match entry {
                Entry::Alarm(alarm) => format!(
                    "{} · {} · {}",
                    alarm.id,
                    alarm_time(alarm.due_at_ms, alarm_now, zone),
                    single_line(&alarm.note)
                ),
                Entry::Task(task) => {
                    use std::fmt::Write;

                    let next = match task.state {
                        TaskState::Active => task.next_due_at_ms.map_or_else(
                            || "no next run".into(),
                            |due| alarm_time(due, task_now, zone),
                        ),
                        TaskState::Paused {
                            by: PausedBy::Person,
                        } => "paused".into(),
                        TaskState::Paused {
                            by: PausedBy::Failures,
                        } => format!("paused after {} failed runs", task.failures_in_a_row),
                        TaskState::Deleted => unreachable!("the schedule view omits deleted tasks"),
                    };
                    let mut row = format!(
                        "{} · {next} · {} · {}",
                        task.id,
                        single_line(&task.name),
                        rule_words(&task.rule)
                    );
                    if task_is_running(schedules, task) {
                        row.push_str(" · running");
                    }
                    if let Some(outcome) = task.last_outcome {
                        write!(row, " · last {}", outcome_word(outcome)).expect("write to string");
                    }
                    row
                }
            };
            SurfaceItem {
                id: entry.id().into(),
                title,
                meta: vec![],
                marker: None,
                group: None,
            }
        })
        .collect();
    let hold = alarms
        .filter(|view| !view.read_only)
        .and_then(|view| view.hold);
    let mut title_note = hold.map(|hold| match hold {
        AlarmHold::Limit => format!("Held after {MAX_UNATTENDED_ALARM_WAKES} wakes without you"),
        AlarmHold::Interrupted => "Waiting for your next message".into(),
    });
    let read_only = schedules.is_some_and(|view| view.read_only);
    if read_only {
        let note = "Saved by a newer version of Orca: read-only";
        title_note =
            Some(title_note.map_or_else(|| note.into(), |hold| format!("{hold} · {note}")));
    }
    let empty_text = if !surface.query.is_empty() {
        "Nothing matches."
    } else {
        match alarms {
            None if schedules.is_none() => {
                "Alarms are available only in the main conversation of the terminal UI."
            }
            Some(view) if view.read_only => {
                "This conversation's alarms were saved by a newer version of Orca."
            }
            _ => {
                "Nothing is scheduled. The agent sets an alarm with its alarm tool and proposes a recurring task with its schedule tool."
            }
        }
    };
    let mut hints: Vec<_> = hold.iter().map(|_| "Enter to continue".into()).collect();
    let detail = match rows.get(surface.selected) {
        Some(Entry::Alarm(alarm)) => {
            hints.push("Ctrl+D to cancel the alarm".into());
            alarm.note.clone()
        }
        Some(Entry::Task(task)) => {
            let running = task_is_running(schedules, task);
            if !read_only {
                hints.push(
                    if task.state == TaskState::Active {
                        "Ctrl+S to pause"
                    } else {
                        "Ctrl+S to resume"
                    }
                    .into(),
                );
                if !running {
                    hints.push("Ctrl+R to run now".into());
                }
                hints.push("Ctrl+D to delete".into());
            }
            // With an unchanged rule the card previews the saved due time.
            task_details(task, running, task_now.unwrap_or_default(), zone)
        }
        None => String::new(),
    };
    SurfaceView {
        title: SurfaceKind::Schedule.title().into(),
        title_note,
        form_error: None,
        tabs: vec![],
        search_placeholder: "Search alarms and tasks".into(),
        items,
        empty_text: empty_text.into(),
        detail: detail
            .lines()
            .map(|line| Line::from(line.to_owned()))
            .collect(),
        hints,
    }
}

pub(super) fn view(state: &AppState, surface: &CommandSurface) -> SurfaceView {
    #[cfg(test)]
    if let Some(zone) = state.alarm_time_zone {
        return schedule_view(state, surface, &zone);
    }
    schedule_view(state, surface, &chrono::Local)
}

pub(super) fn on_command(
    state: &AppState,
    surface: &CommandSurface,
    command: SurfaceCommand,
) -> SurfaceOutcome {
    let alarms = state.alarms.as_ref();
    if matches!(command, SurfaceCommand::Primary)
        && alarms.is_some_and(|view| !view.read_only && view.hold.is_some())
    {
        return SurfaceOutcome::Dispatch(UserAction::AlarmControl(AlarmControl::Continue));
    }
    let schedules = state.schedules.as_ref();
    match (
        matching(alarms, schedules, &surface.query).get(surface.selected),
        command,
    ) {
        (Some(Entry::Alarm(alarm)), SurfaceCommand::Shortcut('d')) => {
            SurfaceOutcome::Confirm(ConfirmRequest {
                title: format!("Cancel alarm {}?", alarm.id),
                body: alarm.note.lines().map(str::to_owned).collect(),
                confirm_label: "Cancel alarm".into(),
                action: UserAction::AlarmControl(AlarmControl::Cancel {
                    id: alarm.id.clone(),
                })
                .into(),
            })
        }
        (Some(Entry::Task(task)), SurfaceCommand::Shortcut(key))
            if schedules.is_some_and(|view| !view.read_only) =>
        {
            let id = task.id.clone();
            let running = task_is_running(schedules, task);
            let action = match key {
                's' if task.state == TaskState::Active => ScheduleCommand::Pause { id },
                's' => ScheduleCommand::Resume { id },
                'r' if !running => ScheduleCommand::RunNow { id },
                'd' => {
                    let mut body = vec![task.name.clone(), "Its history is kept.".into()];
                    if running {
                        body.push("The current run will continue.".into());
                    }
                    return SurfaceOutcome::Confirm(ConfirmRequest {
                        title: format!("Delete recurring task {id}?"),
                        body,
                        confirm_label: "Delete task".into(),
                        action: UserAction::ScheduleCommand(ScheduleCommand::Delete { id }).into(),
                    });
                }
                _ => return SurfaceOutcome::Stay,
            };
            SurfaceOutcome::Dispatch(UserAction::ScheduleCommand(action))
        }
        _ => SurfaceOutcome::Stay,
    }
}
