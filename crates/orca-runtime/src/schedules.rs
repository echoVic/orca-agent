use std::fmt;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use chrono::{
    DateTime, Datelike, LocalResult, NaiveDateTime, NaiveTime, TimeDelta, TimeZone, Utc, Weekday,
};
use serde::{Deserialize, Serialize};
use tokio::sync::watch;

use crate::alarms::AlarmClock;
use crate::thread_store::SessionWriter;

pub mod delivery;

mod files;
pub mod run;

pub const MAX_TASKS: usize = 10;
pub const MIN_INTERVAL_MINUTES: u32 = 5;
pub const DEFAULT_RUN_LIMIT_SECS: u64 = 30 * 60;
pub const DEFAULT_FAILURE_LIMIT: u32 = 3;
pub const MAX_NOTES_BYTES: usize = 8 * 1024;
pub const MAX_TASK_NAME_CHARS: usize = 80;
pub const MAX_TASK_PROMPT_CHARS: usize = 4_000;
pub const SCHEDULES_RECORD_VERSION: u32 = 1;

const MINUTE_MS: i64 = 60_000;
const DAY_MS: i64 = 24 * 60 * MINUTE_MS;
const OVERLAP_REASON: &str = "the previous run was still under way";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Unit {
    Minutes,
    Hours,
    Days,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Days {
    Every,
    Weekdays,
    Named(Vec<Weekday>),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "kind")]
pub enum Rule {
    Every { n: u32, unit: Unit },
    At { hour: u8, minute: u8, days: Days },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum TaskMode {
    AutoEdit,
    FullAuto,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PausedBy {
    Person,
    Failures,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "state")]
pub enum TaskState {
    Active,
    Paused { by: PausedBy },
    Deleted,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    Report,
    Nothing,
    Failed,
    Skipped,
    Interrupted,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Task {
    pub id: String,
    pub revision: u64,
    pub name: String,
    pub rule: Rule,
    pub prompt: String,
    pub mode: TaskMode,
    pub model: Option<String>,
    pub run_limit_secs: u64,
    pub failure_limit: u32,
    pub state: TaskState,
    pub created_at_ms: i64,
    pub next_due_at_ms: Option<i64>,
    pub last_started_at_ms: Option<i64>,
    pub last_outcome: Option<Outcome>,
    pub failures_in_a_row: u32,
    pub in_flight: Option<InFlight>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grants: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    last_scheduled_due_at_ms: Option<i64>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct InFlight {
    pub run_id: String,
    pub due_at_ms: i64,
    pub started_at_ms: i64,
    pub makes_up: bool,
    pub previous_started_at_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    task_revision: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    failure_limit: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    previous_due_at_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    timetable_changed: bool,
}

/// The writer always marks this record ignorable for older releases.
/// To open read-only in this build, keep `runtime.schedules.snapshot` and use
/// a `version` other than 1. If the task shape changes, store the new entries
/// under another key and leave `tasks` empty or absent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SchedulesRecord {
    #[serde(default)]
    pub ignorable: bool,
    pub version: u32,
    #[serde(default = "first_task_id")]
    pub next_id: u64,
    #[serde(default)]
    pub tasks: Vec<Task>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pending_deliveries: Vec<PendingDelivery>,
}

const fn first_task_id() -> u64 {
    1
}

/// A proposal to normalize for confirmation before committing it.
#[derive(Debug, Clone)]
pub struct TaskDraft {
    pub name: String,
    pub rule: Rule,
    pub prompt: String,
    pub mode: TaskMode,
    pub model: Option<String>,
    pub run_limit_secs: Option<u64>,
    pub failure_limit: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunNowOutcome {
    Started { run_id: String },
    Skipped { run_id: String },
    Failed { run_id: String, reason: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScheduleError {
    ReadOnly,
    TooMany,
    NotFound(String),
    Deleted(String),
    AlreadyRunning(String),
    NotAttached,
    InvalidRule(String),
    NameTooLong,
    PromptTooLong,
    EmptyName,
    EmptyPrompt,
    Stale { id: String, revision: u64 },
    Io(String),
}

impl fmt::Display for ScheduleError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ReadOnly => f.write_str("This conversation's schedules are read-only."),
            Self::TooMany => write!(
                f,
                "This conversation already has {MAX_TASKS} recurring tasks."
            ),
            Self::NotFound(id) => write!(f, "No recurring task or active run has the id {id}."),
            Self::AlreadyRunning(id) => write!(f, "Recurring task {id} is already running."),
            Self::NotAttached => f.write_str("This conversation is not attached."),
            Self::Deleted(id) => write!(f, "Recurring task {id} has been deleted."),
            Self::InvalidRule(message) | Self::Io(message) => f.write_str(message),
            Self::NameTooLong => write!(
                f,
                "A task name can be at most {MAX_TASK_NAME_CHARS} characters."
            ),
            Self::PromptTooLong => write!(
                f,
                "A task prompt can be at most {MAX_TASK_PROMPT_CHARS} characters."
            ),
            Self::EmptyName => f.write_str("A recurring task needs a name."),
            Self::EmptyPrompt => f.write_str("A recurring task needs a prompt."),
            Self::Stale { id, revision } => {
                write!(f, "Recurring task {id} changed since revision {revision}.")
            }
        }
    }
}

impl std::error::Error for ScheduleError {}

impl From<io::Error> for ScheduleError {
    fn from(error: io::Error) -> Self {
        Self::Io(error.to_string())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DueRun {
    pub task: Task,
    pub run_id: String,
    pub due_at_ms: i64,
    pub makes_up: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingDelivery {
    pub run_id: String,
    pub task_id: String,
    pub name: String,
    pub due: String,
    pub outcome: Outcome,
    pub run_session: Option<String>,
    pub paused_after: Option<u32>,
}

pub struct Report {
    pub pending: PendingDelivery,
    pub text: String,
}

const UNREADABLE_REPORT: &str =
    "The report could not be read from the task's history. It is in the run's conversation.";

fn cut_report(mut text: String) -> String {
    const LIMIT: usize = 16_384;
    if text.len() > LIMIT {
        text.truncate(text.floor_char_boundary(LIMIT));
        text.push_str("\n\n[Cut here at 16 KiB. The whole report is in the run's conversation.]");
    }
    text
}

#[derive(Debug, Clone)]
pub struct RunEnd {
    pub text: Option<String>,
    pub outcome: Outcome,
    pub reason: Option<String>,
    pub ended_at_ms: i64,
    pub tokens: u64,
    pub cost: f64,
    pub run_session: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RunRecord {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    pub run_id: String,
    pub due_at_ms: i64,
    pub started_at_ms: i64,
    pub ended_at_ms: i64,
    pub outcome: Outcome,
    pub reason: Option<String>,
    pub duration_ms: i64,
    pub tokens: u64,
    pub cost: f64,
    pub run_session: Option<String>,
    pub makes_up: bool,
    pub task_revision: u64,
    // A coalesced skip is labelled with its first due time. Crash recovery
    // also needs the last due time, even if the local zone has since changed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    last_overlap_at_ms: Option<i64>,
}

impl RunEnd {
    fn without_usage(outcome: Outcome, reason: &str, ended_at_ms: i64) -> Self {
        Self {
            outcome,
            reason: Some(reason.to_owned()),
            text: None,
            ended_at_ms,
            tokens: 0,
            cost: 0.0,
            run_session: None,
        }
    }
}

impl RunRecord {
    fn from_end(task: &Task, flight: &InFlight, end: RunEnd) -> Self {
        Self {
            text: end
                .text
                .filter(|_| end.outcome == Outcome::Report)
                .map(cut_report),
            run_id: flight.run_id.clone(),
            due_at_ms: flight.due_at_ms,
            started_at_ms: flight.started_at_ms,
            ended_at_ms: end.ended_at_ms,
            outcome: end.outcome,
            reason: end.reason,
            duration_ms: end.ended_at_ms.saturating_sub(flight.started_at_ms).max(0),
            tokens: end.tokens,
            cost: end.cost,
            run_session: end.run_session,
            makes_up: flight.makes_up,
            task_revision: flight.task_revision.unwrap_or(task.revision),
            last_overlap_at_ms: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LiveRun {
    pub task_id: String,
    pub task_name: String,
    pub run_id: String,
    pub agent_task_id: String,
    pub thread_id: Option<String>,
    pub started_at_ms: i64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SchedulesView {
    pub tasks: Vec<Task>,
    pub read_only: bool,
    pub live: Vec<LiveRun>,
}

struct StoreState {
    snapshot: SchedulesRecord,
    read_only: bool,
    files: files::TaskFiles,
}

pub struct ScheduleStore {
    state: Mutex<StoreState>,
    clock: Mutex<AlarmClock>,
    monotonic_clock: Mutex<Arc<dyn Fn() -> Instant + Send + Sync>>,
    session_file: Option<PathBuf>,
    updates: watch::Sender<SchedulesView>,
}

impl ScheduleStore {
    /// `task_dir` is the conversation's `schedules` directory.
    pub fn restore(session_file: Option<&Path>, task_dir: Option<PathBuf>) -> Arc<Self> {
        let loaded = session_file
            .map(SessionWriter::read_schedules_snapshot)
            .transpose();
        let read_only = match &loaded {
            Ok(record) => record
                .as_ref()
                .and_then(Option::as_ref)
                .is_some_and(|record| record.version != SCHEDULES_RECORD_VERSION),
            Err(error) => {
                eprintln!("orca: failed to restore schedules: {error}");
                true
            }
        };
        let snapshot = loaded
            .ok()
            .flatten()
            .flatten()
            .unwrap_or_else(|| SchedulesRecord {
                ignorable: true,
                version: SCHEDULES_RECORD_VERSION,
                next_id: first_task_id(),
                tasks: Vec::new(),
                pending_deliveries: Vec::new(),
            });
        let (updates, _) = watch::channel(snapshot.view(read_only));
        Arc::new(Self {
            state: Mutex::new(StoreState {
                snapshot,
                read_only,
                files: files::TaskFiles::new(task_dir),
            }),
            clock: Mutex::new(Arc::new(|| Utc::now().timestamp_millis())),
            monotonic_clock: Mutex::new(Arc::new(Instant::now)),
            session_file: session_file.map(Path::to_path_buf),
            updates,
        })
    }

    pub fn now_ms(&self) -> i64 {
        let clock = Arc::clone(&self.clock.lock().expect("schedule clock lock"));
        clock()
    }

    pub fn set_clock(&self, clock: AlarmClock) {
        *self.clock.lock().expect("schedule clock lock") = clock;
    }

    #[doc(hidden)]
    pub fn set_monotonic_clock(&self, clock: Arc<dyn Fn() -> Instant + Send + Sync>) {
        *self
            .monotonic_clock
            .lock()
            .expect("schedule monotonic clock lock") = clock;
    }

    pub(crate) fn monotonic_now(&self) -> Instant {
        let clock = Arc::clone(
            &self
                .monotonic_clock
                .lock()
                .expect("schedule monotonic clock lock"),
        );
        clock()
    }

    pub fn normalize<Tz: TimeZone>(
        &self,
        id: Option<&str>,
        draft: TaskDraft,
        tz: &Tz,
    ) -> Result<Task, ScheduleError> {
        let now = self.now_ms();
        let state = self.state.lock().expect("schedule state lock");
        state.ensure_writable()?;
        let snapshot = &state.snapshot;
        let mut task = match id {
            Some(id) => snapshot.live_task(id)?.clone(),
            None => {
                snapshot.ensure_room()?;
                Task {
                    id: format!("s{}", snapshot.next_id),
                    revision: 0,
                    name: String::new(),
                    rule: draft.rule.clone(),
                    prompt: String::new(),
                    mode: draft.mode,
                    model: None,
                    run_limit_secs: DEFAULT_RUN_LIMIT_SECS,
                    failure_limit: DEFAULT_FAILURE_LIMIT,
                    state: TaskState::Active,
                    created_at_ms: now,
                    next_due_at_ms: None,
                    last_started_at_ms: None,
                    last_outcome: None,
                    failures_in_a_row: 0,
                    in_flight: None,
                    grants: None,
                    last_scheduled_due_at_ms: None,
                }
            }
        };
        task.revise()?;
        validate_text(&draft.name, &draft.prompt)?;
        draft.rule.validate()?;
        if task.state == TaskState::Active && (id.is_none() || task.rule != draft.rule) {
            task.next_due_at_ms = Some(required_next(&draft.rule, now, tz)?);
        }
        task.name = draft.name;
        task.rule = draft.rule;
        task.prompt = draft.prompt;
        task.mode = draft.mode;
        task.model = draft.model;
        task.run_limit_secs = draft.run_limit_secs.unwrap_or(DEFAULT_RUN_LIMIT_SECS);
        task.failure_limit = draft.failure_limit.unwrap_or(DEFAULT_FAILURE_LIMIT);
        Ok(task)
    }

    pub fn commit(&self, mut task: Task) -> Result<Task, ScheduleError> {
        self.change(|snapshot, _| {
            if let Some(saved) = snapshot.tasks.iter_mut().find(|saved| saved.id == task.id) {
                if saved.state == TaskState::Deleted {
                    return Err(ScheduleError::Deleted(task.id));
                }
                if saved.revision.checked_add(1) != Some(task.revision) {
                    return Err(task.stale());
                }
                // Runtime progress can occur while the person reads the card.
                task.state = saved.state;
                task.in_flight = saved.in_flight.clone();
                if saved.rule == task.rule {
                    task.next_due_at_ms = saved.next_due_at_ms;
                } else {
                    task.mark_timetable_changed();
                }
                task.last_started_at_ms = saved.last_started_at_ms;
                task.last_scheduled_due_at_ms = saved.last_scheduled_due_at_ms;
                task.last_outcome = saved.last_outcome;
                task.failures_in_a_row = saved.failures_in_a_row;
                task.grants = saved.grants.clone();
                *saved = task.clone();
            } else {
                if task.revision != 1 || task_number(&task.id) != Some(snapshot.next_id) {
                    return Err(task.stale());
                }
                snapshot.ensure_room()?;
                snapshot.next_id = snapshot
                    .next_id
                    .checked_add(1)
                    .ok_or_else(|| ScheduleError::Io("Schedule id counter exhausted.".into()))?;
                snapshot.tasks.push(task.clone());
            }
            Ok(task)
        })
    }

    pub fn pause(&self, id: &str, by: PausedBy) -> Result<Task, ScheduleError> {
        self.change_task(id, |task| {
            task.state = TaskState::Paused { by };
            task.next_due_at_ms = None;
            Ok(())
        })
    }

    pub fn resume<Tz: TimeZone>(&self, id: &str, tz: &Tz) -> Result<Task, ScheduleError> {
        let now = self.now_ms();
        self.change_task(id, |task| {
            if task.state
                == (TaskState::Paused {
                    by: PausedBy::Failures,
                })
            {
                task.failures_in_a_row = 0;
            }
            task.state = TaskState::Active;
            task.next_due_at_ms = Some(required_next(&task.rule, now, tz)?);
            task.mark_timetable_changed();
            Ok(())
        })
    }

    pub fn delete(&self, id: &str) -> Result<Task, ScheduleError> {
        self.change_task(id, |task| {
            task.state = TaskState::Deleted;
            task.next_due_at_ms = None;
            Ok(())
        })
    }

    fn change_task(
        &self,
        id: &str,
        change: impl FnOnce(&mut Task) -> Result<(), ScheduleError>,
    ) -> Result<Task, ScheduleError> {
        self.change(|snapshot, _| {
            let index = snapshot.live_index(id)?;
            let task = &mut snapshot.tasks[index];
            task.revise()?;
            change(task)?;
            Ok(task.clone())
        })
    }

    pub(crate) fn task_for_update(&self, id: &str) -> Result<Task, ScheduleError> {
        let state = self.state.lock().expect("schedule state lock");
        state.ensure_writable()?;
        state.snapshot.live_task(id).cloned()
    }

    pub fn list(&self) -> Vec<Task> {
        self.view().tasks
    }

    pub fn view(&self) -> SchedulesView {
        self.updates.borrow().clone()
    }

    pub fn subscribe(&self) -> watch::Receiver<SchedulesView> {
        self.updates.subscribe()
    }

    pub fn set_live(&self, run: LiveRun) {
        self.updates.send_modify(|view| {
            if let Some(previous) = view
                .live
                .iter_mut()
                .find(|entry| entry.run_id == run.run_id)
            {
                *previous = run;
            } else {
                view.live.push(run);
            }
        });
    }

    pub fn clear_live(&self, run_id: &str) {
        self.updates.send_if_modified(|view| {
            let len = view.live.len();
            view.live.retain(|run| run.run_id != run_id);
            view.live.len() != len
        });
    }

    pub fn recompute_at_rules<Tz: TimeZone>(&self, tz: &Tz) -> Result<(), ScheduleError> {
        let now = self.now_ms();
        self.change(|snapshot, _| {
            for task in &mut snapshot.tasks {
                if task.state == TaskState::Active
                    && matches!(task.rule, Rule::At { .. })
                    && task.next_due_at_ms.is_some_and(|due| due > now)
                {
                    let after = now.max(task.last_scheduled_due_at_ms.unwrap_or(now));
                    task.next_due_at_ms = Some(required_next(&task.rule, after, tz)?);
                }
            }
            Ok(())
        })
    }

    pub fn take_due<Tz: TimeZone>(&self, tz: &Tz) -> Vec<DueRun> {
        let now = self.now_ms();
        let result = self.change(|snapshot, files| {
            let mut due = Vec::new();
            for task in &mut snapshot.tasks {
                if task_number(&task.id).is_none() {
                    continue;
                }
                let Some(mut due_at) = task
                    .next_due_at_ms
                    .filter(|&at| at <= now && task.state == TaskState::Active)
                else {
                    continue;
                };
                // An edit or resume after a wall-clock reversal can revisit a due instant.
                if let Some(last) = task.last_scheduled_due_at_ms.filter(|&last| due_at <= last) {
                    task.next_due_at_ms = next_occurrence(&task.rule, due_at, last, tz);
                    let Some(next) = task.next_due_at_ms.filter(|&at| at <= now) else {
                        continue;
                    };
                    due_at = next;
                }
                if task.in_flight.is_some() {
                    let (last, later) = if let Some(interval) = task.rule.interval_ms() {
                        let later = (i128::from(now) - i128::from(due_at)) / i128::from(interval);
                        let last = i128::from(due_at) + later * i128::from(interval);
                        (last as i64, later)
                    } else {
                        let mut last = due_at;
                        let mut later = 0;
                        while let Some(at) = next_time(&task.rule, last, tz).filter(|&at| at <= now)
                        {
                            last = at;
                            later += 1;
                        }
                        (last, later)
                    };
                    let reason = match later {
                        0 => OVERLAP_REASON.to_owned(),
                        1 => format!("{OVERLAP_REASON} (and 1 later occurrence)"),
                        count => format!("{OVERLAP_REASON} (and {count} later occurrences)"),
                    };
                    let flight = InFlight {
                        run_id: format!("{}-{due_at}", task.id),
                        due_at_ms: due_at,
                        started_at_ms: now,
                        ..InFlight::default()
                    };
                    let mut record = RunRecord::from_end(
                        task,
                        &flight,
                        RunEnd::without_usage(Outcome::Skipped, &reason, now),
                    );
                    record.last_overlap_at_ms = Some(last);
                    let Ok((records, previous_overlap)) = files.record_runs(&task.id, vec![record])
                    else {
                        continue;
                    };
                    let recorded = &records[0];
                    let last = recorded.last_overlap_at_ms.unwrap_or(recorded.due_at_ms);
                    let last = last.max(previous_overlap.unwrap_or(last));
                    task.last_scheduled_due_at_ms = Some(last);
                    task.next_due_at_ms = next_time(&task.rule, last, tz);
                    task.last_outcome = Some(Outcome::Skipped);
                    continue;
                }
                let next_after_due = next_time(&task.rule, due_at, tz);
                let makes_up = next_after_due.is_some_and(|at| at <= now);
                let previous_due = task.next_due_at_ms;
                task.next_due_at_ms = next_time(&task.rule, now, tz);
                task.last_scheduled_due_at_ms = Some(due_at);
                let run = task.start(
                    format!("{}-{due_at}", task.id),
                    due_at,
                    now,
                    makes_up,
                    previous_due,
                );
                due.push(run);
            }
            due.sort_by_key(|run| (run.due_at_ms, task_number(&run.task.id)));
            Ok(due)
        });
        match result {
            Ok(runs) => runs,
            Err(ScheduleError::ReadOnly) => Vec::new(),
            Err(error) => {
                eprintln!("orca: failed to take due schedules: {error}");
                Vec::new()
            }
        }
    }

    pub fn run_now<Tz: TimeZone>(&self, id: &str, tz: &Tz) -> Result<DueRun, ScheduleError> {
        let now = self.now_ms();
        self.change(|snapshot, _| {
            let index = snapshot.live_index(id)?;
            let task = &mut snapshot.tasks[index];
            if task.in_flight.is_some() {
                return Err(ScheduleError::AlreadyRunning(id.to_owned()));
            }
            let previous_due = task.next_due_at_ms;
            if task.state == TaskState::Active && matches!(task.rule, Rule::Every { .. }) {
                task.next_due_at_ms = Some(required_next(&task.rule, now, tz)?);
            }
            // A manual run can share the millisecond of other manual or scheduled runs.
            let run_id = format!("{id}-{now}-{}", uuid::Uuid::new_v4());
            Ok(task.start(run_id, now, now, false, previous_due))
        })
    }

    pub fn skip<Tz: TimeZone>(
        &self,
        run: &DueRun,
        reason: &str,
        tz: &Tz,
    ) -> Result<(), ScheduleError> {
        self.settle(
            &run.run_id,
            RunEnd::without_usage(Outcome::Skipped, reason, self.now_ms()),
            tz,
        )
        .map(|_| ())
    }

    pub fn settle<Tz: TimeZone>(
        &self,
        run_id: &str,
        end: RunEnd,
        tz: &Tz,
    ) -> Result<Task, ScheduleError> {
        self.settle_run(run_id, end, tz).map(|(task, _)| task)
    }

    pub(crate) fn settle_run<Tz: TimeZone>(
        &self,
        run_id: &str,
        end: RunEnd,
        tz: &Tz,
    ) -> Result<(Task, RunRecord), ScheduleError> {
        self.change(|snapshot, files| {
            let task = snapshot
                .tasks
                .iter_mut()
                .find(|task| {
                    task_number(&task.id).is_some()
                        && task
                            .in_flight
                            .as_ref()
                            .is_some_and(|flight| flight.run_id == run_id)
                })
                .ok_or_else(|| ScheduleError::NotFound(run_id.to_owned()))?;
            let flight = task.in_flight.take().expect("found in-flight run");
            let proposed = RunRecord::from_end(task, &flight, end);
            let (mut records, last_overlap) = files.record_runs(&task.id, vec![proposed])?;
            // The overlap journal may be ahead of the due cursor after a crash.
            task.last_scheduled_due_at_ms = task.last_scheduled_due_at_ms.max(last_overlap);
            let record = records.pop().expect("one terminal record");
            let before = task.state;
            task.apply_end(&flight, &record)?;
            if matches!(record.outcome, Outcome::Report | Outcome::Failed) {
                let due = DateTime::from_timestamp_millis(record.due_at_ms).map_or_else(
                    || record.due_at_ms.to_string(),
                    |time| {
                        time.with_timezone(tz)
                            .naive_local()
                            .format("%Y-%m-%d %H:%M")
                            .to_string()
                    },
                );
                snapshot.pending_deliveries.push(PendingDelivery {
                    run_id: record.run_id.clone(),
                    task_id: task.id.clone(),
                    name: task.name.clone(),
                    due,
                    outcome: record.outcome,
                    run_session: record.run_session.clone(),
                    paused_after: (before != task.state
                        && task.state
                            == TaskState::Paused {
                                by: PausedBy::Failures,
                            })
                    .then_some(task.failures_in_a_row),
                });
            }
            Ok((task.clone(), record))
        })
    }

    pub fn settle_interrupted_on_restore<Tz: TimeZone>(&self, tz: &Tz) -> Vec<RunRecord> {
        let now = self.now_ms();
        let run_ids = {
            let state = self.state.lock().expect("schedule state lock");
            if state.read_only {
                return Vec::new();
            }
            state
                .snapshot
                .tasks
                .iter()
                .filter_map(|task| Some(task.in_flight.as_ref()?.run_id.clone()))
                .collect::<Vec<_>>()
        };
        run_ids
            .into_iter()
            .filter_map(|id| {
                let interrupted =
                    RunEnd::without_usage(Outcome::Interrupted, "Orca quit during the run", now);
                match self.settle_run(&id, interrupted, tz) {
                    Ok((_, record)) => Some(record),
                    Err(error) => {
                        eprintln!("orca: failed to settle an interrupted schedule: {error}");
                        None
                    }
                }
            })
            .collect()
    }

    pub fn deliverable(&self) -> Vec<Report> {
        let state = self.state.lock().expect("schedule state lock");
        if state.read_only {
            return Vec::new();
        }
        state
            .snapshot
            .pending_deliveries
            .iter()
            .map(|pending| {
                let text = task_number(&pending.task_id)
                    .and_then(|_| {
                        state
                            .files
                            .run(&pending.task_id, &pending.run_id)
                            .ok()
                            .flatten()
                    })
                    .and_then(|record| match record.outcome {
                        Outcome::Report => record.text,
                        Outcome::Failed => record.reason,
                        _ => None,
                    })
                    .unwrap_or_else(|| UNREADABLE_REPORT.to_owned());
                Report {
                    pending: pending.clone(),
                    text,
                }
            })
            .collect()
    }

    pub fn delivered(&self, run_id: &str) -> Result<(), ScheduleError> {
        self.change(|snapshot, _| {
            snapshot
                .pending_deliveries
                .retain(|pending| pending.run_id != run_id);
            Ok(())
        })
    }

    pub fn notes(&self, id: &str) -> Result<String, ScheduleError> {
        let state = self.state.lock().expect("schedule state lock");
        state.snapshot.index(id)?;
        Ok(state.files.notes(id)?)
    }

    pub fn write_notes(&self, id: &str, text: &str) -> Result<(), ScheduleError> {
        let mut state = self.state.lock().expect("schedule state lock");
        state.ensure_writable()?;
        state.snapshot.live_index(id)?;
        if text.len() > MAX_NOTES_BYTES {
            return Err(ScheduleError::Io(format!(
                "Task notes can be at most {MAX_NOTES_BYTES} bytes."
            )));
        }
        Ok(state.files.write_notes(id, text)?)
    }

    pub fn runs(&self, id: &str, limit: usize) -> Result<Vec<RunRecord>, ScheduleError> {
        let state = self.state.lock().expect("schedule state lock");
        state.snapshot.index(id)?;
        Ok(state.files.runs(id, limit)?)
    }

    fn change<T>(
        &self,
        apply: impl FnOnce(&mut SchedulesRecord, &mut files::TaskFiles) -> Result<T, ScheduleError>,
    ) -> Result<T, ScheduleError> {
        let mut state = self.state.lock().expect("schedule state lock");
        state.ensure_writable()?;
        let mut next = state.snapshot.clone();
        let result = apply(&mut next, &mut state.files)?;
        if next != state.snapshot {
            if let Some(path) = &self.session_file {
                SessionWriter::write_schedules_snapshot(path, &next)?;
            }
            let view = next.view(false);
            self.updates
                .send_modify(|current| current.tasks = view.tasks);
            state.snapshot = next;
        }
        Ok(result)
    }
}

impl StoreState {
    fn ensure_writable(&self) -> Result<(), ScheduleError> {
        if self.read_only {
            Err(ScheduleError::ReadOnly)
        } else {
            Ok(())
        }
    }
}

impl SchedulesRecord {
    fn view(&self, read_only: bool) -> SchedulesView {
        let mut tasks: Vec<_> = self
            .tasks
            .iter()
            .filter(|task| task.state != TaskState::Deleted)
            .cloned()
            .collect();
        tasks.sort_by_key(|task| {
            (
                task.state != TaskState::Active,
                task.next_due_at_ms.unwrap_or(i64::MAX),
                task_number(&task.id),
            )
        });
        SchedulesView {
            tasks,
            read_only,
            live: Vec::new(),
        }
    }

    fn index(&self, id: &str) -> Result<usize, ScheduleError> {
        task_number(id)
            .and_then(|_| self.tasks.iter().position(|task| task.id == id))
            .ok_or_else(|| ScheduleError::NotFound(id.to_owned()))
    }

    fn live_index(&self, id: &str) -> Result<usize, ScheduleError> {
        let index = self.index(id)?;
        if self.tasks[index].state == TaskState::Deleted {
            return Err(ScheduleError::Deleted(id.to_owned()));
        }
        Ok(index)
    }

    fn live_task(&self, id: &str) -> Result<&Task, ScheduleError> {
        self.live_index(id).map(|index| &self.tasks[index])
    }

    fn ensure_room(&self) -> Result<(), ScheduleError> {
        if self
            .tasks
            .iter()
            .filter(|task| task.state != TaskState::Deleted)
            .count()
            >= MAX_TASKS
        {
            return Err(ScheduleError::TooMany);
        }
        Ok(())
    }
}

impl Task {
    fn revise(&mut self) -> Result<(), ScheduleError> {
        self.revision = self
            .revision
            .checked_add(1)
            .ok_or_else(|| ScheduleError::Io("Schedule revision counter exhausted.".into()))?;
        Ok(())
    }

    fn stale(&self) -> ScheduleError {
        ScheduleError::Stale {
            id: self.id.clone(),
            revision: self.revision,
        }
    }

    fn mark_timetable_changed(&mut self) {
        if let Some(flight) = &mut self.in_flight {
            flight.timetable_changed = true;
        }
    }

    fn start(
        &mut self,
        run_id: String,
        due_at_ms: i64,
        now: i64,
        makes_up: bool,
        previous_due_at_ms: Option<i64>,
    ) -> DueRun {
        self.in_flight = Some(InFlight {
            run_id: run_id.clone(),
            due_at_ms,
            started_at_ms: now,
            makes_up,
            previous_started_at_ms: self.last_started_at_ms,
            task_revision: Some(self.revision),
            failure_limit: Some(self.failure_limit),
            previous_due_at_ms,
            timetable_changed: false,
        });
        self.last_started_at_ms = Some(now);
        DueRun {
            task: self.clone(),
            run_id,
            due_at_ms,
            makes_up,
        }
    }

    fn apply_end(&mut self, flight: &InFlight, record: &RunRecord) -> Result<(), ScheduleError> {
        self.last_outcome = Some(record.outcome);
        match record.outcome {
            Outcome::Failed => {
                self.failures_in_a_row = self.failures_in_a_row.saturating_add(1);
                let paused_by_failures = TaskState::Paused {
                    by: PausedBy::Failures,
                };
                if self.state != TaskState::Deleted
                    && self.state != paused_by_failures
                    && self.failures_in_a_row >= flight.failure_limit.unwrap_or(self.failure_limit)
                {
                    self.revise()?;
                    self.state = paused_by_failures;
                    self.next_due_at_ms = None;
                }
            }
            Outcome::Report | Outcome::Nothing => self.failures_in_a_row = 0,
            Outcome::Skipped => self.last_started_at_ms = flight.previous_started_at_ms,
            Outcome::Interrupted => (),
        }
        if self.state == TaskState::Active
            && !flight.timetable_changed
            && let Some(interval) = self.rule.interval_ms()
        {
            let advance_after = record.ended_at_ms;
            match record.outcome {
                Outcome::Skipped => {
                    let next = match flight.previous_started_at_ms {
                        Some(previous) => {
                            next_interval(previous, advance_after.max(flight.due_at_ms), interval)
                        }
                        None => flight.previous_due_at_ms.and_then(|due| {
                            if due > advance_after {
                                Some(due)
                            } else {
                                next_interval(due, advance_after, interval)
                            }
                        }),
                    };
                    self.next_due_at_ms = next;
                }
                Outcome::Report | Outcome::Nothing | Outcome::Failed => {
                    self.next_due_at_ms = self.next_due_at_ms.and_then(|due| {
                        if due > advance_after {
                            Some(due)
                        } else {
                            next_interval(due, advance_after, interval)
                        }
                    });
                }
                Outcome::Interrupted => (),
            }
        }
        Ok(())
    }
}

pub(crate) fn task_number(id: &str) -> Option<u64> {
    let digits = id.strip_prefix('s')?;
    if digits.starts_with('0') || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    digits.parse().ok()
}

fn validate_text(name: &str, prompt: &str) -> Result<(), ScheduleError> {
    if name.trim().is_empty() {
        return Err(ScheduleError::EmptyName);
    }
    if prompt.trim().is_empty() {
        return Err(ScheduleError::EmptyPrompt);
    }
    if name.chars().take(MAX_TASK_NAME_CHARS + 1).count() > MAX_TASK_NAME_CHARS {
        return Err(ScheduleError::NameTooLong);
    }
    if prompt.chars().take(MAX_TASK_PROMPT_CHARS + 1).count() > MAX_TASK_PROMPT_CHARS {
        return Err(ScheduleError::PromptTooLong);
    }
    Ok(())
}

impl Rule {
    fn interval_ms(&self) -> Option<i64> {
        let Self::Every { n, unit } = *self else {
            return None;
        };
        let unit_ms = match unit {
            Unit::Minutes => MINUTE_MS,
            Unit::Hours => 60 * MINUTE_MS,
            Unit::Days => DAY_MS,
        };
        let duration = i64::from(n).checked_mul(unit_ms)?;
        (i64::from(MIN_INTERVAL_MINUTES) * MINUTE_MS..=365 * DAY_MS)
            .contains(&duration)
            .then_some(duration)
    }

    fn validate(&self) -> Result<(), ScheduleError> {
        match self {
            Self::Every { .. } if self.interval_ms().is_none() => Err(ScheduleError::InvalidRule(
                "An interval must be between 5 minutes and 365 days.".into(),
            )),
            Self::At { hour, minute, days } => {
                if *hour >= 24 || *minute >= 60 {
                    return Err(ScheduleError::InvalidRule(
                        "Choose a time from 00:00 through 23:59.".into(),
                    ));
                }
                if let Days::Named(days) = days
                    && (days.is_empty()
                        || days
                            .iter()
                            .enumerate()
                            .any(|(index, day)| days[..index].contains(day)))
                {
                    return Err(ScheduleError::InvalidRule(
                        "Choose at least one weekday without duplicates.".into(),
                    ));
                }
                Ok(())
            }
            _ => Ok(()),
        }
    }
}

fn next_interval(anchor: i64, after: i64, interval: i64) -> Option<i64> {
    let elapsed = (i128::from(after) - i128::from(anchor)).max(0);
    let interval = i128::from(interval);
    (i128::from(anchor) + (elapsed / interval + 1) * interval)
        .try_into()
        .ok()
}

fn next_occurrence<Tz: TimeZone>(rule: &Rule, anchor: i64, after: i64, tz: &Tz) -> Option<i64> {
    match rule.interval_ms() {
        Some(interval) => next_interval(anchor, after, interval),
        None => next_time(rule, after, tz),
    }
}

pub(crate) fn required_next<Tz: TimeZone>(
    rule: &Rule,
    now: i64,
    tz: &Tz,
) -> Result<i64, ScheduleError> {
    next_time(rule, now, tz).ok_or_else(|| {
        ScheduleError::InvalidRule("The timetable has no representable next occurrence.".into())
    })
}

fn next_time<Tz: TimeZone>(rule: &Rule, after: i64, tz: &Tz) -> Option<i64> {
    let Rule::At { hour, minute, days } = rule else {
        return after.checked_add(rule.interval_ms()?);
    };
    if matches!(days, Days::Named(days) if days.is_empty()) {
        return None;
    }
    let time = NaiveTime::from_hms_opt((*hour).into(), (*minute).into(), 0)?;
    let after_utc = DateTime::from_timestamp_millis(after)?;
    let offset = tz.offset_from_utc_datetime(&after_utc.naive_utc());
    let mut date = after_utc
        .naive_utc()
        .checked_add_offset(chrono::Offset::fix(&offset))?
        .date();
    loop {
        let weekday = date.weekday();
        let allowed = match days {
            Days::Every => true,
            Days::Weekdays => !matches!(weekday, Weekday::Sat | Weekday::Sun),
            Days::Named(days) => days.contains(&weekday),
        };
        if allowed {
            let at = resolve_local(date.and_time(time), tz)?;
            if at > after {
                return Some(at);
            }
        }
        date = date.succ_opt()?;
    }
}

fn resolve_local<Tz: TimeZone>(mut local: NaiveDateTime, tz: &Tz) -> Option<i64> {
    loop {
        match tz.from_local_datetime(&local) {
            LocalResult::Single(at) => return Some(at.timestamp_millis()),
            LocalResult::Ambiguous(earlier, later) => {
                return Some(earlier.timestamp_millis().min(later.timestamp_millis()));
            }
            LocalResult::None => local = local.checked_add_signed(TimeDelta::minutes(1))?,
        }
    }
}

pub fn next_times<Tz: TimeZone>(rule: &Rule, after_ms: i64, count: usize, tz: &Tz) -> Vec<i64> {
    if rule.validate().is_err() {
        return Vec::new();
    }
    std::iter::successors(next_time(rule, after_ms, tz), |&last| {
        next_time(rule, last, tz)
    })
    .take(count)
    .collect()
}

pub fn rule_words(rule: &Rule) -> String {
    match rule {
        Rule::Every {
            n: 1,
            unit: Unit::Hours,
        } => "Every hour".into(),
        Rule::Every {
            n: 1,
            unit: Unit::Days,
        } => "Every day".into(),
        Rule::Every { n, unit } => format!("Every {}", interval_words(*n, *unit)),
        Rule::At { hour, minute, days } => {
            let days = match days {
                Days::Every => "Every day".into(),
                Days::Weekdays => "Weekdays".into(),
                Days::Named(days) => {
                    let names = days.iter().map(ToString::to_string).collect::<Vec<_>>();
                    match names.split_last() {
                        Some((last, rest)) if !rest.is_empty() => {
                            format!("{} and {last}", rest.join(", "))
                        }
                        _ => names.join(", "),
                    }
                }
            };
            format!("{days} at {hour:02}:{minute:02}")
        }
    }
}

fn interval_words(n: u32, unit: Unit) -> String {
    let unit = match unit {
        Unit::Minutes => "minute",
        Unit::Hours => "hour",
        Unit::Days => "day",
    };
    let plural = if n == 1 { "" } else { "s" };
    format!("{n} {unit}{plural}")
}

pub(crate) fn mode_name(mode: TaskMode) -> &'static str {
    match mode {
        TaskMode::AutoEdit => "auto-edit",
        TaskMode::FullAuto => "full-auto",
    }
}

pub fn card_text<Tz: TimeZone>(
    before: Option<&Task>,
    after: &Task,
    now_ms: i64,
    tz: &Tz,
) -> String {
    let mode = |task: &Task| match task.mode {
        TaskMode::AutoEdit => {
            "auto-edit. It edits files in this project. Its shell commands have no network."
                .to_owned()
        }
        TaskMode::FullAuto => "full-auto".to_owned(),
    };
    let model = |task: &Task| match &task.model {
        Some(name) => format!("{name} (pinned)"),
        None => "the conversation's model at the time of each run".to_owned(),
    };
    let limits = |task: &Task| {
        format!(
            "{} min a run; paused after {} failed runs in a row",
            task.run_limit_secs / 60,
            task.failure_limit,
        )
    };
    let field = |label: &str, value: String, old: Option<String>| match old {
        Some(old) if old != value => format!("{label}{value} (was: {old})"),
        _ => format!("{label}{value}"),
    };
    let mut when = rule_words(&after.rule);
    if before.is_none()
        && let Rule::Every { n, unit } = &after.rule
    {
        when.push_str(&format!(", first in {}", interval_words(*n, *unit)));
    }
    let next = if matches!(after.state, TaskState::Paused { .. }) {
        "none while the task is paused".to_owned()
    } else {
        let times = if before.is_some_and(|task| task.rule == after.rule) {
            after.next_due_at_ms.map_or_else(Vec::new, |due| {
                let mut times = vec![due];
                times.extend(next_times(&after.rule, due, 2, tz));
                times
            })
        } else {
            next_times(&after.rule, now_ms, 3, tz)
        };
        times
            .into_iter()
            .filter_map(|ms| tz.timestamp_millis_opt(ms).single())
            .map(|time| time.naive_local().format("%a %Y-%m-%d %H:%M").to_string())
            .collect::<Vec<_>>()
            .join(" · ")
    };
    let mut lines = vec![
        match before {
            Some(_) => format!("Change recurring task {}", after.id),
            None => "New recurring task".to_owned(),
        },
        field(
            "Name:      ",
            after.name.clone(),
            before.map(|task| task.name.clone()),
        ),
        field(
            "When:      ",
            when,
            before.map(|task| rule_words(&task.rule)),
        ),
        format!("Next runs: {next}"),
        field(
            "Mode:      ",
            mode(after),
            before
                .filter(|task| task.mode != after.mode)
                .map(|task| mode_name(task.mode).to_owned()),
        ),
    ];
    if after.mode == TaskMode::FullAuto {
        lines.push("Unattended, with full access: this task can push code, use the network and run commands outside the sandbox.".into());
    }
    lines.extend([
        field("Model:     ", model(after), before.map(model)),
        field("Limits:    ", limits(after), before.map(limits)),
        if before.is_some_and(|task| task.prompt != after.prompt) {
            "Each run is given (changed):".into()
        } else {
            "Each run is given:".into()
        },
    ]);
    lines.extend(after.prompt.split('\n').map(|line| format!("  {line}")));
    lines.join("\n")
}

pub fn outcome_word(outcome: Outcome) -> &'static str {
    match outcome {
        Outcome::Report => "report",
        Outcome::Nothing => "nothing",
        Outcome::Failed => "failed",
        Outcome::Skipped => "skipped",
        Outcome::Interrupted => "interrupted",
    }
}

pub fn display_schedule_time(at: i64, tz: &impl TimeZone) -> String {
    tz.timestamp_millis_opt(at).single().map_or_else(
        || at.to_string(),
        |time| time.naive_local().format("%Y-%m-%d %H:%M").to_string(),
    )
}

pub fn task_details<Tz: TimeZone>(task: &Task, live: bool, now_ms: i64, tz: &Tz) -> String {
    use fmt::Write;

    let flight = task.in_flight.as_ref();
    let status = match task.state {
        TaskState::Active if live => "running".into(),
        TaskState::Active => "active".into(),
        TaskState::Paused {
            by: PausedBy::Person,
        } => "paused by you".into(),
        TaskState::Paused {
            by: PausedBy::Failures,
        } => {
            format!("paused after {} failed runs", task.failures_in_a_row)
        }
        TaskState::Deleted => "deleted".into(),
    };
    let card = card_text(Some(task), task, now_ms, tz);
    let (_, fields) = card.split_once('\n').expect("card has fields");
    let mut detail = format!("Recurring task {} · {status}\n{fields}", task.id);
    if live && let Some(flight) = flight {
        write!(
            detail,
            "\nStarted:   {}",
            display_schedule_time(flight.started_at_ms, tz)
        )
        .expect("write to string");
    }
    if let Some(outcome) = task.last_outcome {
        let last_start = match flight {
            Some(flight) => flight.previous_started_at_ms,
            None => task.last_started_at_ms,
        };
        let word = outcome_word(outcome);
        let last_run = match (outcome, last_start) {
            (Outcome::Skipped, Some(at)) => {
                format!("{word} · last started {}", display_schedule_time(at, tz))
            }
            (_, Some(at)) => format!("{} · {word}", display_schedule_time(at, tz)),
            (_, None) => word.to_owned(),
        };
        write!(detail, "\nLast run:  {last_run}").expect("write to string");
    }
    detail
}

pub fn describe_rule(rule: &Rule) -> String {
    match rule {
        Rule::Every { n, unit } => {
            let unit = match unit {
                Unit::Minutes => "minute",
                Unit::Hours => "hour",
                Unit::Days => "day",
            };
            let plural = if *n == 1 { "" } else { "s" };
            format!("every {n} {unit}{plural}")
        }
        Rule::At { hour, minute, days } => {
            let days = match days {
                Days::Every => "every day".to_owned(),
                Days::Weekdays => "weekdays".to_owned(),
                Days::Named(days) => {
                    let mut names = String::new();
                    for (index, day) in days.iter().enumerate() {
                        if index > 0 {
                            names.push_str(", ");
                        }
                        use fmt::Write;
                        write!(names, "{day}").expect("write to string");
                    }
                    names
                }
            };
            format!("{days} at {hour:02}:{minute:02}")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{FixedOffset, LocalResult, NaiveDate, NaiveDateTime, TimeZone, Utc};
    use std::sync::atomic::{AtomicI64, Ordering};

    const MINUTE: i64 = 60_000;

    fn interval() -> Rule {
        Rule::Every {
            n: 10,
            unit: Unit::Minutes,
        }
    }

    fn draft(rule: Rule) -> TaskDraft {
        TaskDraft {
            name: "Check CI".into(),
            rule,
            prompt: "Read the CI results".into(),
            mode: TaskMode::AutoEdit,
            model: None,
            run_limit_secs: None,
            failure_limit: None,
        }
    }

    fn clock(store: &ScheduleStore, start: i64) -> Arc<AtomicI64> {
        let now = Arc::new(AtomicI64::new(start));
        let read = Arc::clone(&now);
        store.set_clock(Arc::new(move || read.load(Ordering::SeqCst)));
        now
    }

    fn create(store: &ScheduleStore, rule: Rule) -> Task {
        store
            .commit(store.normalize(None, draft(rule), &Utc).unwrap())
            .unwrap()
    }

    fn end(outcome: Outcome, ended_at_ms: i64) -> RunEnd {
        RunEnd {
            outcome,
            reason: None,
            text: None,
            ended_at_ms,
            tokens: 12,
            cost: 0.25,
            run_session: Some("child".into()),
        }
    }

    #[test]
    fn recurring_detail_separates_current_start_from_the_last_outcome() {
        let session = tempfile::NamedTempFile::new().unwrap();
        let store = ScheduleStore::restore(Some(session.path()), None);
        let now = clock(&store, 10 * MINUTE);
        let created = create(&store, interval());
        let detail = |task: &Task, live| task_details(task, live, store.now_ms(), &Utc);
        let fresh = detail(&created, false);
        assert!(fresh.starts_with("Recurring task s1 · active\nName:      "));
        assert!(fresh.contains("Next runs: Thu 1970-01-01 00:20 · Thu 1970-01-01 00:30"));
        assert!(!fresh.contains("Last run:"));

        let first = store.run_now("s1", &Utc).unwrap();
        store
            .settle(&first.run_id, end(Outcome::Report, 10 * MINUTE), &Utc)
            .unwrap();
        now.store(17 * MINUTE, Ordering::SeqCst);
        let second = store.run_now("s1", &Utc).unwrap();
        let running = detail(&second.task, true);
        assert!(running.starts_with("Recurring task s1 · running\n"));
        assert!(
            running.ends_with("Started:   1970-01-01 00:17\nLast run:  1970-01-01 00:10 · report")
        );

        store.skip(&second, "capacity", &Utc).unwrap();
        let paused = store.pause("s1", PausedBy::Person).unwrap();
        let text = detail(&paused, false);
        assert!(text.starts_with("Recurring task s1 · paused by you\n"));
        assert!(text.contains("Next runs: none while the task is paused"));
        assert!(text.ends_with("Last run:  skipped · last started 1970-01-01 00:10"));
        let reopened = ScheduleStore::restore(Some(session.path()), None);
        assert_eq!(detail(&reopened.view().tasks[0], false), text);

        let created = create(&store, interval());
        let first = store.run_now(&created.id, &Utc).unwrap();
        store.skip(&first, "capacity", &Utc).unwrap();
        let skipped = store
            .view()
            .tasks
            .into_iter()
            .find(|task| task.id == created.id)
            .unwrap();
        assert!(detail(&skipped, false).ends_with("Last run:  skipped"));
    }

    #[test]
    fn recurring_detail_watch_can_retain_live_after_the_task_settles() {
        let store = ScheduleStore::restore(None, None);
        clock(&store, 10 * MINUTE);
        let task = create(&store, interval());
        let run = store.run_now(&task.id, &Utc).unwrap();
        store.set_live(LiveRun {
            task_id: task.id.clone(),
            task_name: task.name.clone(),
            run_id: run.run_id.clone(),
            agent_task_id: "task-scheduled-test".into(),
            thread_id: None,
            started_at_ms: 10 * MINUTE,
        });
        let mut updates = store.subscribe();
        assert!(updates.borrow_and_update().tasks[0].in_flight.is_some());

        store
            .settle_run(&run.run_id, end(Outcome::Report, 11 * MINUTE), &Utc)
            .unwrap();
        assert!(updates.has_changed().unwrap());
        let settled = updates.borrow_and_update().clone();
        assert_eq!(settled.live[0].run_id, run.run_id);
        assert_eq!(settled.live[0].started_at_ms, 10 * MINUTE);
        assert!(settled.tasks[0].in_flight.is_none());
        assert_eq!(settled.tasks[0].last_outcome, Some(Outcome::Report));

        store.clear_live(&run.run_id);
        assert!(updates.borrow_and_update().live.is_empty());
    }

    #[test]
    fn recurring_detail_active_task_can_lose_its_next_due_time() {
        let session = tempfile::NamedTempFile::new().unwrap();
        let store = ScheduleStore::restore(Some(session.path()), None);
        let final_due = chrono::NaiveDate::MAX
            .and_hms_opt(0, 0, 0)
            .unwrap()
            .and_utc()
            .timestamp_millis();
        let now = clock(&store, final_due - MINUTE);
        let task = create(
            &store,
            Rule::At {
                hour: 0,
                minute: 0,
                days: Days::Every,
            },
        );
        assert_eq!(task.next_due_at_ms, Some(final_due));

        now.store(final_due, Ordering::SeqCst);
        let run = store.take_due(&Utc).pop().unwrap();
        store
            .settle_run(&run.run_id, end(Outcome::Nothing, final_due), &Utc)
            .unwrap();
        let reopened = ScheduleStore::restore(Some(session.path()), None);
        for view in [store.view(), reopened.view()] {
            assert_eq!(view.tasks[0].state, TaskState::Active);
            assert_eq!(view.tasks[0].next_due_at_ms, None);
        }
    }

    #[test]
    fn recurring_card_uses_the_plan_rule_words() {
        for (n, unit, expected) in [
            (30, Unit::Minutes, "Every 30 minutes"),
            (1, Unit::Hours, "Every hour"),
            (2, Unit::Hours, "Every 2 hours"),
            (1, Unit::Days, "Every day"),
            (3, Unit::Days, "Every 3 days"),
        ] {
            assert_eq!(rule_words(&Rule::Every { n, unit }), expected);
        }
        for (days, expected) in [
            (Days::Every, "Every day at 09:00"),
            (Days::Weekdays, "Weekdays at 09:00"),
            (
                Days::Named(vec![Weekday::Mon, Weekday::Wed, Weekday::Fri]),
                "Mon, Wed and Fri at 09:00",
            ),
        ] {
            assert_eq!(
                rule_words(&Rule::At {
                    hour: 9,
                    minute: 0,
                    days
                }),
                expected
            );
        }
    }

    #[test]
    fn recurring_card_create_shows_all_fields_in_both_modes() {
        let store = ScheduleStore::restore(None, None);
        let now = Utc
            .with_ymd_and_hms(2026, 12, 4, 10, 0, 0)
            .unwrap()
            .timestamp_millis();
        clock(&store, now);
        let mut input = draft(Rule::At {
            hour: 9,
            minute: 0,
            days: Days::Every,
        });
        input.name = "Daily commit summary".into();
        input.prompt = "Read the commits.\n\nSummarise them.".into();
        let mut task = store.normalize(None, input, &Utc).unwrap();
        let expected = concat!(
            "New recurring task\n",
            "Name:      Daily commit summary\n",
            "When:      Every day at 09:00\n",
            "Next runs: Sat 2026-12-05 09:00 · Sun 2026-12-06 09:00 · Mon 2026-12-07 09:00\n",
            "Mode:      auto-edit. It edits files in this project. Its shell commands have no network.\n",
            "Model:     the conversation's model at the time of each run\n",
            "Limits:    30 min a run; paused after 3 failed runs in a row\n",
            "Each run is given:\n",
            "  Read the commits.\n  \n  Summarise them.",
        );
        assert_eq!(card_text(None, &task, now, &Utc), expected);
        task.mode = TaskMode::FullAuto;
        assert_eq!(card_text(None, &task, now, &Utc), expected.replace(
            "auto-edit. It edits files in this project. Its shell commands have no network.",
            "full-auto\nUnattended, with full access: this task can push code, use the network and run commands outside the sandbox.",
        ));
        task.rule = Rule::Every {
            n: 2,
            unit: Unit::Hours,
        };
        assert!(
            card_text(None, &task, now, &Utc)
                .contains("When:      Every 2 hours, first in 2 hours\n")
        );
    }

    #[test]
    fn recurring_card_update_marks_each_changed_field() {
        let store = ScheduleStore::restore(None, None);
        let now = Utc
            .with_ymd_and_hms(2026, 12, 4, 10, 0, 0)
            .unwrap()
            .timestamp_millis();
        clock(&store, now);
        let before = create(&store, interval());
        let changes: [(fn(&mut Task), &str); 7] = [
            (
                |task| task.name = "New name".into(),
                "Name:      New name (was: Check CI)",
            ),
            (
                |task| {
                    task.rule = Rule::Every {
                        n: 1,
                        unit: Unit::Hours,
                    }
                },
                "When:      Every hour (was: Every 10 minutes)",
            ),
            (
                |task| task.mode = TaskMode::FullAuto,
                "Mode:      full-auto (was: auto-edit)",
            ),
            (
                |task| task.model = Some("custom-model".into()),
                "Model:     custom-model (pinned) (was: the conversation's model at the time of each run)",
            ),
            (
                |task| task.run_limit_secs = 60 * 60,
                "Limits:    60 min a run; paused after 3 failed runs in a row (was: 30 min a run; paused after 3 failed runs in a row)",
            ),
            (
                |task| task.failure_limit = 5,
                "Limits:    30 min a run; paused after 5 failed runs in a row (was: 30 min a run; paused after 3 failed runs in a row)",
            ),
            (
                |task| task.prompt = "Do something else".into(),
                "Each run is given (changed):\n  Do something else",
            ),
        ];
        let mut full_auto = before.clone();
        full_auto.mode = TaskMode::FullAuto;
        assert!(card_text(Some(&full_auto), &before, now, &Utc).contains(
            "Mode:      auto-edit. It edits files in this project. Its shell commands have no network. (was: full-auto)\n"
        ));
        let mut together = before.clone();
        for (change, expected) in changes {
            let mut after = before.clone();
            change(&mut after);
            let card = card_text(Some(&before), &after, now, &Utc);
            assert!(card.starts_with("Change recurring task s1\n"));
            assert!(card.contains(expected), "{card}");
            change(&mut together);
        }
        together.state = TaskState::Paused {
            by: PausedBy::Person,
        };
        let card = card_text(Some(&before), &together, now, &Utc);
        for (_, expected) in &changes[..4] {
            assert!(card.contains(expected), "{card}");
        }
        assert!(card.contains("Next runs: none while the task is paused"));
        assert!(card.contains("Limits:    60 min a run; paused after 5 failed runs in a row (was: 30 min a run; paused after 3 failed runs in a row)"));
        assert!(card.contains(changes[6].1));
    }

    #[test]
    fn recurring_card_update_keeps_the_saved_timetable() {
        let store = ScheduleStore::restore(None, None);
        let start = Utc
            .with_ymd_and_hms(2026, 12, 4, 10, 0, 0)
            .unwrap()
            .timestamp_millis();
        let now = clock(&store, start);
        let rule = Rule::Every {
            n: 2,
            unit: Unit::Hours,
        };
        let before = create(&store, rule.clone());
        let updated_at = start + 100 * MINUTE;
        now.store(updated_at, Ordering::SeqCst);
        let mut input = draft(rule);
        input.name = "Check builds".into();
        let after = store
            .normalize(Some(&before.id), input.clone(), &Utc)
            .unwrap();
        assert!(card_text(Some(&before), &after, updated_at, &Utc).contains(
            "Next runs: Fri 2026-12-04 12:00 · Fri 2026-12-04 14:00 · Fri 2026-12-04 16:00"
        ));
        input.rule = Rule::Every {
            n: 1,
            unit: Unit::Hours,
        };
        let after = store.normalize(Some(&before.id), input, &Utc).unwrap();
        assert!(card_text(Some(&before), &after, updated_at, &Utc).contains(
            "Next runs: Fri 2026-12-04 12:40 · Fri 2026-12-04 13:40 · Fri 2026-12-04 14:40"
        ));
    }

    #[test]
    fn recurring_card_update_cannot_commit_a_timetable_after_failure_pause() {
        let store = ScheduleStore::restore(None, None);
        clock(&store, 0);
        let mut input = draft(interval());
        input.failure_limit = Some(1);
        let task = store
            .commit(store.normalize(None, input.clone(), &Utc).unwrap())
            .unwrap();
        let run = store.run_now(&task.id, &Utc).unwrap();
        input.rule = Rule::Every {
            n: 1,
            unit: Unit::Hours,
        };
        let proposal = store.normalize(Some(&task.id), input, &Utc).unwrap();
        assert!(proposal.next_due_at_ms.is_some());
        store
            .settle(&run.run_id, end(Outcome::Failed, 0), &Utc)
            .unwrap();
        assert!(matches!(
            store.commit(proposal),
            Err(ScheduleError::Stale { .. })
        ));
        let paused = store.task_for_update(&task.id).unwrap();
        assert_eq!(
            paused.state,
            TaskState::Paused {
                by: PausedBy::Failures
            }
        );
        assert_eq!(paused.next_due_at_ms, None);
        assert_eq!(paused.rule, task.rule);
    }

    #[test]
    fn recurring_card_uses_local_times_across_the_spring_gap() {
        let zone = ChangingZone { forward: true };
        let now = local(7, 0, 0).and_utc().timestamp_millis();
        let store = ScheduleStore::restore(None, None);
        clock(&store, now);
        let input = draft(Rule::At {
            hour: 2,
            minute: 30,
            days: Days::Every,
        });
        let task = store.normalize(None, input, &zone).unwrap();
        let expected = [
            local(7, 2, 30).and_utc().timestamp_millis(),
            local(8, 2, 0).and_utc().timestamp_millis(),
            local(9, 1, 30).and_utc().timestamp_millis(),
        ]
        .map(|ms| {
            zone.timestamp_millis_opt(ms)
                .unwrap()
                .format("%a %Y-%m-%d %H:%M")
                .to_string()
        });
        assert!(
            card_text(None, &task, now, &zone)
                .contains(&format!("Next runs: {}", expected.join(" · ")))
        );
    }

    #[test]
    fn newer_schedules_snapshot_is_displayed_but_never_written() {
        let session = tempfile::NamedTempFile::new().unwrap();
        let home = tempfile::tempdir().unwrap();
        let task_dir = home.path().join("schedules");
        let task = create(&ScheduleStore::restore(None, None), interval());
        let mut snapshot = SchedulesRecord {
            pending_deliveries: Vec::new(),
            ignorable: true,
            version: 2,
            next_id: 2,
            tasks: vec![task.clone()],
        };
        snapshot.tasks[0].in_flight = Some(InFlight {
            run_id: "s1-0".into(),
            due_at_ms: 0,
            started_at_ms: 0,
            makes_up: false,
            previous_started_at_ms: None,
            ..Default::default()
        });
        SessionWriter::write_schedules_snapshot(session.path(), &snapshot).unwrap();
        let before = std::fs::read(session.path()).unwrap();
        let restored = ScheduleStore::restore(Some(session.path()), Some(task_dir.clone()));
        assert!(restored.view().read_only);
        assert_eq!(restored.list()[0].name, "Check CI");
        assert!(matches!(
            restored.normalize(None, draft(interval()), &Utc),
            Err(ScheduleError::ReadOnly)
        ));
        assert!(matches!(
            restored.commit(task.clone()),
            Err(ScheduleError::ReadOnly)
        ));
        assert!(matches!(
            restored.pause("s1", PausedBy::Person),
            Err(ScheduleError::ReadOnly)
        ));
        assert!(matches!(
            restored.resume("s1", &Utc),
            Err(ScheduleError::ReadOnly)
        ));
        assert!(matches!(
            restored.delete("s1"),
            Err(ScheduleError::ReadOnly)
        ));
        assert!(matches!(
            restored.run_now("s1", &Utc),
            Err(ScheduleError::ReadOnly)
        ));
        let run = DueRun {
            task,
            run_id: "s1-0".into(),
            due_at_ms: 0,
            makes_up: false,
        };
        assert_eq!(
            restored.skip(&run, "capacity", &Utc),
            Err(ScheduleError::ReadOnly)
        );
        assert!(matches!(
            restored.settle("s1-0", end(Outcome::Report, 0), &Utc),
            Err(ScheduleError::ReadOnly)
        ));
        assert_eq!(
            restored.write_notes("s1", "test"),
            Err(ScheduleError::ReadOnly)
        );
        assert!(restored.take_due(&Utc).is_empty());
        assert!(restored.settle_interrupted_on_restore(&Utc).is_empty());
        assert_eq!(std::fs::read(session.path()).unwrap(), before);
        assert!(!task_dir.exists());
    }

    #[test]
    fn interval_must_be_positive_at_least_five_minutes_and_at_most_365_days() {
        let store = ScheduleStore::restore(None, None);
        for (n, unit) in [
            (0, Unit::Hours),
            (4, Unit::Minutes),
            (366, Unit::Days),
            (u32::MAX, Unit::Days),
        ] {
            let rule = Rule::Every { n, unit };
            assert!(matches!(
                store.normalize(None, draft(rule.clone()), &Utc),
                Err(ScheduleError::InvalidRule(_))
            ));
            assert!(next_times(&rule, 0, 1, &Utc).is_empty());
        }
        assert_eq!(
            next_times(
                &Rule::Every {
                    n: 365,
                    unit: Unit::Days
                },
                0,
                1,
                &Utc
            ),
            [31_536_000_000]
        );
        assert_eq!(
            next_times(
                &Rule::Every {
                    n: 5,
                    unit: Unit::Minutes
                },
                0,
                2,
                &Utc
            ),
            [300_000, 600_000]
        );
        assert!(next_times(&interval(), i64::MAX, 1, &Utc).is_empty());
    }

    #[test]
    fn interval_due_times_are_anchored_to_real_starts() {
        let store = ScheduleStore::restore(None, None);
        let now = clock(&store, 0);
        assert_eq!(create(&store, interval()).next_due_at_ms, Some(10 * MINUTE));
        now.store(12 * MINUTE, Ordering::SeqCst);
        let run = store.take_due(&Utc).pop().unwrap();
        assert_eq!(store.view().tasks[0].next_due_at_ms, Some(22 * MINUTE));
        now.store(47 * MINUTE, Ordering::SeqCst);
        let settled = store
            .settle(&run.run_id, end(Outcome::Nothing, 47 * MINUTE), &Utc)
            .unwrap();
        assert_eq!(settled.next_due_at_ms, Some(52 * MINUTE));
    }

    fn local(day: u32, hour: u32, minute: u32) -> NaiveDateTime {
        NaiveDate::from_ymd_opt(2026, 3, day)
            .unwrap()
            .and_hms_opt(hour, minute, 0)
            .unwrap()
    }

    #[test]
    fn at_timetables_validate_days_and_skip_disallowed_days() {
        use chrono::Weekday::*;
        let zone = FixedOffset::east_opt(8 * 3600).unwrap();
        let time = |day, hour, minute| {
            zone.from_local_datetime(&local(day, hour, minute))
                .unwrap()
                .timestamp_millis()
        };
        let weekdays = Rule::At {
            hour: 9,
            minute: 0,
            days: Days::Weekdays,
        };
        assert_eq!(
            next_times(&weekdays, time(6, 9, 0), 2, &zone),
            [time(9, 9, 0), time(10, 9, 0)]
        );
        let named = Rule::At {
            hour: 18,
            minute: 30,
            days: Days::Named(vec![Mon, Wed, Fri]),
        };
        assert_eq!(
            next_times(&named, time(5, 0, 0), 3, &zone),
            [time(6, 18, 30), time(9, 18, 30), time(11, 18, 30)]
        );
        for (hour, minute, days) in [
            (24, 0, Days::Every),
            (0, 60, Days::Every),
            (0, 0, Days::Named(vec![])),
            (0, 0, Days::Named(vec![Fri, Fri])),
        ] {
            let rule = Rule::At { hour, minute, days };
            assert!(matches!(
                ScheduleStore::restore(None, None).normalize(None, draft(rule.clone()), &zone),
                Err(ScheduleError::InvalidRule(_))
            ));
            assert!(next_times(&rule, 0, 1, &zone).is_empty());
        }
        assert_eq!(
            describe_rule(&Rule::Every {
                n: 30,
                unit: Unit::Minutes
            }),
            "every 30 minutes"
        );
        assert_eq!(
            describe_rule(&Rule::At {
                hour: 9,
                minute: 0,
                days: Days::Every
            }),
            "every day at 09:00"
        );
        assert_eq!(describe_rule(&weekdays), "weekdays at 09:00");
        assert_eq!(describe_rule(&named), "Mon, Wed, Fri at 18:30");
    }

    // One test transition at 02:00 UTC on March 8, with a one-hour change.
    #[derive(Clone)]
    struct ChangingZone {
        forward: bool,
    }

    impl TimeZone for ChangingZone {
        type Offset = FixedOffset;

        fn from_offset(offset: &FixedOffset) -> Self {
            Self {
                forward: offset.local_minus_utc() > 0,
            }
        }

        fn offset_from_local_date(&self, date: &NaiveDate) -> LocalResult<FixedOffset> {
            self.offset_from_local_datetime(&date.and_hms_opt(0, 0, 0).unwrap())
        }

        fn offset_from_local_datetime(&self, date: &NaiveDateTime) -> LocalResult<FixedOffset> {
            let before = self.offset_from_utc_datetime(&local(7, 0, 0));
            let after = self.offset_from_utc_datetime(&local(9, 0, 0));
            let before_matches = self.offset_from_utc_datetime(
                &(*date - chrono::Duration::seconds(i64::from(before.local_minus_utc()))),
            ) == before;
            let after_matches = self.offset_from_utc_datetime(
                &(*date - chrono::Duration::seconds(i64::from(after.local_minus_utc()))),
            ) == after;
            match (before_matches, after_matches) {
                (true, true) => LocalResult::Ambiguous(before, after),
                (true, false) => LocalResult::Single(before),
                (false, true) => LocalResult::Single(after),
                (false, false) => LocalResult::None,
            }
        }

        fn offset_from_utc_date(&self, date: &NaiveDate) -> FixedOffset {
            self.offset_from_utc_datetime(&date.and_hms_opt(0, 0, 0).unwrap())
        }

        fn offset_from_utc_datetime(&self, date: &NaiveDateTime) -> FixedOffset {
            let offset = match (self.forward, *date < local(8, 2, 0)) {
                (true, false) => 3600,
                (false, false) => -3600,
                _ => 0,
            };
            FixedOffset::east_opt(offset).unwrap()
        }
    }

    #[test]
    fn at_time_in_a_spring_gap_moves_to_the_first_real_minute() {
        let rule = Rule::At {
            hour: 2,
            minute: 30,
            days: Days::Every,
        };
        let zone = ChangingZone { forward: true };
        let utc_ms = |day, hour, minute| local(day, hour, minute).and_utc().timestamp_millis();
        assert_eq!(
            next_times(&rule, utc_ms(8, 0, 0), 2, &zone),
            [utc_ms(8, 2, 0), utc_ms(9, 1, 30)]
        );
    }

    #[test]
    fn at_time_in_a_fall_fold_runs_once_at_the_earlier_instant() {
        let rule = Rule::At {
            hour: 1,
            minute: 30,
            days: Days::Every,
        };
        let zone = ChangingZone { forward: false };
        let utc_ms = |day, hour, minute| local(day, hour, minute).and_utc().timestamp_millis();
        assert_eq!(
            next_times(&rule, utc_ms(8, 0, 0), 2, &zone),
            [utc_ms(8, 1, 30), utc_ms(9, 2, 30)]
        );
        assert_eq!(
            next_times(&rule, utc_ms(8, 2, 0), 1, &zone),
            [utc_ms(9, 2, 30)]
        );
    }

    #[test]
    fn normalize_and_commit_allocate_ids_only_after_confirmation() {
        let store = ScheduleStore::restore(None, None);
        let now = clock(&store, 0);
        let mut view = store.subscribe();
        let first = store.normalize(None, draft(interval()), &Utc).unwrap();
        let duplicate = store.normalize(None, draft(interval()), &Utc).unwrap();
        assert_eq!(first, duplicate);
        assert_eq!(
            (
                first.id.as_str(),
                first.revision,
                first.run_limit_secs,
                first.failure_limit
            ),
            ("s1", 1, 1800, 3)
        );
        assert!(store.list().is_empty());
        assert!(!view.has_changed().unwrap());
        store.commit(first).unwrap();
        assert_eq!(view.borrow_and_update().tasks[0].id, "s1");
        assert!(matches!(
            store.commit(duplicate),
            Err(ScheduleError::Stale { .. })
        ));
        now.store(MINUTE, Ordering::SeqCst);
        let mut edit = draft(interval());
        edit.name = "Read CI".into();
        let preview = store.normalize(Some("s1"), edit, &Utc).unwrap();
        assert_eq!(
            (preview.revision, preview.next_due_at_ms),
            (2, Some(10 * MINUTE))
        );
        store.pause("s1", PausedBy::Person).unwrap();
        assert!(matches!(
            store.commit(preview),
            Err(ScheduleError::Stale { .. })
        ));
        store.resume("s1", &Utc).unwrap();
        let changed = store
            .normalize(
                Some("s1"),
                draft(Rule::Every {
                    n: 5,
                    unit: Unit::Minutes,
                }),
                &Utc,
            )
            .unwrap();
        assert_eq!(changed.next_due_at_ms, Some(6 * MINUTE));
    }

    #[test]
    fn drafts_validate_text_limits_and_deleted_tasks_do_not_count() {
        let store = ScheduleStore::restore(None, None);
        for (name, prompt, error) in [
            (" ".into(), "do it".into(), ScheduleError::EmptyName),
            ("name".into(), "\t".into(), ScheduleError::EmptyPrompt),
            ("猫".repeat(81), "do it".into(), ScheduleError::NameTooLong),
            (
                "name".into(),
                "猫".repeat(4001),
                ScheduleError::PromptTooLong,
            ),
        ] {
            let request = TaskDraft {
                name,
                prompt,
                ..draft(interval())
            };
            assert_eq!(store.normalize(None, request, &Utc), Err(error));
        }
        for id in 1..=10 {
            assert_eq!(create(&store, interval()).id, format!("s{id}"));
        }
        assert_eq!(
            store.normalize(None, draft(interval()), &Utc),
            Err(ScheduleError::TooMany)
        );
        store.delete("s2").unwrap();
        assert_eq!(
            store.normalize(Some("s2"), draft(interval()), &Utc),
            Err(ScheduleError::Deleted("s2".into()))
        );
        assert_eq!(create(&store, interval()).id, "s11");
    }

    #[test]
    fn pause_resume_and_delete_preserve_history_and_sort_the_view() {
        let session = tempfile::NamedTempFile::new().unwrap();
        let store = ScheduleStore::restore(Some(session.path()), None);
        let now = clock(&store, 0);
        create(&store, interval());
        create(
            &store,
            Rule::Every {
                n: 5,
                unit: Unit::Minutes,
            },
        );
        create(&store, interval());
        store.pause("s1", PausedBy::Person).unwrap();
        assert_eq!(
            store
                .list()
                .into_iter()
                .map(|task| task.id)
                .collect::<Vec<_>>(),
            ["s2", "s3", "s1"]
        );
        assert_eq!(store.view().tasks[2].next_due_at_ms, None);
        now.store(12 * MINUTE, Ordering::SeqCst);
        assert_eq!(
            store.resume("s1", &Utc).unwrap().next_due_at_ms,
            Some(22 * MINUTE)
        );
        store.write_notes("s1", "keep me").unwrap();
        store.delete("s1").unwrap();
        assert_eq!(store.list().len(), 2);
        assert_eq!(store.notes("s1").unwrap(), "keep me");
        let saved = SessionWriter::read_schedules_snapshot(session.path())
            .unwrap()
            .unwrap();
        assert_eq!(saved.tasks[0].state, TaskState::Deleted);
        assert_eq!(saved.tasks[0].next_due_at_ms, None);
    }

    #[test]
    fn take_due_claims_one_make_up_and_saves_before_returning() {
        let session = tempfile::NamedTempFile::new().unwrap();
        let store = ScheduleStore::restore(Some(session.path()), None);
        let now = clock(&store, 0);
        create(&store, interval());
        now.store(27 * MINUTE, Ordering::SeqCst);
        let [run] = store.take_due(&Utc).try_into().unwrap();
        assert_eq!(
            (run.run_id.as_str(), run.due_at_ms, run.makes_up),
            ("s1-600000", 10 * MINUTE, true)
        );
        let restored = ScheduleStore::restore(Some(session.path()), None);
        let task = &restored.view().tasks[0];
        assert_eq!(task.in_flight.as_ref().unwrap().run_id, run.run_id);
        assert_eq!(task.last_started_at_ms, Some(27 * MINUTE));
        assert_eq!(task.next_due_at_ms, Some(37 * MINUTE));
        assert!(store.take_due(&Utc).is_empty());
    }

    #[test]
    fn one_unwritable_history_does_not_hold_other_tasks() {
        let dir = tempfile::tempdir().unwrap();
        let store = ScheduleStore::restore(None, Some(dir.path().into()));
        let now = clock(&store, 0);
        create(&store, interval());
        store.run_now("s1", &Utc).unwrap();
        let blocked = dir.path().join("s1");
        std::fs::write(&blocked, "blocks the history directory").unwrap();
        create(&store, interval());

        now.store(10 * MINUTE, Ordering::SeqCst);
        let [run] = store.take_due(&Utc).try_into().unwrap();
        assert_eq!(run.task.id, "s2");
        for _ in 0..2 {
            assert!(store.take_due(&Utc).is_empty());
            let task = store
                .list()
                .into_iter()
                .find(|task| task.id == "s1")
                .unwrap();
            assert_eq!(task.next_due_at_ms, Some(10 * MINUTE));
        }
        std::fs::remove_file(blocked).unwrap();
        assert!(store.take_due(&Utc).is_empty());
        assert_eq!(store.runs("s1", 10).unwrap().len(), 1);
    }

    #[test]
    fn manual_run_refuses_a_task_already_in_flight() {
        let store = ScheduleStore::restore(None, None);
        clock(&store, 0);
        create(&store, interval());
        store.run_now("s1", &Utc).unwrap();
        assert_eq!(
            store.run_now("s1", &Utc),
            Err(ScheduleError::AlreadyRunning("s1".into()))
        );
    }

    #[test]
    fn changing_zones_recomputes_only_future_at_rules() {
        let store = ScheduleStore::restore(None, None);
        let now = clock(&store, 0);
        for hour in [1, 3] {
            create(
                &store,
                Rule::At {
                    hour,
                    minute: 0,
                    days: Days::Every,
                },
            );
        }
        create(&store, interval());
        now.store(60 * MINUTE, Ordering::SeqCst);
        store
            .recompute_at_rules(&FixedOffset::east_opt(3600).unwrap())
            .unwrap();
        let due = |id| {
            store
                .list()
                .into_iter()
                .find(|task| task.id == id)
                .unwrap()
                .next_due_at_ms
        };
        assert_eq!(due("s1"), Some(60 * MINUTE));
        assert_eq!(due("s2"), Some(120 * MINUTE));
        assert_eq!(due("s3"), Some(10 * MINUTE));
    }

    #[test]
    fn live_view_changes_without_saving_the_snapshot() {
        let session = tempfile::NamedTempFile::new().unwrap();
        let store = ScheduleStore::restore(Some(session.path()), None);
        clock(&store, 0);
        create(&store, interval());
        let before = std::fs::read(session.path()).unwrap();
        let mut updates = store.subscribe();
        let mut run = LiveRun {
            task_id: "s1".into(),
            task_name: "Check changes".into(),
            run_id: "s1-0".into(),
            agent_task_id: "task-scheduled-test".into(),
            thread_id: None,
            started_at_ms: 0,
        };
        store.set_live(run.clone());
        assert!(updates.has_changed().unwrap());
        assert_eq!(updates.borrow_and_update().live, [run.clone()]);
        run.thread_id = Some("child".into());
        store.set_live(run.clone());
        assert!(updates.has_changed().unwrap());
        assert_eq!(updates.borrow_and_update().live, [run.clone()]);
        store.clear_live(&run.run_id);
        assert!(updates.has_changed().unwrap());
        assert!(updates.borrow_and_update().live.is_empty());
        assert_eq!(std::fs::read(session.path()).unwrap(), before);
    }

    #[test]
    fn take_due_coalesces_five_overlaps_without_changing_the_start() {
        let store = ScheduleStore::restore(None, None);
        let now = clock(&store, 0);
        create(&store, interval());
        now.store(10 * MINUTE, Ordering::SeqCst);
        assert!(!store.take_due(&Utc)[0].makes_up);
        now.store(65 * MINUTE, Ordering::SeqCst);
        assert!(store.take_due(&Utc).is_empty());
        assert!(store.take_due(&Utc).is_empty());
        let records = store.runs("s1", 5).unwrap();
        assert_eq!(
            records.iter().map(|row| row.due_at_ms).collect::<Vec<_>>(),
            [20 * MINUTE]
        );
        assert!(records.iter().all(|row| row.outcome == Outcome::Skipped
            && row.reason.as_deref()
                == Some("the previous run was still under way (and 4 later occurrences)")));
        let task = &store.view().tasks[0];
        assert_eq!(task.last_started_at_ms, Some(10 * MINUTE));
        assert_eq!(task.next_due_at_ms, Some(70 * MINUTE));
    }

    #[test]
    fn run_now_works_while_paused_and_only_moves_an_active_interval() {
        let store = ScheduleStore::restore(None, None);
        let now = clock(&store, 0);
        create(&store, interval());
        let at = create(
            &store,
            Rule::At {
                hour: 9,
                minute: 0,
                days: Days::Every,
            },
        );
        now.store(3 * MINUTE, Ordering::SeqCst);
        let run = store.run_now("s1", &Utc).unwrap();
        assert_eq!((run.due_at_ms, run.makes_up), (3 * MINUTE, false));
        assert_eq!(store.view().tasks[0].next_due_at_ms, Some(13 * MINUTE));
        assert!(store.run_now("s1", &Utc).is_err());
        store
            .settle(&run.run_id, end(Outcome::Nothing, 3 * MINUTE), &Utc)
            .unwrap();
        store.pause("s1", PausedBy::Person).unwrap();
        let second = store.run_now("s1", &Utc).unwrap();
        assert_ne!(second.run_id, run.run_id);
        assert_eq!(second.task.next_due_at_ms, None);
        assert_eq!(
            store.run_now("s2", &Utc).unwrap().task.next_due_at_ms,
            at.next_due_at_ms
        );
    }

    #[test]
    fn capacity_skip_restores_the_previous_start_and_consumes_the_occurrence() {
        let store = ScheduleStore::restore(None, None);
        let now = clock(&store, 0);
        create(&store, interval());
        now.store(10 * MINUTE, Ordering::SeqCst);
        let run = store.take_due(&Utc).pop().unwrap();
        store.skip(&run, "capacity", &Utc).unwrap();
        assert_eq!(store.view().tasks[0].last_started_at_ms, None);
        now.store(20 * MINUTE, Ordering::SeqCst);
        let run = store.take_due(&Utc).pop().unwrap();
        store
            .settle(&run.run_id, end(Outcome::Report, 20 * MINUTE), &Utc)
            .unwrap();
        now.store(33 * MINUTE, Ordering::SeqCst);
        let failed_admission = store.take_due(&Utc).pop().unwrap();
        store.skip(&failed_admission, "capacity", &Utc).unwrap();
        assert!(store.take_due(&Utc).is_empty());
        let task = &store.view().tasks[0];
        assert_eq!(task.last_started_at_ms, Some(20 * MINUTE));
        assert_eq!(task.next_due_at_ms, Some(40 * MINUTE));
        assert_eq!(task.last_outcome, Some(Outcome::Skipped));
        let history = store.runs("s1", 1).unwrap();
        assert_eq!(history[0].reason.as_deref(), Some("capacity"));
        assert_eq!(history[0].run_session, None);
    }

    #[test]
    fn settle_counts_outcomes_once_and_resume_restarts_a_failure_pause() {
        let store = ScheduleStore::restore(None, None);
        clock(&store, 0);
        create(&store, interval());
        for (outcome, streak) in [
            (Outcome::Failed, 1),
            (Outcome::Interrupted, 1),
            (Outcome::Skipped, 1),
            (Outcome::Nothing, 0),
            (Outcome::Failed, 1),
            (Outcome::Report, 0),
            (Outcome::Failed, 1),
            (Outcome::Failed, 2),
            (Outcome::Failed, 3),
        ] {
            let run = store.run_now("s1", &Utc).unwrap();
            let finished = store.settle(&run.run_id, end(outcome, 500), &Utc).unwrap();
            assert_eq!(finished.failures_in_a_row, streak);
            assert_eq!(finished.last_outcome, Some(outcome));
            assert!(matches!(
                store.settle(&run.run_id, end(Outcome::Failed, 1000), &Utc),
                Err(ScheduleError::NotFound(_))
            ));
        }
        let history = store.runs("s1", 20).unwrap();
        assert_eq!(history.len(), 9);
        assert_eq!(
            (
                history[0].duration_ms,
                history[0].tokens,
                history[0].cost,
                history[0].run_session.as_deref()
            ),
            (500, 12, 0.25, Some("child"))
        );
        let task = &store.view().tasks[0];
        assert_eq!(
            task.state,
            TaskState::Paused {
                by: PausedBy::Failures
            }
        );
        assert_eq!(task.next_due_at_ms, None);
        assert_eq!(store.resume("s1", &Utc).unwrap().failures_in_a_row, 0);
    }

    #[test]
    fn a_manually_paused_task_that_reaches_its_failure_limit_resets_on_resume() {
        let store = ScheduleStore::restore(None, None);
        clock(&store, 0);
        let draft = TaskDraft {
            failure_limit: Some(1),
            ..draft(interval())
        };
        store
            .commit(store.normalize(None, draft, &Utc).unwrap())
            .unwrap();
        store.pause("s1", PausedBy::Person).unwrap();
        let run = store.run_now("s1", &Utc).unwrap();
        let task = store
            .settle(&run.run_id, end(Outcome::Failed, 0), &Utc)
            .unwrap();
        assert_eq!(
            task.state,
            TaskState::Paused {
                by: PausedBy::Failures
            }
        );
        assert_eq!(store.resume("s1", &Utc).unwrap().failures_in_a_row, 0);
    }

    #[test]
    fn a_recovered_overlap_skip_cannot_launch_the_same_occurrence() {
        let session = tempfile::NamedTempFile::new().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let store = ScheduleStore::restore(Some(session.path()), Some(dir.path().into()));
        let now = clock(&store, 0);
        create(&store, interval());
        now.store(10 * MINUTE, Ordering::SeqCst);
        assert_eq!(store.take_due(&Utc).len(), 1);
        let before_skip = std::fs::read(session.path()).unwrap();
        now.store(65 * MINUTE, Ordering::SeqCst);
        assert!(store.take_due(&Utc).is_empty());
        // Simulate losing the snapshot after the overlap record reached disk.
        std::fs::write(session.path(), before_skip).unwrap();
        let restored = ScheduleStore::restore(Some(session.path()), Some(dir.path().into()));
        clock(&restored, 65 * MINUTE);
        assert_eq!(
            restored.settle_interrupted_on_restore(&Utc)[0].outcome,
            Outcome::Interrupted
        );
        assert!(restored.take_due(&Utc).is_empty());
        assert_eq!(restored.view().tasks[0].next_due_at_ms, Some(70 * MINUTE));
        assert_eq!(restored.runs("s1", 10).unwrap().len(), 2);
    }

    #[test]
    fn restore_settles_interrupted_runs_once_and_preserves_a_durable_end() {
        let session = tempfile::NamedTempFile::new().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let store = ScheduleStore::restore(Some(session.path()), Some(dir.path().into()));
        let now = clock(&store, 0);
        create(&store, interval());
        create(&store, interval());
        now.store(10 * MINUTE, Ordering::SeqCst);
        let runs = store.take_due(&Utc);
        let before_end = std::fs::read(session.path()).unwrap();
        store
            .settle(&runs[0].run_id, end(Outcome::Failed, 11 * MINUTE), &Utc)
            .unwrap();
        // The run file reached disk but the settlement snapshot did not.
        std::fs::write(session.path(), before_end).unwrap();
        let restored = ScheduleStore::restore(Some(session.path()), Some(dir.path().into()));
        clock(&restored, 12 * MINUTE);
        let rows = restored.settle_interrupted_on_restore(&Utc);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].outcome, Outcome::Failed);
        assert_eq!(rows[1].outcome, Outcome::Interrupted);
        assert_eq!(rows[1].reason.as_deref(), Some("Orca quit during the run"));
        assert_eq!(restored.runs("s1", 10).unwrap().len(), 1);
        assert_eq!(restored.runs("s2", 10).unwrap().len(), 1);
        assert_eq!(restored.list()[0].failures_in_a_row, 1);
        assert!(restored.settle_interrupted_on_restore(&Utc).is_empty());
        let reopened = ScheduleStore::restore(Some(session.path()), Some(dir.path().into()));
        assert!(reopened.settle_interrupted_on_restore(&Utc).is_empty());
    }

    #[test]
    fn pending_deliveries_freeze_fields_and_only_include_reports_and_failures() {
        let store = ScheduleStore::restore(None, None);
        clock(&store, 0);
        create(&store, interval());
        let zone = FixedOffset::east_opt(8 * 3600).unwrap();
        for outcome in [
            Outcome::Nothing,
            Outcome::Skipped,
            Outcome::Interrupted,
            Outcome::Report,
            Outcome::Failed,
            Outcome::Failed,
            Outcome::Failed,
        ] {
            let run = store.run_now("s1", &Utc).unwrap();
            store
                .settle(
                    &run.run_id,
                    RunEnd {
                        reason: (outcome == Outcome::Failed).then(|| "reason".into()),
                        text: Some("details".into()),
                        ..end(outcome, 0)
                    },
                    &zone,
                )
                .unwrap();
        }
        let renamed = TaskDraft {
            name: "New name".into(),
            ..draft(interval())
        };
        store
            .commit(store.normalize(Some("s1"), renamed, &Utc).unwrap())
            .unwrap();
        let owed = store.deliverable();
        assert_eq!(owed.len(), 4);
        for (index, report) in owed.iter().enumerate() {
            assert_eq!(report.pending.name, "Check CI");
            assert_eq!(report.pending.task_id, "s1");
            assert_eq!(report.pending.due, "1970-01-01 08:00");
            assert_eq!(report.pending.run_session.as_deref(), Some("child"));
            assert_eq!(report.pending.paused_after, (index == 3).then_some(3));
            assert_eq!(report.text, if index == 0 { "details" } else { "reason" });
        }
        assert!(
            store
                .runs("s1", 10)
                .unwrap()
                .iter()
                .filter(|row| row.outcome != Outcome::Report)
                .all(|row| row.text.is_none())
        );
    }

    #[test]
    fn task_five_snapshot_restores_without_delivery_field() {
        let session = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(session.path(), concat!(r#"{"type":"runtime.schedules.snapshot","ignorable":true,"version":1,"next_id":2,"tasks":[]}"#, "\n")).unwrap();
        let snapshot = SessionWriter::read_schedules_snapshot(session.path())
            .unwrap()
            .unwrap();
        assert_eq!(snapshot.next_id, 2);
        assert!(snapshot.pending_deliveries.is_empty());
        let store = ScheduleStore::restore(Some(session.path()), None);
        assert!(!store.view().read_only);
        assert!(store.deliverable().is_empty());
    }

    #[test]
    fn pending_delivery_recovers_from_history_and_acknowledgment_persists() {
        let session = tempfile::NamedTempFile::new().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let restore = || ScheduleStore::restore(Some(session.path()), Some(dir.path().into()));
        let store = restore();
        clock(&store, 0);
        create(&store, interval());
        create(&store, interval());
        let expected = "é".repeat(8192);
        for (task, text, cut) in [
            ("s1", format!("a{expected}"), true),
            ("s2", expected.clone(), false),
        ] {
            let run = store.run_now(task, &Utc).unwrap();
            let mut state = store.state.lock().unwrap();
            let task = state.snapshot.live_task(task).unwrap();
            let record = RunRecord::from_end(
                task,
                task.in_flight.as_ref().unwrap(),
                RunEnd {
                    text: Some(text),
                    ..end(Outcome::Report, 0)
                },
            );
            let expected = if cut {
                format!(
                    "a{}\n\n[Cut here at 16 KiB. The whole report is in the run's conversation.]",
                    "é".repeat(8191)
                )
            } else {
                expected.clone()
            };
            assert_eq!(record.text.as_deref(), Some(expected.as_str()));
            state.files.record_runs(&run.task.id, vec![record]).unwrap();
        }
        drop(store);
        let store = restore();
        assert_eq!(store.settle_interrupted_on_restore(&Utc).len(), 2);
        let owed = store.deliverable();
        assert_eq!(owed.len(), 2);
        assert_eq!(owed[1].text, expected);
        std::fs::remove_file(dir.path().join("s1/runs.jsonl")).unwrap();
        assert_eq!(
            store.deliverable()[0].text,
            "The report could not be read from the task's history. It is in the run's conversation."
        );
        assert_eq!(store.deliverable()[1].text, expected);
        store.delivered(&owed[0].pending.run_id).unwrap();
        assert_eq!(restore().deliverable().len(), 1);
        let mut snapshot = SessionWriter::read_schedules_snapshot(session.path())
            .unwrap()
            .unwrap();
        snapshot.version += 1;
        SessionWriter::write_schedules_snapshot(session.path(), &snapshot).unwrap();
        let store = restore();
        assert!(store.deliverable().is_empty());
        assert_eq!(
            store.delivered(&owed[1].pending.run_id),
            Err(ScheduleError::ReadOnly)
        );
    }
}
