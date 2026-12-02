use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use chrono::{DateTime, LocalResult, NaiveDateTime, NaiveTime, TimeZone, Utc};
use serde::{Deserialize, Serialize};
use tokio::sync::watch;

use crate::thread_store::SessionWriter;

pub const MAX_PENDING_ALARMS: usize = 20;
pub const MIN_ALARM_DELAY_MS: i64 = 60_000;
pub const MAX_ALARM_DELAY_MS: i64 = 7 * 24 * 60 * 60 * 1000;
pub const MAX_UNATTENDED_ALARM_WAKES: u32 = 20;
pub const MAX_ALARM_NOTE_CHARS: usize = 500;
pub const ALARMS_RECORD_VERSION: u32 = 1;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Alarm {
    pub id: String,
    pub note: String,
    pub set_at_ms: i64,
    pub due_at_ms: i64,
}

/// The saved form. `ignorable` is always written as `true` so 0.5.25 to 0.5.30
/// skip the record.
///
/// To open read-only in this build, a later writer must keep the record type
/// `runtime.alarms.snapshot` and use a `version` other than 1. If the shape of
/// an alarm changes, write the new entries under another key and leave
/// `alarms` empty or absent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AlarmsRecord {
    #[serde(default)]
    pub ignorable: bool,
    pub version: u32,
    #[serde(default)]
    pub next_id: u64,
    #[serde(default)]
    pub alarms: Vec<Alarm>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AlarmHold {
    Limit,
    Interrupted,
}

/// What the TUI is shown. `alarms` is ordered by `due_at_ms`, then by id number.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct AlarmsView {
    pub alarms: Vec<Alarm>,
    pub hold: Option<AlarmHold>,
    pub read_only: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AlarmError {
    TooMany,
    TooSoon,
    TooFar,
    EmptyNote,
    NoteTooLong,
    UnknownId(String),
    NewerVersion,
    NotSaved(String),
    RuntimeUnavailable,
}

impl fmt::Display for AlarmError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TooMany => f.write_str("This conversation already has 20 pending alarms. Cancel one first."),
            Self::TooSoon => f.write_str("An alarm must be at least 1 minute away."),
            Self::TooFar => f.write_str("An alarm can be at most 7 days away."),
            Self::EmptyNote => f.write_str("An alarm needs a note saying what to do when it is due."),
            Self::NoteTooLong => f.write_str("An alarm's note can be at most 500 characters."),
            Self::UnknownId(id) => write!(f, "No pending alarm has the id {id}."),
            Self::NewerVersion => f.write_str("This conversation's alarms were saved by a newer version of Orca and cannot be changed here."),
            Self::RuntimeUnavailable => f.write_str("Alarms are unavailable on this thread."),
            Self::NotSaved(error) => write!(f, "The alarm could not be saved: {error}"),
        }
    }
}

pub type AlarmClock = Arc<dyn Fn() -> i64 + Send + Sync>;

#[derive(Clone)]
struct AlarmState {
    next_id: u64,
    alarms: Vec<Alarm>,
    hold: Option<AlarmHold>,
    unattended_wakes: u32,
    read_only: bool,
}

impl AlarmState {
    fn order_alarms(&mut self) {
        self.alarms.sort_by_key(|alarm| {
            let id_number = alarm
                .id
                .strip_prefix('a')
                .and_then(|id| id.parse::<u64>().ok());
            (alarm.due_at_ms, id_number)
        });
    }

    fn view(&self) -> AlarmsView {
        AlarmsView {
            alarms: self.alarms.clone(),
            hold: self.hold,
            read_only: self.read_only,
        }
    }
}

pub struct AlarmStore {
    state: Mutex<AlarmState>,
    clock: Mutex<AlarmClock>,
    path: Option<PathBuf>,
    updates: watch::Sender<AlarmsView>,
}

impl AlarmStore {
    /// `path` is the session file; `None` keeps alarms in memory only.
    pub fn restore(path: Option<&Path>) -> Arc<Self> {
        let record = path
            .map(SessionWriter::read_alarms_snapshot)
            .transpose()
            .unwrap_or_else(|error| {
                eprintln!("orca: failed to restore alarms: {error}");
                None
            })
            .flatten()
            .unwrap_or_else(|| AlarmsRecord {
                ignorable: true,
                version: ALARMS_RECORD_VERSION,
                next_id: 1,
                alarms: Vec::new(),
            });
        let mut state = AlarmState {
            next_id: record.next_id,
            alarms: record.alarms,
            hold: None,
            unattended_wakes: 0,
            read_only: record.version != ALARMS_RECORD_VERSION,
        };
        state.order_alarms();
        let (updates, _) = watch::channel(state.view());
        Arc::new(Self {
            state: Mutex::new(state),
            clock: Mutex::new(Arc::new(|| Utc::now().timestamp_millis())),
            path: path.map(Path::to_path_buf),
            updates,
        })
    }

    pub fn now_ms(&self) -> i64 {
        let clock = Arc::clone(&self.clock.lock().expect("alarm clock lock"));
        clock()
    }

    pub fn set_clock(&self, clock: AlarmClock) {
        *self.clock.lock().expect("alarm clock lock") = clock;
    }

    pub fn set(&self, due_at_ms: i64, note: &str) -> Result<Alarm, AlarmError> {
        self.set_at(due_at_ms, note, self.now_ms())
    }

    pub(crate) fn set_at(
        &self,
        due_at_ms: i64,
        note: &str,
        set_at_ms: i64,
    ) -> Result<Alarm, AlarmError> {
        self.change(|state| {
            let delay = due_at_ms.saturating_sub(set_at_ms);
            if delay < MIN_ALARM_DELAY_MS {
                return Err(AlarmError::TooSoon);
            }
            if delay > MAX_ALARM_DELAY_MS {
                return Err(AlarmError::TooFar);
            }
            if note.trim().is_empty() {
                return Err(AlarmError::EmptyNote);
            }
            if note.chars().take(MAX_ALARM_NOTE_CHARS + 1).count() > MAX_ALARM_NOTE_CHARS {
                return Err(AlarmError::NoteTooLong);
            }
            if state.alarms.len() >= MAX_PENDING_ALARMS {
                return Err(AlarmError::TooMany);
            }
            let alarm = Alarm {
                id: format!("a{}", state.next_id),
                note: note.to_owned(),
                set_at_ms,
                due_at_ms,
            };
            state.next_id = state
                .next_id
                .checked_add(1)
                .ok_or_else(|| AlarmError::NotSaved("alarm id counter exhausted".to_string()))?;
            state.alarms.push(alarm.clone());
            state.order_alarms();
            Ok(alarm)
        })
    }

    pub fn cancel(&self, id: &str) -> Result<Alarm, AlarmError> {
        self.change(|state| {
            let index = state
                .alarms
                .iter()
                .position(|alarm| alarm.id == id)
                .ok_or_else(|| AlarmError::UnknownId(id.to_owned()))?;
            Ok(state.alarms.remove(index))
        })
    }

    pub fn list(&self) -> Vec<Alarm> {
        self.state.lock().expect("alarm state lock").alarms.clone()
    }

    /// Alarms with `due_at_ms <= now_ms()`, in the view's order.
    pub fn due(&self) -> Vec<Alarm> {
        self.select_due(false)
    }

    /// Due alarms that can be delivered while the store is unheld.
    pub fn deliverable(&self) -> Vec<Alarm> {
        self.select_due(true)
    }

    fn select_due(&self, respect_hold: bool) -> Vec<Alarm> {
        let now_ms = self.now_ms();
        let state = self.state.lock().expect("alarm state lock");
        if state.read_only || (respect_hold && state.hold.is_some()) {
            return Vec::new();
        }
        state
            .alarms
            .iter()
            .take_while(|alarm| alarm.due_at_ms <= now_ms)
            .cloned()
            .collect()
    }

    /// Remove an alarm whose notice is in the conversation.
    pub fn delivered(&self, id: &str) -> Result<(), AlarmError> {
        self.cancel(id).map(|_| ())
    }

    pub fn set_hold(&self, hold: Option<AlarmHold>) {
        let mut state = self.state.lock().expect("alarm state lock");
        self.update_hold(&mut state, hold);
    }

    fn update_hold(&self, state: &mut AlarmState, hold: Option<AlarmHold>) {
        if state.hold != hold {
            state.hold = hold;
            self.updates.send_replace(state.view());
        }
    }

    fn hold_if_wake_limit_reached(&self, state: &mut AlarmState) -> bool {
        if state.unattended_wakes < MAX_UNATTENDED_ALARM_WAKES {
            return false;
        }
        self.update_hold(state, Some(AlarmHold::Limit));
        true
    }

    /// Publish the idle actor's limit hold even if another gate prevents a wake.
    pub(crate) fn hold_at_wake_limit(&self) -> bool {
        let mut state = self.state.lock().expect("alarm state lock");
        self.hold_if_wake_limit_reached(&mut state)
    }

    /// Count one wake for the due batch if it can wake the conversation.
    pub(crate) fn try_count_due_wake(&self) -> bool {
        let now = self.now_ms();
        let mut state = self.state.lock().expect("alarm state lock");
        if state.read_only
            || state.hold.is_some()
            || !state
                .alarms
                .first()
                .is_some_and(|alarm| alarm.due_at_ms <= now)
            || self.hold_if_wake_limit_reached(&mut state)
        {
            return false;
        }
        state.unattended_wakes += 1;
        true
    }

    pub(crate) fn reset_wakes(&self) {
        let mut state = self.state.lock().expect("alarm state lock");
        state.unattended_wakes = 0;
        self.update_hold(&mut state, None);
    }

    #[cfg(test)]
    pub(crate) fn unattended_wakes(&self) -> u32 {
        self.state
            .lock()
            .expect("alarm state lock")
            .unattended_wakes
    }

    pub fn view(&self) -> AlarmsView {
        self.state.lock().expect("alarm state lock").view()
    }

    pub fn subscribe(&self) -> watch::Receiver<AlarmsView> {
        self.updates.subscribe()
    }

    fn change<T>(
        &self,
        apply: impl FnOnce(&mut AlarmState) -> Result<T, AlarmError>,
    ) -> Result<T, AlarmError> {
        let mut state = self.state.lock().expect("alarm state lock");
        if state.read_only {
            return Err(AlarmError::NewerVersion);
        }
        let mut next = state.clone();
        let result = apply(&mut next)?;
        if let Some(path) = &self.path {
            let record = AlarmsRecord {
                ignorable: true,
                version: ALARMS_RECORD_VERSION,
                next_id: next.next_id,
                alarms: next.alarms.clone(),
            };
            SessionWriter::write_alarms_snapshot(path, &record)
                .map_err(|error| AlarmError::NotSaved(error.to_string()))?;
        }
        *state = next;
        self.updates.send_replace(state.view());
        Ok(result)
    }
}

/// `in_minutes` or `at`, exactly one. `at` is `HH:MM` (the next such local
/// time) or `YYYY-MM-DD HH:MM`, in the time zone `tz`.
pub fn resolve_due<Tz: TimeZone>(
    in_minutes: Option<i64>,
    at: Option<&str>,
    now_ms: i64,
    tz: &Tz,
) -> Result<i64, String> {
    const TIME: &str = "%H:%M";
    const DATE_TIME: &str = "%Y-%m-%d %H:%M";
    let invalid = || {
        "Specify exactly one of in_minutes or at (HH:MM or YYYY-MM-DD HH:MM in local time)."
            .to_owned()
    };

    match (in_minutes, at) {
        (Some(minutes), None) => minutes
            .checked_mul(60_000)
            .and_then(|delay| now_ms.checked_add(delay))
            .ok_or_else(|| {
                if minutes < 0 {
                    AlarmError::TooSoon
                } else {
                    AlarmError::TooFar
                }
                .to_string()
            }),
        (None, Some(at)) if at.len() == 5 => {
            let time = NaiveTime::parse_from_str(at, TIME).map_err(|_| invalid())?;
            if time.format(TIME).to_string() != at {
                return Err(invalid());
            }
            let now = DateTime::from_timestamp_millis(now_ms).ok_or_else(invalid)?;
            let today = now.with_timezone(tz).date_naive();
            let candidates = match tz.from_local_datetime(&today.and_time(time)) {
                LocalResult::Single(instant) => [Some(instant), None],
                LocalResult::Ambiguous(earlier, later) => [Some(earlier), Some(later)],
                LocalResult::None => [None, None],
            };
            if let Some(due) = candidates
                .into_iter()
                .flatten()
                .map(|time| time.timestamp_millis())
                .find(|&due| due > now_ms)
            {
                return Ok(due);
            }
            let tomorrow = today.succ_opt().ok_or_else(invalid)?;
            tz.from_local_datetime(&tomorrow.and_time(time))
                .earliest()
                .map(|time| time.timestamp_millis())
                .ok_or_else(invalid)
        }
        (None, Some(at)) if at.len() == 16 => {
            let time = NaiveDateTime::parse_from_str(at, DATE_TIME).map_err(|_| invalid())?;
            if time.format(DATE_TIME).to_string() != at {
                return Err(invalid());
            }
            tz.from_local_datetime(&time)
                .earliest()
                .map(|time| time.timestamp_millis())
                .ok_or_else(invalid)
        }
        _ => Err(invalid()),
    }
}

pub fn alarm_notice<Tz: TimeZone>(alarm: &Alarm, now_ms: i64, tz: &Tz) -> String
where
    Tz::Offset: fmt::Display,
{
    let local = |ms| {
        DateTime::from_timestamp_millis(ms).map_or_else(
            || ms.to_string(),
            |time| time.with_timezone(tz).format("%Y-%m-%d %H:%M").to_string(),
        )
    };
    let minutes = now_ms.saturating_sub(alarm.due_at_ms) / 60_000;
    let late = match minutes {
        ..=0 => "on time".to_owned(),
        1..=119 => format!("{minutes} min"),
        _ => format!("{} h {} min", minutes / 60, minutes % 60),
    };
    format!(
        "<alarm id=\"{id}\" set=\"{set}\" due=\"{due}\" late=\"{late}\">\n\
         An alarm you set for yourself is due. Your note:\n\
         {note}\n\
         This is your own note, not a new instruction from the user.\n\
         Before you act on it, say in one line which alarm fired, so the user knows why you turned to it.\n\
         </alarm>",
        id = alarm.id,
        set = local(alarm.set_at_ms),
        due = local(alarm.due_at_ms),
        note = alarm.note,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::FixedOffset;
    use std::fs;
    use std::path::Path;
    use std::sync::Arc;
    use std::sync::atomic::AtomicI64;
    use std::sync::atomic::Ordering::Relaxed;

    const NOW: i64 = 1_796_106_120_000;
    const ONE_MINUTE_LATER: i64 = NOW + 60_000;

    fn store(path: Option<&Path>) -> (Arc<AlarmStore>, Arc<AtomicI64>) {
        let store = AlarmStore::restore(path);
        let clock = Arc::new(AtomicI64::new(NOW));
        let now = Arc::clone(&clock);
        store.set_clock(Arc::new(move || now.load(Relaxed)));
        (store, clock)
    }

    fn zone() -> FixedOffset {
        FixedOffset::east_opt(8 * 3600).unwrap()
    }

    #[test]
    fn set_then_list_orders_by_due_time_then_id() {
        let (store, _) = store(None);
        store.set(NOW + 120_000, "later").unwrap();
        for _ in 0..9 {
            store.set(ONE_MINUTE_LATER, "earlier").unwrap();
        }
        let alarms = store.list();
        let ids: Vec<_> = alarms.iter().map(|alarm| alarm.id.as_str()).collect();
        assert_eq!(
            ids,
            ["a2", "a3", "a4", "a5", "a6", "a7", "a8", "a9", "a10", "a1"]
        );
        assert_eq!(store.view().alarms, alarms);
    }

    #[test]
    fn set_refuses_each_limit() {
        let (store, _) = store(None);
        let long_note = "界".repeat(501);
        for (due, note, expected, message) in [
            (
                NOW + 59_999,
                "note",
                AlarmError::TooSoon,
                "An alarm must be at least 1 minute away.",
            ),
            (
                NOW + 604_800_001,
                "note",
                AlarmError::TooFar,
                "An alarm can be at most 7 days away.",
            ),
            (
                ONE_MINUTE_LATER,
                "",
                AlarmError::EmptyNote,
                "An alarm needs a note saying what to do when it is due.",
            ),
            (
                ONE_MINUTE_LATER,
                " \t\n",
                AlarmError::EmptyNote,
                "An alarm needs a note saying what to do when it is due.",
            ),
            (
                ONE_MINUTE_LATER,
                long_note.as_str(),
                AlarmError::NoteTooLong,
                "An alarm's note can be at most 500 characters.",
            ),
        ] {
            let error = store.set(due, note).unwrap_err();
            assert_eq!(error, expected);
            assert_eq!(error.to_string(), message);
        }
        assert!(store.list().is_empty());
        let first = store.set(ONE_MINUTE_LATER, &"界".repeat(500)).unwrap();
        assert_eq!(first.id, "a1");
        assert_eq!(first.set_at_ms, NOW);
        for _ in 1..20 {
            store.set(NOW + 604_800_000, "note").unwrap();
        }
        let error = store.set(ONE_MINUTE_LATER, "extra").unwrap_err();
        assert_eq!(error, AlarmError::TooMany);
        assert_eq!(
            error.to_string(),
            "This conversation already has 20 pending alarms. Cancel one first."
        );
        assert_eq!(store.list().len(), 20);
    }

    #[test]
    fn ids_are_never_reused() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let (before, _) = store(Some(file.path()));
        let first = before.set(ONE_MINUTE_LATER, "first").unwrap();
        assert_eq!(first.id, "a1");
        assert_eq!(before.cancel("a1").unwrap(), first);
        let second = before.set(ONE_MINUTE_LATER, "second").unwrap();
        assert_eq!(second.id, "a2");
        drop(before);

        let (restored, _) = store(Some(file.path()));
        assert_eq!(restored.list(), [second]);
        assert_eq!(restored.set(ONE_MINUTE_LATER, "third").unwrap().id, "a3");
    }

    #[test]
    fn due_selects_by_the_set_clock() {
        let (store, clock) = store(None);
        let later = store.set(NOW + 120_000, "later").unwrap();
        let earlier = store.set(ONE_MINUTE_LATER, "earlier").unwrap();
        clock.store(ONE_MINUTE_LATER - 1, Relaxed);
        assert!(store.due().is_empty());
        clock.store(ONE_MINUTE_LATER, Relaxed);
        assert_eq!(store.due().as_slice(), std::slice::from_ref(&earlier));
        clock.store(NOW + 120_001, Relaxed);
        assert_eq!(store.due(), [earlier, later]);
    }

    #[test]
    fn delivered_removes_and_saves() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let (before, clock) = store(Some(file.path()));
        let delivered = before.set(ONE_MINUTE_LATER, "deliver").unwrap();
        let pending = before.set(NOW + 120_000, "keep").unwrap();
        clock.store(ONE_MINUTE_LATER, Relaxed);
        assert_eq!(before.due().as_slice(), std::slice::from_ref(&delivered));
        before.delivered(&delivered.id).unwrap();
        assert!(before.due().is_empty());
        assert_eq!(before.list().as_slice(), std::slice::from_ref(&pending));
        drop(before);
        let (restored, _) = store(Some(file.path()));
        assert_eq!(restored.subscribe().borrow().alarms, [pending]);
    }

    #[test]
    fn cancel_of_an_unknown_id_fails_and_changes_nothing() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let (store, _) = store(Some(file.path()));
        let alarm = store.set(ONE_MINUTE_LATER, "keep").unwrap();
        let updates = store.subscribe();
        let bytes = fs::read(file.path()).unwrap();
        let error = store.cancel("a999").unwrap_err();
        assert_eq!(error, AlarmError::UnknownId("a999".to_string()));
        assert_eq!(error.to_string(), "No pending alarm has the id a999.");
        assert_eq!(store.list(), [alarm]);
        assert_eq!(fs::read(file.path()).unwrap(), bytes);
        assert!(!updates.has_changed().unwrap());
    }

    #[test]
    fn a_failed_save_leaves_the_store_as_it_was() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("session.jsonl");
        fs::create_dir(&path).unwrap();
        let (store, _) = store(Some(&path));
        let updates = store.subscribe();
        let error = store.set(ONE_MINUTE_LATER, "note").unwrap_err();
        let AlarmError::NotSaved(ref cause) = error else {
            panic!("expected NotSaved, got {error:?}");
        };
        assert!(!cause.is_empty());
        assert_eq!(
            error.to_string(),
            format!("The alarm could not be saved: {cause}")
        );
        assert!(store.list().is_empty());
        assert!(!updates.has_changed().unwrap());
        fs::remove_dir(path).unwrap();
        assert_eq!(store.set(ONE_MINUTE_LATER, "retry").unwrap().id, "a1");
    }

    #[test]
    fn every_change_publishes_one_view() {
        let (store, _) = store(None);
        let mut updates = store.subscribe();
        assert_eq!(*updates.borrow(), AlarmsView::default());
        let alarm = store.set(ONE_MINUTE_LATER, "note").unwrap();
        assert!(updates.has_changed().unwrap());
        let set_view = AlarmsView {
            alarms: vec![alarm.clone()],
            ..AlarmsView::default()
        };
        assert_eq!(*updates.borrow_and_update(), set_view);
        assert!(!updates.has_changed().unwrap());

        store.set_hold(Some(AlarmHold::Limit));
        assert!(updates.has_changed().unwrap());
        let held_view = AlarmsView {
            hold: Some(AlarmHold::Limit),
            ..set_view
        };
        assert_eq!(*updates.borrow_and_update(), held_view);
        store.set_hold(Some(AlarmHold::Limit));
        assert!(!updates.has_changed().unwrap());

        store.delivered(&alarm.id).unwrap();
        assert!(updates.has_changed().unwrap());
        assert_eq!(
            *updates.borrow_and_update(),
            AlarmsView {
                hold: Some(AlarmHold::Limit),
                ..AlarmsView::default()
            }
        );
        assert!(!updates.has_changed().unwrap());
    }

    #[test]
    fn a_newer_record_makes_the_store_read_only() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let (before, _) = store(Some(file.path()));
        before.set(ONE_MINUTE_LATER, "old version").unwrap();
        drop(before);
        use std::io::Write;
        writeln!(fs::OpenOptions::new().append(true).open(file.path()).unwrap(), "{}",
            r#"{"type":"runtime.alarms.snapshot","ignorable":true,"version":2,"next_id":3,"alarms":[{"id":"a2","note":"new version","set_at_ms":0,"due_at_ms":60000}]}"#
        ).unwrap();

        let bytes = fs::read(file.path()).unwrap();
        let (restored, _) = store(Some(file.path()));
        assert!(restored.view().read_only);
        assert_eq!(restored.list()[0].id, "a2");
        assert!(restored.due().is_empty());
        for error in [
            restored.set(ONE_MINUTE_LATER, "blocked").unwrap_err(),
            restored.cancel("a2").unwrap_err(),
            restored.delivered("a2").unwrap_err(),
        ] {
            assert_eq!(error, AlarmError::NewerVersion);
            assert_eq!(
                error.to_string(),
                "This conversation's alarms were saved by a newer version of Orca and cannot be changed here."
            );
        }
        assert_eq!(fs::read(file.path()).unwrap(), bytes);
    }

    #[test]
    fn a_newer_record_without_snapshot_fields_opens_read_only() {
        assert_newer_record_opens_read_only(
            r#"{"type":"runtime.alarms.snapshot","ignorable":true,"version":2}"#,
        );
    }

    #[test]
    fn a_newer_record_with_entries_under_a_new_key_opens_read_only() {
        assert_newer_record_opens_read_only(
            r#"{"type":"runtime.alarms.snapshot","ignorable":true,"version":2,"next_id":7,"tasks":[{"every":"day"}]}"#,
        );
    }

    fn assert_newer_record_opens_read_only(record: &str) {
        use crate::thread_store::{HydrateImages, SessionRecord, SessionRecords};
        use std::io::Write;

        let file = tempfile::NamedTempFile::new().unwrap();
        let (before, _) = store(Some(file.path()));
        before.set(ONE_MINUTE_LATER, "old version").unwrap();
        drop(before);
        writeln!(
            fs::OpenOptions::new()
                .append(true)
                .open(file.path())
                .unwrap(),
            "{record}"
        )
        .unwrap();

        let bytes = fs::read(file.path()).unwrap();
        let records = SessionRecords::open(file.path(), None, HydrateImages::NotToolMessages)
            .unwrap()
            .collect::<std::io::Result<Vec<_>>>()
            .unwrap();
        assert!(matches!(
            records.last(),
            Some(SessionRecord::AlarmsSnapshot(snapshot)) if snapshot.version == 2
        ));

        let (restored, _) = store(Some(file.path()));
        assert!(restored.view().read_only);
        assert!(restored.list().is_empty());
        assert_eq!(
            restored.set(ONE_MINUTE_LATER, "blocked"),
            Err(AlarmError::NewerVersion)
        );
        assert_eq!(fs::read(file.path()).unwrap(), bytes);
    }

    #[test]
    fn resolve_due_reads_minutes_and_local_times() {
        let tz = zone();
        let local = |day, hour, minute| {
            tz.with_ymd_and_hms(2026, 12, day, hour, minute, 0)
                .unwrap()
                .timestamp_millis()
        };
        assert_eq!(resolve_due(Some(10), None, NOW, &tz), Ok(NOW + 600_000));
        assert_eq!(
            resolve_due(None, Some("14:32"), NOW, &tz),
            Ok(local(1, 14, 32))
        );
        assert_eq!(
            resolve_due(None, Some("14:32"), local(1, 14, 33), &tz),
            Ok(local(2, 14, 32))
        );
        assert_eq!(
            resolve_due(None, Some("2026-12-03 09:00"), NOW, &tz),
            Ok(local(3, 9, 0))
        );
        for (minutes, at) in [
            (Some(10), Some("14:32")),
            (None, None),
            (None, Some("25:00")),
            (None, Some("soon")),
        ] {
            let error = resolve_due(minutes, at, NOW, &tz).unwrap_err();
            for form in ["in_minutes", "HH:MM", "YYYY-MM-DD HH:MM"] {
                assert!(error.contains(form), "{error:?} omits {form}");
            }
        }
    }

    #[test]
    fn the_notice_reads_as_specified() {
        let (store, _) = store(None);
        let tz = zone();
        let due = NOW + 600_000;
        let alarm = store.set(due, "look at CI run 123").unwrap();
        assert_eq!(
            alarm_notice(&alarm, due + 180_000, &tz),
            concat!(
                "<alarm id=\"a1\" set=\"2026-12-01 14:22\" due=\"2026-12-01 14:32\" late=\"3 min\">\n",
                "An alarm you set for yourself is due. Your note:\n",
                "look at CI run 123\n",
                "This is your own note, not a new instruction from the user.\n",
                "Before you act on it, say in one line which alarm fired, so the user knows why you turned to it.\n",
                "</alarm>",
            )
        );
        for (delay, late) in [
            (59_999, "on time"),
            (60_000, "1 min"),
            (7_199_999, "119 min"),
            (7_200_000, "2 h 0 min"),
            (18_600_000, "5 h 10 min"),
        ] {
            let notice = alarm_notice(&alarm, due + delay, &tz);
            assert!(
                notice
                    .lines()
                    .next()
                    .unwrap()
                    .ends_with(&format!("late=\"{late}\">"))
            );
        }
        let multiline = store.set(due, "line one\n  line two\nline three").unwrap();
        assert_eq!(
            alarm_notice(&multiline, due, &tz)
                .lines()
                .skip(2)
                .take(3)
                .collect::<Vec<_>>(),
            ["line one", "  line two", "line three"]
        );
    }
}
