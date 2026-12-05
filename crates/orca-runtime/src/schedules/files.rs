use std::collections::{HashMap, HashSet, VecDeque};
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, Seek, SeekFrom, Write};
use std::path::PathBuf;

use orca_platform::fs::{AtomicWritePolicy, atomic_write};

use super::{OVERLAP_REASON, Outcome, RunRecord};

pub(super) struct TaskFiles {
    root: Option<PathBuf>,
    notes: HashMap<String, String>,
    runs: HashMap<String, Vec<RunRecord>>,
    failed_writes: HashSet<String>,
}

impl TaskFiles {
    pub(super) fn new(root: Option<PathBuf>) -> Self {
        Self {
            root,
            notes: HashMap::new(),
            runs: HashMap::new(),
            failed_writes: HashSet::new(),
        }
    }

    pub(super) fn notes(&self, id: &str) -> io::Result<String> {
        let Some(root) = &self.root else {
            return Ok(self.notes.get(id).cloned().unwrap_or_default());
        };
        match fs::read_to_string(root.join(id).join("notes.md")) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(String::new()),
            result => result,
        }
    }

    pub(super) fn write_notes(&mut self, id: &str, text: &str) -> io::Result<()> {
        if let Some(root) = &self.root {
            let dir = root.join(id);
            fs::create_dir_all(&dir)?;
            atomic_write(
                &dir.join("notes.md"),
                text.as_bytes(),
                AtomicWritePolicy::NoFollow,
            )
            .map_err(io::Error::other)?;
        } else {
            self.notes.insert(id.to_owned(), text.to_owned());
        }
        Ok(())
    }

    pub(super) fn runs(&self, id: &str, limit: usize) -> io::Result<Vec<RunRecord>> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let Some(root) = &self.root else {
            return Ok(self
                .runs
                .get(id)
                .into_iter()
                .flatten()
                .rev()
                .take(limit)
                .cloned()
                .collect());
        };
        let file = match File::open(root.join(id).join("runs.jsonl")) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(error),
        };
        let mut recent = VecDeque::new();
        scan_records(&file, |record| {
            if recent.len() == limit {
                recent.pop_front();
            }
            recent.push_back(record);
        })?;
        Ok(recent.into_iter().rev().collect())
    }

    pub(super) fn run(&self, id: &str, run_id: &str) -> io::Result<Option<RunRecord>> {
        let Some(root) = &self.root else {
            return Ok(self
                .runs
                .get(id)
                .and_then(|runs| runs.iter().find(|row| row.run_id == run_id))
                .cloned());
        };
        let file = File::open(root.join(id).join("runs.jsonl"))?;
        let mut found = None;
        scan_records(&file, |row| {
            if found.is_none() && row.run_id == run_id {
                found = Some(row);
            }
        })?;
        Ok(found)
    }

    /// The terminal line wins if retrying after the append but before the snapshot.
    /// Also return the latest previous overlap, which may be ahead of the snapshot.
    pub(super) fn record_runs(
        &mut self,
        id: &str,
        records: Vec<RunRecord>,
    ) -> io::Result<(Vec<RunRecord>, Option<i64>)> {
        let result = self.append_runs(id, records);
        match &result {
            Ok(_) => {
                self.failed_writes.remove(id);
            }
            Err(error) if self.failed_writes.insert(id.to_owned()) => {
                eprintln!("orca: failed to write recurring task {id} history: {error}");
            }
            Err(_) => (),
        }
        result
    }

    fn append_runs(
        &mut self,
        id: &str,
        mut records: Vec<RunRecord>,
    ) -> io::Result<(Vec<RunRecord>, Option<i64>)> {
        let mut pending: HashMap<_, _> = records
            .iter()
            .enumerate()
            .map(|(i, record)| (record.run_id.clone(), i))
            .collect();
        let mut last_overlap = None;
        let mut keep = |record: RunRecord| {
            let overlap = record.last_overlap_at_ms.or_else(|| {
                (record.outcome == Outcome::Skipped
                    && record.reason.as_deref() == Some(OVERLAP_REASON))
                .then_some(record.due_at_ms)
            });
            last_overlap = last_overlap.max(overlap);
            if let Some(index) = pending.remove(&record.run_id) {
                records[index] = record;
            }
        };
        if let Some(root) = &self.root {
            let dir = root.join(id);
            fs::create_dir_all(&dir)?;
            let mut file = OpenOptions::new()
                .create(true)
                .truncate(false)
                .read(true)
                .write(true)
                .open(dir.join("runs.jsonl"))?;
            let complete_len = scan_records(&file, keep)?;
            if file.metadata()?.len() != complete_len {
                file.set_len(complete_len)?;
            }
            file.seek(SeekFrom::Start(complete_len))?;
            for record in &records {
                if pending.contains_key(&record.run_id) {
                    let mut line = serde_json::to_vec(record).map_err(io::Error::other)?;
                    line.push(b'\n');
                    file.write_all(&line)?;
                }
            }
            file.sync_data()?;
        } else {
            let history = self.runs.entry(id.to_owned()).or_default();
            for record in history.iter().cloned() {
                keep(record);
            }
            history.extend(
                records
                    .iter()
                    .filter(|record| pending.contains_key(&record.run_id))
                    .cloned(),
            );
        }
        Ok((records, last_overlap))
    }
}

fn scan_records(file: &File, mut visit: impl FnMut(RunRecord)) -> io::Result<u64> {
    let mut reader = BufReader::new(file);
    let mut line = Vec::new();
    let mut complete_len = 0;
    loop {
        line.clear();
        let bytes = reader.read_until(b'\n', &mut line)?;
        if line.last() != Some(&b'\n') {
            return Ok(complete_len);
        }
        if let Ok(record) = serde_json::from_slice(&line) {
            visit(record);
        }
        complete_len += bytes as u64;
    }
}

#[cfg(test)]
mod tests {
    use super::super::*;
    use std::fs::{self, OpenOptions};
    use std::io::Write;

    fn store(path: Option<PathBuf>) -> Arc<ScheduleStore> {
        let store = ScheduleStore::restore(None, path);
        store.set_clock(Arc::new(|| 0));
        let draft = TaskDraft {
            name: "Check notes".into(),
            rule: Rule::Every {
                n: 5,
                unit: Unit::Minutes,
            },
            prompt: "Check".into(),
            mode: TaskMode::AutoEdit,
            model: None,
            run_limit_secs: None,
            failure_limit: None,
        };
        store
            .commit(store.normalize(None, draft, &Utc).unwrap())
            .unwrap();
        store
    }

    #[test]
    fn notes_are_empty_when_missing_and_replaced_within_the_byte_limit() {
        let dir = tempfile::tempdir().unwrap();
        for path in [None, Some(dir.path().into())] {
            let store = store(path);
            assert_eq!(store.notes("s1").unwrap(), "");
            let notes = "é".repeat(4096);
            store.write_notes("s1", &notes).unwrap();
            assert!(store.write_notes("s1", &(notes.clone() + "a")).is_err());
            assert_eq!(store.notes("s1").unwrap(), notes);
            store.write_notes("s1", "replaced").unwrap();
            assert_eq!(store.notes("s1").unwrap(), "replaced");
            for bad in ["../s1", "s2", "s1/foo", "s+1", "s01"] {
                assert!(matches!(
                    store.write_notes(bad, "bad"),
                    Err(ScheduleError::NotFound(_))
                ));
            }
        }
        assert_eq!(
            fs::read_to_string(dir.path().join("s1/notes.md")).unwrap(),
            "replaced"
        );
    }

    #[test]
    fn journal_passes_over_an_unreadable_complete_line_without_removing_it() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(Some(dir.path().into()));
        let path = dir.path().join("s1/runs.jsonl");
        let malformed = b"{unreadable complete line}\n";
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, malformed).unwrap();
        assert!(store.runs("s1", 10).unwrap().is_empty());
        let run = store.run_now("s1", &Utc).unwrap();
        let end = RunEnd::without_usage(Outcome::Interrupted, "test", 10);
        store.settle(&run.run_id, end, &Utc).unwrap();
        assert!(fs::read(&path).unwrap().starts_with(malformed));
        assert_eq!(store.runs("s1", 10).unwrap()[0].run_id, run.run_id);
    }

    #[test]
    fn journal_keeps_complete_lines_after_a_torn_tail_and_returns_newest_first() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(Some(dir.path().into()));
        let finish = || {
            let run = store.run_now("s1", &Utc).unwrap();
            let end = RunEnd {
                text: None,
                outcome: Outcome::Nothing,
                reason: None,
                ended_at_ms: 10,
                tokens: 0,
                cost: 0.0,
                run_session: None,
            };
            store.settle(&run.run_id, end, &Utc).unwrap();
            run.run_id
        };
        let first = finish();
        let path = dir.path().join("s1/runs.jsonl");
        OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap()
            .write_all(b"{\"run_id\":\"torn")
            .unwrap();
        assert_eq!(store.runs("s1", 10).unwrap()[0].run_id, first);
        let second = finish();
        assert!(!fs::read_to_string(&path).unwrap().contains("torn"));
        let records = store.runs("s1", 10).unwrap();
        assert_eq!(
            records
                .iter()
                .map(|record| &record.run_id)
                .collect::<Vec<_>>(),
            [&second, &first]
        );
        assert_eq!(store.runs("s1", 1).unwrap(), records[..1]);
        assert!(store.runs("s1", 0).unwrap().is_empty());
        assert_eq!(fs::read_to_string(path).unwrap().lines().count(), 2);
    }
}
