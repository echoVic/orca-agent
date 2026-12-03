use std::collections::{HashMap, HashSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use chrono::{DateTime, Utc};
use orca_core::thread_title_search::ThreadTitleSearch;
use rusqlite::functions::FunctionFlags;
use rusqlite::{Connection, ErrorCode, OptionalExtension, TransactionBehavior, params};

use super::local::{
    collect_session_files, is_regular_history_file, orca_home, storage_identity_for_path,
    summarize_session_with_archive_flag,
};
use super::types::{SessionMeta, SessionSummary, StoredSessionHealth, StoredSessionHealthIssue};

const DATABASE_FILENAME: &str = "sessions-index.sqlite3";
const SCHEMA_VERSION: i64 = 6;
const RECENT_SEED_LIMIT: usize = 20;
const SUMMARY_REFRESH_LIMIT: usize = 8;

static BACKFILLS: OnceLock<Mutex<HashSet<PathBuf>>> = OnceLock::new();
static RECENT_TOUCHES: OnceLock<Mutex<HashMap<PathBuf, Instant>>> = OnceLock::new();

#[derive(Clone, Debug)]
pub struct SessionSummaryPage {
    pub sessions: Vec<SessionSummary>,
    pub next_offset: Option<usize>,
    pub backfill_complete: bool,
}

pub(crate) fn list_page(
    offset: usize,
    limit: usize,
    include_archived: bool,
    search_term: Option<&str>,
) -> io::Result<SessionSummaryPage> {
    let home = orca_home();
    list_page_at(&home, offset, limit, include_archived, search_term)
}

pub(crate) fn list_page_with_parent_context(
    offset: usize,
    limit: usize,
    search_term: Option<&str>,
) -> io::Result<SessionSummaryPage> {
    let home = orca_home();
    let mut page = list_page_filtered(
        &home,
        offset,
        limit,
        false,
        search_term.map(TitleFilter::Threads),
        None,
    )?;
    append_saved_children(&home, &mut page)?;
    if search_term.is_none() {
        return Ok(page);
    }
    let mut seen: HashSet<_> = page
        .sessions
        .iter()
        .map(|session| session.session_id.clone())
        .collect();
    let parents: Vec<_> = page
        .sessions
        .iter()
        .filter(|session| session.is_child_thread())
        .filter_map(|session| session.parent_id.clone())
        .collect();
    for parent in parents {
        if seen.insert(parent.clone())
            && let Ok(Some(path)) = find_path(&parent, false)
            && is_regular_history_file(&path)
            && let Ok(summary) = summarize_session_with_archive_flag(&path, false)
            && summary.session_id == parent
        {
            page.sessions.push(summary);
        }
    }
    Ok(page)
}

/// Include a conversation's saved agents even when their titles miss the
/// query or their index rows fall outside the requested page.
fn append_saved_children(home: &Path, page: &mut SessionSummaryPage) -> io::Result<()> {
    let parent_ids: HashSet<_> = page
        .sessions
        .iter()
        .map(|session| session.session_id.as_str())
        .collect();
    if parent_ids.is_empty() {
        return Ok(());
    }
    let ids = serde_json::to_string(&parent_ids).map_err(io::Error::other)?;
    let connection = open_index(home)?;
    let mut statement = connection
        .prepare(
            "SELECT path, summary_json FROM sessions
         WHERE archived = 0 AND CASE WHEN json_valid(summary_json) THEN
           json_extract(summary_json, '$.parent_id') IN (SELECT value FROM json_each(?1))
           AND json_extract(summary_json, '$.forked') = 0
         END
         ORDER BY updated_at_ms DESC, created_at_ms DESC, session_id DESC",
        )
        .map_err(io::Error::other)?;
    let rows = statement
        .query_map([ids], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })
        .map_err(io::Error::other)?;
    let present: HashSet<_> = page
        .sessions
        .iter()
        .map(|session| session.path.as_path())
        .collect();
    let mut children = Vec::new();
    for row in rows {
        let (path, summary) = row.map_err(io::Error::other)?;
        let path = PathBuf::from(path);
        if !present.contains(path.as_path())
            && is_regular_history_file(&path)
            && let Ok(mut summary) = serde_json::from_str::<SessionSummary>(&summary)
        {
            summary.path = path;
            summary.archived = false;
            children.push(summary);
        }
    }
    page.sessions.extend(children);
    Ok(())
}

/// Like [`list_page`] without archived sessions or a title search, counting
/// only sessions whose working directory is exactly `cwd`.
pub(crate) fn list_page_in_cwd(
    offset: usize,
    limit: usize,
    cwd: &str,
) -> io::Result<SessionSummaryPage> {
    let home = orca_home();
    list_page_filtered(&home, offset, limit, false, None, Some(cwd))
}

fn list_page_at(
    home: &Path,
    offset: usize,
    limit: usize,
    include_archived: bool,
    search_term: Option<&str>,
) -> io::Result<SessionSummaryPage> {
    list_page_filtered(
        home,
        offset,
        limit,
        include_archived,
        search_term.map(TitleFilter::Sessions),
        None,
    )
}

enum TitleFilter<'a> {
    Sessions(&'a str),
    Threads(&'a str),
}

fn list_page_filtered(
    home: &Path,
    offset: usize,
    limit: usize,
    include_archived: bool,
    title_filter: Option<TitleFilter<'_>>,
    cwd: Option<&str>,
) -> io::Result<SessionSummaryPage> {
    let mut connection = open_index(home)?;
    seed_recent_if_empty(&mut connection, home, include_archived)?;
    let (mut refreshed, refresh_pending) =
        refresh_cached_summaries(&mut connection, include_archived)?;
    spawn_backfill_if_needed(home.to_path_buf());

    let page_size = limit.max(1);
    let wanted = page_size.saturating_add(1);
    let (search_term, title_predicate) = match title_filter {
        Some(TitleFilter::Threads(query)) => {
            let search = ThreadTitleSearch::new(query);
            connection
                .create_scalar_function(
                    "threads_title_matches",
                    1,
                    FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC,
                    move |context| Ok(search.matches(context.get_raw(0).as_str()?)),
                )
                .map_err(io::Error::other)?;
            (query, "threads_title_matches(title)")
        }
        Some(TitleFilter::Sessions(query)) => (query, "instr(lower(title), lower(?2)) > 0"),
        None => ("", "instr(lower(title), lower(?2)) > 0"),
    };
    // A cached summary that is not JSON matches no cwd rather than failing
    // the page.
    let sql = format!(
        "SELECT summary_json, path, archived, updated_at_ms
         FROM sessions
         WHERE (?1 = 1 OR archived = 0)
           AND (?2 = '' OR {title_predicate})
           AND (?5 IS NULL OR CASE WHEN json_valid(summary_json)
                THEN json_extract(summary_json, '$.cwd') END = ?5)
         ORDER BY updated_at_ms DESC, created_at_ms DESC, session_id DESC
         LIMIT ?3 OFFSET ?4"
    );

    let mut sessions = Vec::with_capacity(wanted.min(1024));
    let mut repaired_summaries = Vec::new();
    // The rows a page reads start here. A row whose file is gone is dropped
    // from the index once read, and the page reads on past it, so that the
    // rows of files deleted outside Orca neither cut it short nor end the
    // list.
    let mut window = offset;
    loop {
        let need = wanted - sessions.len();
        let mut read = 0;
        let mut stale_paths = Vec::new();
        let mut statement = connection.prepare(&sql).map_err(io::Error::other)?;
        let rows = statement
            .query_map(
                params![
                    include_archived,
                    search_term,
                    i64::try_from(need).unwrap_or(i64::MAX),
                    i64::try_from(window).unwrap_or(i64::MAX),
                    cwd
                ],
                |row| {
                    let summary_json: String = row.get(0)?;
                    let path: String = row.get(1)?;
                    let archived: bool = row.get(2)?;
                    let updated_at_ms: i64 = row.get(3)?;
                    Ok((summary_json, path, archived, updated_at_ms))
                },
            )
            .map_err(io::Error::other)?;
        for row in rows {
            read += 1;
            let (summary_json, path, archived, updated_at_ms) = row.map_err(io::Error::other)?;
            let path = PathBuf::from(path);
            if !is_regular_history_file(&path) {
                // A deleted, replaced, or unsafe entry is no longer a catalog
                // record. Parse failures are different: those remain visible.
                stale_paths.push(path);
                continue;
            }
            let cached_summary = serde_json::from_str::<SessionSummary>(&summary_json).ok();
            let scan = refreshed
                .remove(&path)
                .map_or_else(|| summarize_session_with_archive_flag(&path, archived), Ok);
            let mut summary = match scan {
                Ok(summary) => summary,
                Err(_error) => {
                    // Keep the old catalog row visible even if a transient read
                    // fails. The SQLite cache is rebuildable, so malformed cache
                    // JSON must not turn one row into a whole-page failure.
                    let mut cached = cached_summary
                        .clone()
                        .unwrap_or_else(|| unreadable_summary(&path, archived, updated_at_ms));
                    cached.health = StoredSessionHealth::Quarantined;
                    cached.health_issue = Some(StoredSessionHealthIssue {
                        code: "scan_failed".to_string(),
                        line: None,
                        offset: None,
                        record_type: None,
                    });
                    cached.path = path.clone();
                    cached.archived = archived;
                    cached
                }
            };
            // The source can change after index insertion. Re-scan before
            // returning the row and repair derived health in place.
            let needs_repair = cached_summary.as_ref().is_none_or(|cached| {
                cached.source_fingerprint != summary.source_fingerprint
                    || cached.health != summary.health
                    || cached.health_issue != summary.health_issue
                    || cached.storage_identity != summary.storage_identity
            });
            if needs_repair {
                repaired_summaries.push(summary.clone());
            }
            summary.path = path;
            summary.archived = archived;
            if let Some(updated_at) = DateTime::<Utc>::from_timestamp_millis(updated_at_ms) {
                summary.updated_at = updated_at;
            }
            sessions.push(summary);
        }
        drop(statement);

        let removed: usize = stale_paths
            .iter()
            .map(|path| remove_path_with_connection(&connection, path).unwrap_or(0))
            .sum();
        // Read on only when this window was full and had rows that are gone:
        // what is left of it now comes before the next window.
        if stale_paths.is_empty() || read < need {
            break;
        }
        window += read - removed;
    }
    for summary in repaired_summaries {
        let _ = upsert_summary_with_connection(&connection, &summary);
    }

    let has_more = sessions.len() > page_size;
    sessions.truncate(page_size);
    // A later batch can uncover additional matches, just like backfill.
    let backfill_complete = !refresh_pending && backfill_complete(&connection)?;
    let next_offset =
        (has_more || !backfill_complete).then(|| offset.saturating_add(sessions.len()));
    Ok(SessionSummaryPage {
        sessions,
        next_offset,
        backfill_complete,
    })
}

fn refresh_cached_summaries(
    connection: &mut Connection,
    include_archived: bool,
) -> io::Result<(HashMap<PathBuf, SessionSummary>, bool)> {
    let has_outdated_rows = connection
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sessions
             WHERE summary_version < ?1 AND (?2 OR archived = 0))",
            params![SCHEMA_VERSION, include_archived],
            |row| row.get::<_, bool>(0),
        )
        .map_err(io::Error::other)?;
    if !has_outdated_rows {
        return Ok((HashMap::new(), false));
    }

    // Older summaries can lack a title or cwd the reader now understands.
    // Select and update a batch together so other pages pick up where it left off.
    let transaction = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(io::Error::other)?;
    let mut statement = transaction
        .prepare(
            "SELECT path, archived FROM sessions
             WHERE summary_version < ?1 AND (?2 OR archived = 0)
             ORDER BY summary_version, updated_at_ms, path
             LIMIT ?3",
        )
        .map_err(io::Error::other)?;
    let rows = statement
        .query_map(
            params![SCHEMA_VERSION, include_archived, SUMMARY_REFRESH_LIMIT + 1],
            |row| {
                Ok((
                    PathBuf::from(row.get::<_, String>(0)?),
                    row.get::<_, bool>(1)?,
                ))
            },
        )
        .map_err(io::Error::other)?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(io::Error::other)?;
    drop(statement);

    let refresh_pending = rows.len() > SUMMARY_REFRESH_LIMIT;
    let mut refreshed = HashMap::new();
    for (path, archived) in rows.into_iter().take(SUMMARY_REFRESH_LIMIT) {
        if !is_regular_history_file(&path) {
            remove_path_with_connection(&transaction, &path)?;
            continue;
        }
        #[cfg(test)]
        tests::REFRESH_READS.with(|reads| reads.set(reads.get() + 1));
        match summarize_session_with_archive_flag(&path, archived) {
            Ok(summary) => {
                upsert_summary_with_connection(&transaction, &summary)?;
                refreshed.insert(path, summary);
            }
            Err(_) => {
                // The file stopped being a regular history file before the scan.
                remove_path_with_connection(&transaction, &path)?;
            }
        }
    }
    transaction.commit().map_err(io::Error::other)?;
    Ok((refreshed, refresh_pending))
}

pub(crate) fn upsert_meta(path: &Path, meta: &SessionMeta, archived: bool) -> io::Result<()> {
    let Some((home, inferred_archived)) = managed_home(path) else {
        return Ok(());
    };
    let archived = inferred_archived || archived;
    // This write-side fast path still scans the just-written bytes. Health is
    // derived cache data, never an assumption based solely on the metadata.
    let summary = summarize_session_with_archive_flag(path, archived)
        .or_else(|_| summary_from_meta(path, meta.clone(), archived))?;
    let connection = open_index(&home)?;
    upsert_summary_with_connection(&connection, &summary)
}

pub(crate) fn upsert_summary(summary: &SessionSummary) -> io::Result<()> {
    let Some((home, _)) = managed_home(&summary.path) else {
        return Ok(());
    };
    let connection = open_index(&home)?;
    upsert_summary_with_connection(&connection, summary)
}

pub(crate) fn touch_path(path: &Path) -> io::Result<()> {
    let now = Instant::now();
    let touches = RECENT_TOUCHES.get_or_init(|| Mutex::new(HashMap::new()));
    let mut recent = touches
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if recent
        .get(path)
        .is_some_and(|previous| now.duration_since(*previous) < Duration::from_secs(1))
    {
        return Ok(());
    }
    recent.insert(path.to_path_buf(), now);
    drop(recent);
    touch_path_force(path)
}

pub(crate) fn touch_path_force(path: &Path) -> io::Result<()> {
    let Some((home, _)) = managed_home(path) else {
        return Ok(());
    };
    let connection = open_index(&home)?;
    let updated_at_ms = modified_millis(path).unwrap_or_else(now_millis);
    connection
        .execute(
            "UPDATE sessions SET updated_at_ms = ?1 WHERE path = ?2",
            params![updated_at_ms, path.to_string_lossy()],
        )
        .map_err(io::Error::other)?;
    Ok(())
}

pub(crate) fn move_path(old_path: &Path, new_path: &Path, archived: bool) -> io::Result<()> {
    clear_recent_touch(old_path);
    let Some((home, inferred_archived)) = managed_home(new_path) else {
        return Ok(());
    };
    let connection = open_index(&home)?;
    connection
        .execute(
            "UPDATE sessions
             SET path = ?1, archived = ?2, updated_at_ms = ?3
             WHERE path = ?4",
            params![
                new_path.to_string_lossy(),
                inferred_archived || archived,
                modified_millis(new_path).unwrap_or_else(now_millis),
                old_path.to_string_lossy()
            ],
        )
        .map_err(io::Error::other)?;
    Ok(())
}

pub(crate) fn remove_path(path: &Path) -> io::Result<()> {
    clear_recent_touch(path);
    let Some((home, _)) = managed_home(path) else {
        return Ok(());
    };
    let connection = open_index(&home)?;
    remove_path_with_connection(&connection, path).map(drop)
}

fn clear_recent_touch(path: &Path) {
    RECENT_TOUCHES
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .remove(path);
}

fn managed_home(path: &Path) -> Option<(PathBuf, bool)> {
    path.ancestors().find_map(|ancestor| {
        let name = ancestor.file_name()?.to_str()?;
        let archived = match name {
            "sessions" => false,
            "archive" => true,
            _ => return None,
        };
        Some((ancestor.parent()?.to_path_buf(), archived))
    })
}

pub(crate) fn find_path(session_id: &str, include_archived: bool) -> io::Result<Option<PathBuf>> {
    let connection = open_index(&orca_home())?;
    let path = connection
        .query_row(
            "SELECT path FROM sessions
             WHERE (session_id = ?1 OR storage_identity = ?1)
               AND (?2 = 1 OR archived = 0)
             ORDER BY updated_at_ms DESC, created_at_ms DESC, path DESC
             LIMIT 1",
            params![session_id, include_archived],
            |row| row.get::<_, String>(0),
        )
        .optional()
        .map(|path| path.map(PathBuf::from))
        .map_err(io::Error::other)?;
    let Some(path) = path else {
        return Ok(None);
    };
    if is_regular_history_file(&path) {
        return Ok(Some(path));
    }
    remove_path_with_connection(&connection, &path)?;
    Ok(None)
}

pub(crate) fn ensure_backfill_complete() -> io::Result<()> {
    let home = orca_home();
    ensure_backfill_complete_at(&home)
}

fn ensure_backfill_complete_at(home: &Path) -> io::Result<()> {
    loop {
        let connection = open_index(home)?;
        if backfill_complete(&connection)? {
            return Ok(());
        }
        drop(connection);

        let backfills = BACKFILLS.get_or_init(|| Mutex::new(HashSet::new()));
        let mut active = backfills
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if active.insert(home.to_path_buf()) {
            drop(active);
            let result = backfill(home);
            backfills
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .remove(home);
            return result;
        }
        drop(active);
        thread::sleep(Duration::from_millis(25));
    }
}

fn open_index(home: &Path) -> io::Result<Connection> {
    fs::create_dir_all(home)?;
    let path = home.join(DATABASE_FILENAME);
    match open_and_initialize(&path) {
        Ok(connection) => Ok(connection),
        Err(error) if is_corrupt_database(&error) => {
            let _ = fs::remove_file(&path);
            let _ = fs::remove_file(path.with_extension("sqlite3-wal"));
            let _ = fs::remove_file(path.with_extension("sqlite3-shm"));
            open_and_initialize(&path).map_err(io::Error::other)
        }
        Err(error) => Err(io::Error::other(error)),
    }
}

fn is_corrupt_database(error: &rusqlite::Error) -> bool {
    matches!(
        error,
        rusqlite::Error::SqliteFailure(inner, _)
            if matches!(
                inner.code,
                ErrorCode::DatabaseCorrupt | ErrorCode::NotADatabase
            )
    )
}

fn open_and_initialize(path: &Path) -> rusqlite::Result<Connection> {
    let mut connection = Connection::open(path)?;
    connection.busy_timeout(Duration::from_secs(2))?;
    connection.execute_batch(
        "PRAGMA journal_mode = WAL;
             PRAGMA synchronous = NORMAL;
             CREATE TABLE IF NOT EXISTS index_meta (
                 key TEXT PRIMARY KEY,
                 value TEXT NOT NULL
             );",
    )?;
    let current = SCHEMA_VERSION.to_string();
    if read_schema_version(&connection)?.as_deref() != Some(current.as_str()) {
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        match read_schema_version(&transaction)?.as_deref() {
            Some(version) if version == current => {}
            Some("4") => {
                let has_sessions = transaction.query_row(
                    "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE name = 'sessions' AND type = 'table')",
                    [],
                    |row| row.get::<_, bool>(0),
                )?;
                if has_sessions {
                    transaction.execute_batch(
                        "ALTER TABLE sessions ADD COLUMN summary_version INTEGER NOT NULL DEFAULT 0;",
                    )?;
                }
            }
            Some("5") => {}
            Some(_) => transaction.execute_batch(
                "DROP TABLE IF EXISTS sessions;
                 DELETE FROM index_meta;",
            )?,
            None => {}
        }
        initialize_sessions_table(&transaction)?;
        transaction.execute(
            "INSERT OR REPLACE INTO index_meta(key, value) VALUES('schema_version', ?1)",
            [current],
        )?;
        transaction.commit()?;
    }
    Ok(connection)
}

fn read_schema_version(connection: &Connection) -> rusqlite::Result<Option<String>> {
    connection
        .query_row(
            "SELECT value FROM index_meta WHERE key = 'schema_version'",
            [],
            |row| row.get(0),
        )
        .optional()
}

fn initialize_sessions_table(connection: &Connection) -> rusqlite::Result<()> {
    connection.execute_batch(
        "CREATE TABLE IF NOT EXISTS sessions (
                 path TEXT PRIMARY KEY,
                 session_id TEXT NOT NULL,
                 archived INTEGER NOT NULL,
                 title TEXT NOT NULL,
                 created_at_ms INTEGER NOT NULL,
                 updated_at_ms INTEGER NOT NULL,
                 summary_json TEXT NOT NULL,
                 health TEXT NOT NULL DEFAULT 'healthy',
                 health_issue_json TEXT,
                 source_fingerprint TEXT,
                 storage_identity TEXT NOT NULL DEFAULT '',
                 summary_version INTEGER NOT NULL DEFAULT 0
             );
             CREATE INDEX IF NOT EXISTS sessions_recency
                 ON sessions(archived, updated_at_ms DESC, created_at_ms DESC, session_id DESC);
             CREATE INDEX IF NOT EXISTS sessions_session_id
                 ON sessions(session_id, archived, updated_at_ms DESC);
             CREATE INDEX IF NOT EXISTS sessions_summary_version
                 ON sessions(summary_version, updated_at_ms, path);",
    )
}

fn seed_recent_if_empty(
    connection: &mut Connection,
    home: &Path,
    include_archived: bool,
) -> io::Result<()> {
    let count = connection
        .query_row("SELECT COUNT(*) FROM sessions", [], |row| {
            row.get::<_, i64>(0)
        })
        .map_err(io::Error::other)?;
    if count > 0 {
        return Ok(());
    }

    let mut candidates = Vec::new();
    collect_recent_by_path_date(
        &home.join("sessions"),
        false,
        RECENT_SEED_LIMIT,
        &mut candidates,
    );
    if include_archived && candidates.len() < RECENT_SEED_LIMIT {
        collect_recent_by_path_date(
            &home.join("archive"),
            true,
            RECENT_SEED_LIMIT - candidates.len(),
            &mut candidates,
        );
    }
    let summaries = candidates
        .into_iter()
        .filter_map(|(path, archived)| summarize_session_with_archive_flag(&path, archived).ok())
        .collect::<Vec<_>>();
    let transaction = connection.transaction().map_err(io::Error::other)?;
    for summary in summaries {
        upsert_summary_with_connection(&transaction, &summary)?;
    }
    transaction.commit().map_err(io::Error::other)
}

fn spawn_backfill_if_needed(home: PathBuf) {
    let backfills = BACKFILLS.get_or_init(|| Mutex::new(HashSet::new()));
    let mut active = backfills
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if active.contains(&home) {
        return;
    }
    let complete = open_index(&home)
        .and_then(|connection| backfill_complete(&connection))
        .unwrap_or(false);
    if complete {
        return;
    }
    active.insert(home.clone());
    drop(active);

    let _ = thread::Builder::new()
        .name("orca-session-index-backfill".to_string())
        .spawn(move || {
            let _ = backfill(&home);
            BACKFILLS
                .get_or_init(|| Mutex::new(HashSet::new()))
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .remove(&home);
        });
}

fn backfill(home: &Path) -> io::Result<()> {
    let mut connection = open_index(home)?;
    let mut candidates = Vec::new();
    let sessions = home.join("sessions");
    if sessions.exists() {
        collect_session_files(&sessions, &mut |path| {
            candidates.push((path.to_path_buf(), false));
        })?;
    }
    let archive = home.join("archive");
    if archive.exists() {
        collect_session_files(&archive, &mut |path| {
            candidates.push((path.to_path_buf(), true));
        })?;
    }

    let summaries = candidates
        .into_iter()
        .filter_map(|(path, archived)| summarize_session_with_archive_flag(&path, archived).ok())
        .collect::<Vec<_>>();
    let transaction = connection.transaction().map_err(io::Error::other)?;
    for summary in summaries {
        upsert_summary_with_connection(&transaction, &summary)?;
    }
    transaction
        .execute(
            "INSERT OR REPLACE INTO index_meta(key, value) VALUES('backfill_complete', '1')",
            [],
        )
        .map_err(io::Error::other)?;
    transaction.commit().map_err(io::Error::other)
}

fn backfill_complete(connection: &Connection) -> io::Result<bool> {
    connection
        .query_row(
            "SELECT value FROM index_meta WHERE key = 'backfill_complete'",
            [],
            |row| row.get::<_, String>(0),
        )
        .optional()
        .map(|value| value.as_deref() == Some("1"))
        .map_err(io::Error::other)
}

fn upsert_summary_with_connection(
    connection: &Connection,
    summary: &SessionSummary,
) -> io::Result<()> {
    let summary_json = serde_json::to_string(summary).map_err(io::Error::other)?;
    connection
        .execute(
            "INSERT INTO sessions(
                 path, session_id, archived, title, created_at_ms, updated_at_ms, summary_json,
                 health, health_issue_json, source_fingerprint, storage_identity, summary_version
             ) VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)
             ON CONFLICT(path) DO UPDATE SET
                 session_id = excluded.session_id,
                 archived = excluded.archived,
                 title = excluded.title,
                 created_at_ms = excluded.created_at_ms,
                 updated_at_ms = excluded.updated_at_ms,
                 summary_json = excluded.summary_json,
                 health = excluded.health,
                 health_issue_json = excluded.health_issue_json,
                 source_fingerprint = excluded.source_fingerprint,
                 storage_identity = excluded.storage_identity,
                 summary_version = excluded.summary_version",
            params![
                summary.path.to_string_lossy(),
                summary.session_id,
                summary.archived,
                summary.title,
                summary.created_at.timestamp_millis(),
                summary.updated_at.timestamp_millis(),
                summary_json,
                summary.health.as_str(),
                summary
                    .health_issue
                    .as_ref()
                    .map(serde_json::to_string)
                    .transpose()
                    .map_err(io::Error::other)?,
                summary.source_fingerprint,
                summary.storage_identity,
                SCHEMA_VERSION,
            ],
        )
        .map_err(io::Error::other)?;
    Ok(())
}

/// Drops the row of `path`, and says how many rows went.
fn remove_path_with_connection(connection: &Connection, path: &Path) -> io::Result<usize> {
    connection
        .execute(
            "DELETE FROM sessions WHERE path = ?1",
            [path.to_string_lossy()],
        )
        .map_err(io::Error::other)
}

fn summary_from_meta(path: &Path, meta: SessionMeta, archived: bool) -> io::Result<SessionSummary> {
    let updated_at = fs::metadata(path)
        .and_then(|metadata| metadata.modified())
        .ok()
        .map(DateTime::<Utc>::from)
        .unwrap_or(meta.created_at);
    let storage_identity = storage_identity_for_path(path);
    Ok(SessionSummary {
        session_id: meta.session_id,
        title: meta.title,
        cwd: meta.cwd,
        provider: meta.provider,
        model: meta.model,
        created_at: meta.created_at,
        updated_at,
        path: path.to_path_buf(),
        archived,
        parent_id: meta.parent_id,
        forked: meta.forked,
        approval_mode: meta.approval_mode,
        active_permission_profile: meta.active_permission_profile,
        runtime_workspace_roots: meta.runtime_workspace_roots,
        permission_rule_count: meta.permission_rules.rules.len(),
        additional_working_directories: meta.additional_working_directories,
        network_domain_permissions: meta.network_domain_permissions,
        health: StoredSessionHealth::Healthy,
        health_issue: None,
        source_fingerprint: None,
        storage_identity,
    })
}

fn unreadable_summary(path: &Path, archived: bool, updated_at_ms: i64) -> SessionSummary {
    let updated_at = DateTime::<Utc>::from_timestamp_millis(updated_at_ms).unwrap_or_else(Utc::now);
    let storage_identity = storage_identity_for_path(path);
    SessionSummary {
        session_id: storage_identity.clone(),
        title: path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("Unreadable session")
            .to_string(),
        cwd: String::new(),
        provider: "unknown".to_string(),
        model: None,
        created_at: updated_at,
        updated_at,
        path: path.to_path_buf(),
        archived,
        parent_id: None,
        forked: false,
        approval_mode: None,
        active_permission_profile: None,
        runtime_workspace_roots: Vec::new(),
        permission_rule_count: 0,
        additional_working_directories: Vec::new(),
        network_domain_permissions: HashMap::new(),
        health: StoredSessionHealth::Quarantined,
        health_issue: Some(StoredSessionHealthIssue {
            code: "scan_failed".to_string(),
            line: None,
            offset: None,
            record_type: None,
        }),
        source_fingerprint: None,
        storage_identity,
    }
}

fn modified_millis(path: &Path) -> Option<i64> {
    fs::metadata(path)
        .and_then(|metadata| metadata.modified())
        .ok()
        .and_then(system_time_millis)
}

fn system_time_millis(time: SystemTime) -> Option<i64> {
    let millis = time.duration_since(UNIX_EPOCH).ok()?.as_millis();
    i64::try_from(millis).ok()
}

fn now_millis() -> i64 {
    Utc::now().timestamp_millis()
}

fn collect_recent_by_path_date(
    root: &Path,
    archived: bool,
    limit: usize,
    out: &mut Vec<(PathBuf, bool)>,
) {
    if !root.exists() || limit == 0 {
        return;
    }
    let years = sorted_subdirs(root);
    if years.is_empty() {
        let _ = collect_session_files(root, &mut |path| {
            if out.len() < limit {
                out.push((path.to_path_buf(), archived));
            }
        });
        return;
    }
    for year in years {
        for month in sorted_subdirs(&year) {
            for day in sorted_subdirs(&month) {
                let _ = collect_leaf_files(&day, archived, limit, out);
                if out.len() >= limit {
                    return;
                }
            }
        }
    }
}

fn sorted_subdirs(dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut directories = entries
        .filter_map(Result::ok)
        .filter_map(|entry| {
            entry
                .file_type()
                .ok()
                .filter(|file_type| file_type.is_dir())
                .map(|_| entry.path())
        })
        .collect::<Vec<_>>();
    directories.sort_by(|left, right| right.cmp(left));
    directories
}

fn collect_leaf_files(
    dir: &Path,
    archived: bool,
    limit: usize,
    out: &mut Vec<(PathBuf, bool)>,
) -> io::Result<()> {
    let mut entries = fs::read_dir(dir)?
        .filter_map(Result::ok)
        .filter_map(|entry| {
            entry
                .file_type()
                .ok()
                .map(|file_type| (entry.path(), file_type))
        })
        .collect::<Vec<_>>();
    entries.sort_by(|(left, _), (right, _)| right.cmp(left));
    for (path, file_type) in entries {
        if out.len() >= limit {
            break;
        }
        if file_type.is_dir() {
            collect_leaf_files(&path, archived, limit, out)?;
        } else if file_type.is_file()
            && path
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.ends_with(".jsonl") || name.ends_with(".jsonl.zst"))
        {
            out.push((path, archived));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::history;
    use crate::thread_store::types::SessionRecord;

    thread_local! {
        pub(super) static REFRESH_READS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    }

    #[test]
    fn parent_search_includes_its_saved_agent_for_the_overview() {
        let directory = tempfile::tempdir().unwrap();
        let workspace = directory.path();
        let connection = open_index(workspace).unwrap();
        let parent = write_legacy_session(workspace, 0);
        let child = write_session_fixture(workspace, 1, workspace, Some(&parent.session_id));
        let unrelated = write_session_fixture(workspace, 2, workspace, Some("another-parent"));
        for summary in [&parent, &child, &unrelated] {
            upsert_summary_with_connection(&connection, summary).unwrap();
        }
        connection
            .execute(
                "INSERT INTO index_meta VALUES('backfill_complete', '1')",
                [],
            )
            .unwrap();
        let page = history::with_test_orca_home(workspace, |_| {
            list_page_with_parent_context(0, 1, Some(&parent.title))
        })
        .unwrap();
        assert_eq!(
            page.sessions
                .iter()
                .map(|s| s.session_id.as_str())
                .collect::<Vec<_>>(),
            [parent.session_id.as_str(), child.session_id.as_str()]
        );
        assert_eq!(page.next_offset, None);
    }

    #[test]
    fn threads_search_finds_a_saved_title_with_a_partial_lowercase_match() {
        let home = tempfile::tempdir().unwrap();
        let home = home.path();
        let connection = open_index(home).unwrap();
        let path = home.join("istanbul.jsonl");
        let mut meta = history::create_meta(home, "mock", None, "İstanbul");
        meta.session_id = "istanbul".into();
        fs::write(
            &path,
            format!(
                "{}\n",
                serde_json::to_string(&SessionRecord::Meta(meta)).unwrap()
            ),
        )
        .unwrap();
        let session = summarize_session_with_archive_flag(&path, false).unwrap();
        assert_eq!(session.title, "İstanbul");
        upsert_summary_with_connection(&connection, &session).unwrap();
        connection
            .execute(
                "INSERT INTO index_meta VALUES('backfill_complete', '1')",
                [],
            )
            .unwrap();

        let page = history::with_test_orca_home(home, |_| {
            list_page_with_parent_context(0, 1, Some("i")).unwrap()
        });
        assert_eq!(
            page.sessions
                .iter()
                .map(|s| s.title.as_str())
                .collect::<Vec<_>>(),
            ["İstanbul"]
        );
    }

    #[test]
    fn parent_search_shows_an_unarchived_saved_agent() {
        let home = tempfile::tempdir().unwrap();
        let home = home.path();
        let connection = open_index(home).unwrap();
        let parent = write_legacy_session(home, 0);
        let child = write_session_fixture(home, 1, home, Some(&parent.session_id));
        let archived_path = home.join("archive").join(child.path.file_name().unwrap());
        fs::create_dir_all(archived_path.parent().unwrap()).unwrap();
        fs::rename(&child.path, &archived_path).unwrap();
        let archived = summarize_session_with_archive_flag(&archived_path, true).unwrap();
        upsert_summary_with_connection(&connection, &parent).unwrap();
        upsert_summary_with_connection(&connection, &archived).unwrap();
        connection
            .execute(
                "INSERT INTO index_meta VALUES('backfill_complete', '1')",
                [],
            )
            .unwrap();

        let search = || list_page_with_parent_context(0, 1, Some(&parent.title)).unwrap();
        history::with_test_orca_home(home, |_| {
            assert_eq!(search().sessions.len(), 1);
            fs::rename(&archived_path, &child.path).unwrap();
            move_path(&archived_path, &child.path, false).unwrap();

            let page = search();
            let restored = &page.sessions[1];
            assert_eq!(restored.session_id, child.session_id);
            assert_eq!(restored.path, child.path);
            assert!(!restored.archived);
        });
    }

    #[test]
    fn search_keeps_a_matching_child_when_its_parent_lookup_fails() {
        let home = tempfile::tempdir().unwrap();
        let home = home.path();
        let connection = open_index(home).unwrap();
        let parent = write_legacy_session(home, 0);
        let child = write_session_fixture(home, 1, home, Some(&parent.session_id));
        upsert_summary_with_connection(&connection, &parent).unwrap();
        upsert_summary_with_connection(&connection, &child).unwrap();

        fs::remove_file(&parent.path).unwrap();
        connection
            .execute_batch(
                "INSERT INTO index_meta VALUES('backfill_complete', '1');
                 CREATE TRIGGER fail_stale_parent_removal BEFORE DELETE ON sessions
                 WHEN OLD.session_id = 'session-00'
                 BEGIN SELECT RAISE(ABORT, 'could not remove stale parent'); END;",
            )
            .unwrap();

        let page = history::with_test_orca_home(home, |_| {
            list_page_with_parent_context(0, 1, Some(&child.title))
        })
        .expect("search should return the matching child despite the parent lookup failure");
        assert_eq!(page.sessions.len(), 1);
        assert_eq!(page.sessions[0].session_id, child.session_id);
        assert_eq!(page.next_offset, None);
    }

    #[test]
    fn a_filtered_page_does_not_reread_already_refreshed_rows() {
        let home = tempfile::tempdir().unwrap();
        let session = write_legacy_session(home.path(), 0);
        fs::write(&session.path, "not a session\n").unwrap();
        let quarantined = summarize_session_with_archive_flag(&session.path, false).unwrap();
        assert_eq!(quarantined.health, StoredSessionHealth::Quarantined);
        let connection = open_index(home.path()).unwrap();
        upsert_summary_with_connection(&connection, &quarantined).unwrap();
        connection
            .execute_batch(
                "UPDATE sessions SET summary_version = 5;
                 INSERT INTO index_meta VALUES('backfill_complete', '1');",
            )
            .unwrap();

        REFRESH_READS.with(|reads| reads.set(0));
        let page = list_page_at(home.path(), 0, 20, false, Some("different title")).unwrap();
        assert!(page.sessions.is_empty());
        assert_eq!(REFRESH_READS.with(|reads| reads.replace(0)), 1);

        let page = list_page_at(home.path(), 0, 20, false, Some("another title")).unwrap();
        assert!(page.sessions.is_empty());
        assert_eq!(REFRESH_READS.with(|reads| reads.get()), 0);
    }

    #[test]
    fn a_filtered_page_refreshes_a_bounded_batch_of_in_scope_rows() {
        let home = tempfile::tempdir().unwrap();
        let connection = open_index(home.path()).unwrap();
        for index in 0..10 {
            let mut cached = write_legacy_session(home.path(), index);
            cached.title.clear();
            cached.health = StoredSessionHealth::Quarantined;
            cached.archived = index == 0;
            cached.updated_at = DateTime::from_timestamp_millis(index as i64).unwrap();
            upsert_summary_with_connection(&connection, &cached).unwrap();
        }
        connection
            .execute_batch(
                "UPDATE sessions SET summary_version = 5;
                 INSERT INTO index_meta VALUES('backfill_complete', '1');",
            )
            .unwrap();

        REFRESH_READS.with(|reads| reads.set(0));
        let search = Some("indexed session 09");
        let first = list_page_at(home.path(), 0, 20, false, search).unwrap();
        assert_eq!(REFRESH_READS.with(|reads| reads.replace(0)), 8);
        assert!(first.sessions.is_empty());
        assert_eq!(first.next_offset, Some(0));

        let second =
            list_page_at(home.path(), first.next_offset.unwrap(), 20, false, search).unwrap();
        assert_eq!(REFRESH_READS.with(|reads| reads.replace(0)), 1);
        assert_eq!(second.sessions.len(), 1);
        assert_eq!(second.sessions[0].session_id, "session-09");
        assert_eq!(second.next_offset, None);

        let archived = list_page_at(home.path(), 0, 20, true, Some("indexed session 00")).unwrap();
        assert_eq!(REFRESH_READS.with(|reads| reads.get()), 1);
        assert_eq!(archived.sessions.len(), 1);
        assert!(archived.sessions[0].archived);
    }

    #[test]
    fn an_upgraded_index_lists_a_session_the_old_reader_quarantined() {
        let home = tempfile::tempdir().unwrap();
        let original = write_legacy_session(home.path(), 0);
        let metadata = fs::read_to_string(&original.path).unwrap();
        fs::write(
            &original.path,
            format!("{{\"type\":\"future.note\",\"ignorable\":true}}\n{metadata}"),
        )
        .unwrap();

        let connection = Connection::open(home.path().join(DATABASE_FILENAME)).unwrap();
        connection
            .execute_batch(
                "CREATE TABLE index_meta(key TEXT PRIMARY KEY, value TEXT NOT NULL);
                 INSERT INTO index_meta VALUES('schema_version', '4'), ('backfill_complete', '1');
                 CREATE TABLE sessions (
                     path TEXT PRIMARY KEY, session_id TEXT NOT NULL, archived INTEGER NOT NULL,
                     title TEXT NOT NULL, created_at_ms INTEGER NOT NULL, updated_at_ms INTEGER NOT NULL,
                     summary_json TEXT NOT NULL, health TEXT NOT NULL DEFAULT 'healthy',
                     health_issue_json TEXT, source_fingerprint TEXT, storage_identity TEXT NOT NULL DEFAULT ''
                 );",
            )
            .unwrap();
        let current = summarize_session_with_archive_flag(&original.path, false).unwrap();
        let mut old =
            unreadable_summary(&original.path, false, current.updated_at.timestamp_millis());
        old.health_issue = Some(StoredSessionHealthIssue {
            code: "malformed_record".to_owned(),
            line: Some(1),
            offset: Some(0),
            record_type: None,
        });
        old.source_fingerprint = current.source_fingerprint;
        let mut summary_json = serde_json::to_value(&old).unwrap();
        summary_json["health_issue"]
            .as_object_mut()
            .unwrap()
            .remove("record_type");
        connection
            .execute(
                "INSERT INTO sessions VALUES(?1, ?2, 0, ?3, ?4, ?4, ?5, 'quarantined', ?6, ?7, ?2)",
                params![
                    original.path.to_string_lossy(),
                    old.storage_identity,
                    old.title,
                    old.updated_at.timestamp_millis(),
                    summary_json.to_string(),
                    summary_json["health_issue"].to_string(),
                    old.source_fingerprint,
                ],
            )
            .unwrap();

        let cwd = home.path().to_str().unwrap();
        let page = list_page_filtered(home.path(), 0, 20, false, None, Some(cwd)).unwrap();
        assert_eq!(page.sessions.len(), 1);
        assert_eq!(page.sessions[0].session_id, original.session_id);
        assert_eq!(page.sessions[0].health, StoredSessionHealth::Healthy);

        // Version 5 could record a quarantine without a searchable title.
        upsert_summary_with_connection(&connection, &old).unwrap();
        connection
            .execute_batch(
                "UPDATE index_meta SET value = '5' WHERE key = 'schema_version';
                 UPDATE sessions SET summary_version = 5;",
            )
            .unwrap();
        let page = list_page_at(home.path(), 0, 20, false, Some(&original.title)).unwrap();
        assert_eq!(page.sessions.len(), 1);
        assert_eq!(page.sessions[0].session_id, original.session_id);
        assert_eq!(page.sessions[0].health, StoredSessionHealth::Healthy);
    }

    #[test]
    fn index_pages_searches_and_tracks_session_lifecycle() {
        let home = tempfile::tempdir().unwrap();
        let connection = open_index(home.path()).unwrap();
        for index in 0..45 {
            let summary = write_legacy_session(home.path(), index);
            upsert_summary_with_connection(&connection, &summary).unwrap();
        }
        connection
            .execute(
                "INSERT OR REPLACE INTO index_meta(key, value)
                 VALUES('backfill_complete', '1')",
                [],
            )
            .unwrap();

        let first = list_page_at(home.path(), 0, 20, false, None).unwrap();
        assert_eq!(first.sessions.len(), 20);
        assert_eq!(first.next_offset, Some(20));
        let second = list_page_at(home.path(), 20, 20, false, None).unwrap();
        assert_eq!(second.sessions.len(), 20);
        assert_eq!(second.next_offset, Some(40));
        let third = list_page_at(home.path(), 40, 20, false, None).unwrap();
        assert_eq!(third.sessions.len(), 5);
        assert_eq!(third.next_offset, None);

        let target = first.sessions[0].session_id.clone();
        let mut renamed = first.sessions[0].clone();
        renamed.title = "unique searchable title".to_string();
        renamed.updated_at += chrono::Duration::seconds(1);
        upsert_summary_with_connection(&connection, &renamed).unwrap();
        let search = list_page_at(home.path(), 0, 20, false, Some("searchable")).unwrap();
        assert_eq!(search.sessions.len(), 1);
        assert_eq!(search.sessions[0].session_id, target);

        let archived_path = home.path().join("archive").join(
            renamed
                .path
                .strip_prefix(home.path().join("sessions"))
                .unwrap(),
        );
        fs::create_dir_all(archived_path.parent().unwrap()).unwrap();
        fs::rename(&renamed.path, &archived_path).unwrap();
        move_path(&renamed.path, &archived_path, true).unwrap();
        assert!(
            list_page_at(home.path(), 0, 100, false, None)
                .unwrap()
                .sessions
                .iter()
                .all(|session| session.session_id != target)
        );
        assert!(
            list_page_at(home.path(), 0, 100, true, None)
                .unwrap()
                .sessions
                .iter()
                .any(|session| session.session_id == target && session.archived)
        );

        fs::remove_file(&archived_path).unwrap();
        remove_path(&archived_path).unwrap();
        assert!(
            list_page_at(home.path(), 0, 100, true, None)
                .unwrap()
                .sessions
                .iter()
                .all(|session| session.session_id != target)
        );
    }

    #[test]
    fn a_cwd_page_counts_only_sessions_in_that_cwd() {
        let home = tempfile::tempdir().unwrap();
        let connection = open_index(home.path()).unwrap();
        let mine = home.path().join("mine");
        // Another workspace's sessions are the most recent ones.
        for index in 0..30 {
            let cwd = if index < 3 { &mine } else { home.path() };
            let summary = write_legacy_session_in(home.path(), index, cwd);
            upsert_summary_with_connection(&connection, &summary).unwrap();
        }
        connection
            .execute(
                "INSERT OR REPLACE INTO index_meta(key, value)
                 VALUES('backfill_complete', '1')",
                [],
            )
            .unwrap();
        let ids = |page: &SessionSummaryPage| {
            page.sessions
                .iter()
                .map(|session| session.session_id.clone())
                .collect::<Vec<_>>()
        };

        let mine = mine.to_str().unwrap();
        let first = list_page_filtered(home.path(), 0, 2, false, None, Some(mine)).unwrap();
        assert_eq!(ids(&first), ["session-02", "session-01"]);
        assert_eq!(first.next_offset, Some(2));
        let second = list_page_filtered(home.path(), 2, 2, false, None, Some(mine)).unwrap();
        assert_eq!(ids(&second), ["session-00"]);
        assert_eq!(second.next_offset, None);
    }

    /// Session files deleted outside Orca leave rows behind until a page
    /// meets them. A page whose rows are all such leftovers neither comes
    /// back short nor ends the list: it goes on to the sessions after them.
    #[test]
    fn deleted_session_files_do_not_cut_a_page_short() {
        let home = tempfile::tempdir().unwrap();
        let connection = open_index(home.path()).unwrap();
        let mut paths = Vec::new();
        for index in 0..6 {
            let summary = write_legacy_session(home.path(), index);
            paths.push(summary.path.clone());
            upsert_summary_with_connection(&connection, &summary).unwrap();
        }
        connection
            .execute(
                "INSERT OR REPLACE INTO index_meta(key, value)
                 VALUES('backfill_complete', '1')",
                [],
            )
            .unwrap();
        // The three most recent are gone.
        for path in &paths[3..] {
            fs::remove_file(path).unwrap();
        }
        let ids = |page: &SessionSummaryPage| {
            page.sessions
                .iter()
                .map(|session| session.session_id.clone())
                .collect::<Vec<_>>()
        };

        let first = list_page_at(home.path(), 0, 2, false, None).unwrap();
        assert_eq!(ids(&first), ["session-02", "session-01"]);
        assert_eq!(first.next_offset, Some(2));
        let second = list_page_at(home.path(), 2, 2, false, None).unwrap();
        assert_eq!(ids(&second), ["session-00"]);
        assert_eq!(second.next_offset, None);
    }

    #[test]
    fn a_cwd_page_skips_a_cached_summary_that_is_not_json() {
        let home = tempfile::tempdir().unwrap();
        let connection = open_index(home.path()).unwrap();
        for index in 0..2 {
            let summary = write_legacy_session(home.path(), index);
            upsert_summary_with_connection(&connection, &summary).unwrap();
        }
        connection
            .execute(
                "UPDATE sessions SET summary_json = 'not json'
                 WHERE session_id = 'session-00'",
                [],
            )
            .unwrap();
        // A backfill would repair the row before the page is read.
        connection
            .execute(
                "INSERT OR REPLACE INTO index_meta(key, value)
                 VALUES('backfill_complete', '1')",
                [],
            )
            .unwrap();

        let cwd = home.path().to_str().unwrap();
        let page = list_page_filtered(home.path(), 0, 20, false, None, Some(cwd)).unwrap();
        assert_eq!(page.sessions.len(), 1);
        assert_eq!(page.sessions[0].session_id, "session-01");
    }

    #[test]
    fn corrupt_index_rebuilds_and_legacy_sessions_backfill() {
        let home = tempfile::tempdir().unwrap();

        fs::write(
            home.path().join(DATABASE_FILENAME),
            b"not a sqlite database",
        )
        .unwrap();
        for index in 0..25 {
            write_legacy_session(home.path(), index);
        }

        let first = list_page_at(home.path(), 0, 20, false, None).unwrap();
        assert_eq!(first.sessions.len(), 20);
        ensure_backfill_complete_at(home.path()).unwrap();
        let second = list_page_at(home.path(), 20, 20, false, None).unwrap();
        assert_eq!(second.sessions.len(), 5);
        assert!(second.backfill_complete);
    }

    #[test]
    fn malformed_session_remains_visible_as_a_quarantined_catalog_row() {
        let home = tempfile::tempdir().unwrap();
        let path = home
            .path()
            .join("sessions")
            .join("2026")
            .join("01")
            .join("01")
            .join("unreadable.jsonl");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let source = b"{\"type\":\"session.meta\",bad}\n";
        fs::write(&path, source).unwrap();

        let page = list_page_at(home.path(), 0, 20, false, None).unwrap();
        assert_eq!(page.sessions.len(), 1);
        let summary = &page.sessions[0];
        assert_eq!(summary.health, StoredSessionHealth::Quarantined);
        assert_eq!(summary.path, path);
        assert!(summary.session_id.starts_with("storage-"));
        assert_eq!(summary.session_id, summary.storage_identity);
        assert_eq!(fs::read(&summary.path).unwrap(), source);

        let connection = open_index(home.path()).unwrap();
        let health: String = connection
            .query_row(
                "SELECT health FROM sessions WHERE path = ?1",
                [path.to_string_lossy()],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(health, "quarantined");
    }

    #[test]
    fn duplicate_metadata_ids_do_not_hide_each_other_in_the_catalog() {
        let home = tempfile::tempdir().unwrap();
        let first = write_legacy_session(home.path(), 1);
        let second_path = home
            .path()
            .join("sessions")
            .join("2026")
            .join("01")
            .join("02")
            .join("duplicate.jsonl");
        fs::create_dir_all(second_path.parent().unwrap()).unwrap();
        let mut second_meta = history::create_meta(home.path(), "mock", None, "duplicate id");
        second_meta.session_id = first.session_id.clone();
        fs::write(
            &second_path,
            format!(
                "{}\n",
                serde_json::to_string(&SessionRecord::Meta(second_meta)).unwrap()
            ),
        )
        .unwrap();
        let second = summarize_session_with_archive_flag(&second_path, false).unwrap();

        let connection = open_index(home.path()).unwrap();
        upsert_summary_with_connection(&connection, &first).unwrap();
        upsert_summary_with_connection(&connection, &second).unwrap();
        connection
            .execute(
                "INSERT OR REPLACE INTO index_meta(key, value)
                 VALUES('backfill_complete', '1')",
                [],
            )
            .unwrap();

        let page = list_page_at(home.path(), 0, 20, false, None).unwrap();
        assert_eq!(
            page.sessions
                .iter()
                .filter(|summary| summary.session_id == first.session_id)
                .count(),
            2
        );
    }

    #[cfg(unix)]
    #[test]
    fn indexed_path_replaced_by_symlink_is_evicted() {
        use std::os::unix::fs::symlink;

        let home = tempfile::tempdir().unwrap();
        let summary = write_legacy_session(home.path(), 0);
        let connection = open_index(home.path()).unwrap();
        upsert_summary_with_connection(&connection, &summary).unwrap();
        connection
            .execute(
                "INSERT OR REPLACE INTO index_meta(key, value)
                 VALUES('backfill_complete', '1')",
                [],
            )
            .unwrap();

        let replacement = home.path().join("replacement.jsonl");
        fs::rename(&summary.path, &replacement).unwrap();
        symlink(&replacement, &summary.path).unwrap();

        let page = list_page_at(home.path(), 0, 20, false, None).unwrap();
        assert!(page.sessions.is_empty());
        let indexed_count = connection
            .query_row("SELECT COUNT(*) FROM sessions", [], |row| {
                row.get::<_, i64>(0)
            })
            .unwrap();
        assert_eq!(indexed_count, 0);
    }

    #[test]
    fn a_v0_5_7_session_index_database_still_reads_and_writes() {
        // Written by Orca 0.5.7 (rusqlite 0.32, SQLite 3.46) through
        // `open_index` and `upsert_summary_with_connection`: two sessions, one
        // with a Chinese title. The paths are opaque test keys, not files.
        const FIXTURE: &str = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/sqlite-v0.5.7/sessions-index.sqlite3"
        );
        type Row = (String, String, String, bool, i64, i64, String);
        fn rows(connection: &Connection) -> Vec<Row> {
            connection
                .prepare(
                    "SELECT session_id, title, path, archived, created_at_ms, updated_at_ms, health
                     FROM sessions ORDER BY created_at_ms",
                )
                .unwrap()
                .query_map([], |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                        row.get(5)?,
                        row.get(6)?,
                    ))
                })
                .unwrap()
                .collect::<Result<Vec<_>, _>>()
                .unwrap()
        }
        let english: Row = (
            "fixture-session-english".to_string(),
            "Fix the parser regression".to_string(),
            "/orca-fixture/sessions/2026/01/02/fixture-session-english.jsonl".to_string(),
            false,
            1_767_323_045_000,
            1_767_323_345_000,
            "healthy".to_string(),
        );
        let chinese: Row = (
            "fixture-session-chinese".to_string(),
            "整理发布说明".to_string(),
            "/orca-fixture/sessions/2026/01/03/fixture-session-chinese.jsonl".to_string(),
            false,
            1_767_413_106_000,
            1_767_413_406_000,
            "healthy".to_string(),
        );

        let home = tempfile::tempdir().unwrap();
        fs::copy(FIXTURE, home.path().join(DATABASE_FILENAME)).unwrap();
        let connection = open_index(home.path()).unwrap();

        assert_eq!(rows(&connection), vec![english.clone(), chinese.clone()]);
        let index_meta = connection
            .prepare("SELECT key, value FROM index_meta ORDER BY key")
            .unwrap()
            .query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert_eq!(
            index_meta,
            vec![
                ("backfill_complete".to_string(), "1".to_string()),
                ("schema_version".to_string(), "6".to_string()),
            ]
        );
        let cached: SessionSummary = serde_json::from_str(
            &connection
                .query_row(
                    "SELECT summary_json FROM sessions WHERE session_id = ?1",
                    [&chinese.0],
                    |row| row.get::<_, String>(0),
                )
                .unwrap(),
        )
        .unwrap();
        assert_eq!(cached.title, "整理发布说明");
        assert_eq!(cached.cwd, "/orca-fixture/project");
        assert_eq!(cached.model.as_deref(), Some("fixture-model"));
        assert_eq!(cached.path, Path::new(&chinese.2));
        assert_eq!(cached.health, StoredSessionHealth::Healthy);

        let mut meta = history::create_meta(
            Path::new("/orca-fixture/project"),
            "mock",
            Some("fixture-model".to_string()),
            "Review the upgraded index",
        );
        meta.session_id = "fixture-session-new".to_string();
        meta.created_at = DateTime::parse_from_rfc3339("2026-01-04T05:06:07Z")
            .unwrap()
            .with_timezone(&Utc);
        let mut added = summary_from_meta(
            Path::new("/orca-fixture/sessions/2026/01/04/fixture-session-new.jsonl"),
            meta,
            false,
        )
        .unwrap();
        added.updated_at = added.created_at + chrono::Duration::minutes(5);
        upsert_summary_with_connection(&connection, &added).unwrap();
        drop(connection);

        let reopened = open_index(home.path()).unwrap();
        assert_eq!(
            rows(&reopened),
            vec![
                english,
                chinese,
                (
                    "fixture-session-new".to_string(),
                    "Review the upgraded index".to_string(),
                    "/orca-fixture/sessions/2026/01/04/fixture-session-new.jsonl".to_string(),
                    false,
                    added.created_at.timestamp_millis(),
                    added.updated_at.timestamp_millis(),
                    "healthy".to_string(),
                ),
            ]
        );
    }

    fn write_legacy_session(home: &Path, index: usize) -> SessionSummary {
        write_legacy_session_in(home, index, home)
    }

    fn write_legacy_session_in(home: &Path, index: usize, cwd: &Path) -> SessionSummary {
        write_session_fixture(home, index, cwd, None)
    }

    fn write_session_fixture(
        home: &Path,
        index: usize,
        cwd: &Path,
        parent_id: Option<&str>,
    ) -> SessionSummary {
        let mut meta = history::create_meta(
            cwd,
            "mock",
            Some("model".to_string()),
            &format!("indexed session {index:02}"),
        );
        meta.session_id = format!("session-{index:02}");
        meta.parent_id = parent_id.map(str::to_owned);
        meta.created_at += chrono::Duration::milliseconds(index as i64);
        let path = home
            .join("sessions")
            .join("2026")
            .join("01")
            .join("01")
            .join(format!("session-{index:02}.jsonl"));
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(
            &path,
            format!(
                "{}\n",
                serde_json::to_string(&SessionRecord::Meta(meta)).unwrap()
            ),
        )
        .unwrap();
        let mut summary = summarize_session_with_archive_flag(&path, false).unwrap();
        summary.updated_at = summary.created_at;
        summary
    }
}
