use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use chrono::{DateTime, Utc};
use orca_core::approval_rules::PermissionRules;
use orca_core::approval_types::ApprovalMode;
use orca_core::config::{ActivePermissionProfile, AdditionalWorkingDirectory};
use orca_core::tool_types::truncate_output;

use super::LiveThread;
use super::assets::{self, HydrateImages};
use super::pagination::{page_thread_items, page_thread_turns, page_vec};
use super::projection::{
    conversation_records_to_thread_items, conversation_records_to_thread_turns,
    is_surface_coordinator_record, normalized_stored_messages, stored_message_to_thread_json,
};
use super::reader::{is_ignorable_search_line, iter_records};
use super::session_index::{self, SessionSummaryPage};
use super::types::{
    SessionMeta, SessionRecord, SessionSummary, SessionTranscript, SortDirection,
    StoredConversationRecord, StoredSessionHealth, StoredThreadItemPage, StoredThreadProjection,
    StoredThreadSearchDiagnostic, StoredThreadSearchHit, StoredThreadSearchPage,
    StoredThreadSummary, StoredThreadSummaryPage, StoredThreadTurnPage, ThreadListFilters,
    ThreadMetadataPatch, ThreadRelationFilter, ThreadSortKey, ThreadStore, TurnItemsView,
};
use super::writer::{
    acquire_file_lock, conversation_record_from_semantic_event, open_regular_history_file,
    read_history_lines, read_session_meta, read_transcript, read_transcript_until,
    rewrite_records_unlocked, scan_session, select_transcript_sibling, write_durable_record,
};

#[derive(Clone, Debug, Default)]
pub struct JsonlThreadStore;

pub type SessionStore = JsonlThreadStore;

impl JsonlThreadStore {
    pub(crate) fn append_surface_commit_prepared(
        &self,
        path: &Path,
        commit_id: String,
        event_count: u32,
        batch_digest: Vec<u8>,
        cursor_before: u64,
        cursor_after: u64,
        durable_revision: u64,
        batch: crate::runtime_surface::StoredSurfaceCommitBatchV1,
    ) -> io::Result<()> {
        write_durable_record(
            path,
            &SessionRecord::SurfaceCommitPrepared {
                commit_id,
                event_count,
                batch_digest,
                cursor_before,
                cursor_after,
                durable_revision,
                batch: Some(batch),
            },
        )
    }

    pub(crate) fn append_surface_commit_committed(
        &self,
        path: &Path,
        commit_id: String,
        event_count: u32,
        batch_digest: Vec<u8>,
        cursor_after: u64,
        durable_revision: u64,
    ) -> io::Result<()> {
        write_durable_record(
            path,
            &SessionRecord::SurfaceCommitCommitted {
                commit_id,
                event_count,
                batch_digest,
                cursor_after,
                durable_revision,
            },
        )
    }

    pub(crate) fn append_surface_owner_epoch(
        &self,
        path: &Path,
        owner_epoch: u64,
    ) -> io::Result<()> {
        write_durable_record(path, &SessionRecord::SurfaceOwnerEpoch { owner_epoch })
    }

    pub(crate) fn append_surface_finalize_intent(
        &self,
        path: &Path,
        finalize_intent_id: crate::runtime_surface::SurfaceFinalizeIntentId,
        expected_settlements: Vec<crate::runtime_surface::SurfaceSettlementId>,
    ) -> io::Result<()> {
        write_durable_record(
            path,
            &SessionRecord::SurfaceFinalizeIntent {
                finalize_intent_id,
                expected_settlements,
            },
        )
    }

    pub(crate) fn append_surface_settlement(
        &self,
        path: &Path,
        settlement_id: String,
        receipt_digest: Vec<u8>,
    ) -> io::Result<()> {
        write_durable_record(
            path,
            &SessionRecord::SurfaceSettlement {
                settlement_id,
                receipt_digest,
            },
        )
    }

    pub(crate) fn append_surface_shutdown_barrier(
        &self,
        path: &Path,
        barrier_id: String,
        plan_digest: Vec<u8>,
        record: crate::runtime_surface::StoredShutdownBarrierRecordV1,
    ) -> io::Result<()> {
        write_durable_record(
            path,
            &SessionRecord::SurfaceShutdownBarrier {
                barrier_id,
                plan_digest,
                record,
            },
        )
    }

    pub(crate) fn probe_surface_control_record(
        &self,
        path: &Path,
        requested_type: &str,
        requested_id: &str,
    ) -> io::Result<
        Option<(
            Vec<u8>,
            crate::runtime_surface::StoredShutdownBarrierRecordV1,
        )>,
    > {
        if !path.exists() {
            return Ok(None);
        }
        let mut found = None;
        for record in iter_records(path, HydrateImages::NotToolMessages)? {
            match record? {
                SessionRecord::SurfaceShutdownBarrier {
                    barrier_id,
                    plan_digest,
                    record,
                } if requested_type == "shutdown" && barrier_id == requested_id => {
                    found = Some((plan_digest, record));
                }
                _ => {}
            }
        }
        Ok(found)
    }

    pub(crate) fn probe_surface_finalize_intent(
        &self,
        path: &Path,
        requested_id: &crate::runtime_surface::SurfaceFinalizeIntentId,
    ) -> io::Result<Option<Vec<crate::runtime_surface::SurfaceSettlementId>>> {
        if !path.exists() {
            return Ok(None);
        }
        let mut found = None;
        for record in iter_records(path, HydrateImages::NotToolMessages)? {
            if let SessionRecord::SurfaceFinalizeIntent {
                finalize_intent_id,
                expected_settlements,
            } = record?
                && &finalize_intent_id == requested_id
            {
                found = Some(expected_settlements);
            }
        }
        Ok(found)
    }

    #[cfg(test)]
    pub(crate) fn load_surface_commit_batches(
        &self,
        path: &Path,
    ) -> io::Result<Vec<(bool, crate::runtime_surface::StoredSurfaceCommitBatchV1)>> {
        if !path.exists() {
            return Ok(Vec::new());
        }
        let mut batches = Vec::<(bool, crate::runtime_surface::StoredSurfaceCommitBatchV1)>::new();
        let mut batch_indices = HashMap::<String, usize>::new();
        for record in iter_records(path, HydrateImages::NotToolMessages)? {
            match record? {
                SessionRecord::SurfaceCommitPrepared {
                    commit_id,
                    batch: Some(batch),
                    ..
                } => {
                    if let Some(index) = batch_indices.get(&commit_id).copied() {
                        batches[index].1 = batch;
                    } else {
                        let index = batches.len();
                        batch_indices.insert(commit_id, index);
                        batches.push((false, batch));
                    }
                }
                SessionRecord::SurfaceCommitPrepared { batch: None, .. } => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "surface commit is missing its durable batch payload",
                    ));
                }
                SessionRecord::SurfaceCommitCommitted { commit_id, .. } => {
                    let Some(index) = batch_indices.get(&commit_id).copied() else {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "committed surface record has no prepared batch",
                        ));
                    };
                    batches[index].0 = true;
                }
                _ => {}
            }
        }
        Ok(batches)
    }

    pub fn list_sessions(&self, limit: usize) -> io::Result<Vec<SessionSummary>> {
        list_sessions(limit)
    }

    pub fn list_sessions_with_archived(
        &self,
        limit: usize,
        include_archived: bool,
    ) -> io::Result<Vec<SessionSummary>> {
        list_sessions_with_archived(limit, include_archived)
    }

    pub fn load_session(&self, selector: &str) -> io::Result<SessionTranscript> {
        load_session(selector)
    }

    pub fn load_session_until(
        &self,
        selector: &str,
        boundary_message_id: &str,
    ) -> io::Result<SessionTranscript> {
        load_session_until(selector, boundary_message_id)
    }

    pub fn search_sessions(
        &self,
        query: &str,
        include_archived: bool,
    ) -> io::Result<Vec<SearchHit>> {
        search_sessions(query, include_archived)
    }

    pub fn delete_session(&self, selector: &str) -> io::Result<PathBuf> {
        delete_session(selector)
    }

    pub fn archive_session(&self, selector: &str) -> io::Result<PathBuf> {
        archive_session(selector)
    }

    pub fn rename_session(&self, selector: &str, title: &str) -> io::Result<PathBuf> {
        rename_session(selector, title)
    }

    pub fn compress_session(&self, selector: &str) -> io::Result<PathBuf> {
        compress_session(selector)
    }

    /// Export portable JSONL with image bytes included. Raw transcript copies
    /// must instead travel with their sibling `.jsonl.assets` directory.
    pub fn export_session(&self, selector: &str, target: &Path) -> io::Result<()> {
        let path = resolve_session_path(selector, true)?
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "session not found"))?;
        if path == target {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "export target must differ from source",
            ));
        }
        let _lock = acquire_file_lock(&path)?;
        orca_platform::fs::atomic_write_with(
            target,
            orca_platform::fs::AtomicWritePolicy::NoFollow,
            |output| {
                for record in iter_records(&path, HydrateImages::All)?.require_metadata() {
                    let mut record = record?;
                    super::spill::omit_from_export(&mut record);
                    super::writer::write_record_line(&mut *output, &record)?;
                }
                Ok(())
            },
        )
        .map_err(io::Error::other)
    }
}

pub fn delete_session(selector: &str) -> io::Result<PathBuf> {
    let path = match resolve_session_path(selector, true)? {
        Some(path) => Some(path),
        None if !is_latest_selector(selector) => super::retention::find_pending_delete(selector)?,
        None => None,
    }
    .ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::NotFound,
            format!("no saved session matches '{selector}'"),
        )
    })?;
    let _owner = super::retention::acquire_idle_owner(&path)?;
    let _lock = acquire_file_lock(&path)?;
    super::retention::finish_delete(&path)?;
    Ok(path)
}

pub fn archive_session(selector: &str) -> io::Result<PathBuf> {
    let path = if is_latest_selector(selector) {
        latest_session_path(false)?
    } else {
        find_session_path(selector, false)?
    }
    .ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::NotFound,
            format!("no active session matches '{selector}'"),
        )
    })?;
    let relative = path.strip_prefix(sessions_dir()).unwrap_or(&path);
    move_saved_session(&path, archive_dir().join(relative), true)
}

pub(crate) fn unarchive_session(selector: &str) -> io::Result<PathBuf> {
    let archived = archive_dir();
    let mut candidates = Vec::new();
    collect_matching_paths(&archived, selector, &mut candidates)?;
    let path = candidates.into_iter().max().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::NotFound,
            format!("no archived session matches '{selector}'"),
        )
    })?;
    let relative = path
        .strip_prefix(&archived)
        .expect("candidate was found in the archive");
    move_saved_session(&path, sessions_dir().join(relative), false)
}

fn move_saved_session(path: &Path, destination: PathBuf, archived: bool) -> io::Result<PathBuf> {
    if let Some(parent) = destination.parent() {
        fs::create_dir_all(parent)?;
    }
    let _owner = super::retention::acquire_idle_owner(path)?;
    let _lock = acquire_file_lock(path)?;
    if fs::symlink_metadata(&destination).is_ok() {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            if archived {
                "archive already exists"
            } else {
                "active session already exists"
            },
        ));
    }
    let asset_dir_existed = fs::symlink_metadata(assets::directory(&destination)).is_ok();
    let publish =
        assets::copy_directory(path, &destination).and_then(|()| fs::rename(path, &destination));
    if let Err(error) = publish {
        if !asset_dir_existed {
            assets::remove_directory(&destination).map_err(|cleanup| {
                io::Error::other(format!(
                    "session move failed: {error}; asset cleanup failed: {cleanup}"
                ))
            })?;
        }
        return Err(error);
    }
    assets::remove_directory(path)?;
    #[cfg(not(test))]
    let _ = session_index::move_path(path, &destination, archived);
    Ok(destination)
}

pub fn rename_session(selector: &str, title: &str) -> io::Result<PathBuf> {
    let path = resolve_session_path(selector, true)?.ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::NotFound,
            format!("no saved session matches '{selector}'"),
        )
    })?;
    let meta = read_session_meta(&path)?;
    JsonlThreadStore::new().update_thread_metadata(
        &meta.session_id,
        ThreadMetadataPatch {
            title: Some(title.to_string()),
            ..ThreadMetadataPatch::default()
        },
    )?;
    Ok(path)
}

pub fn compress_session(selector: &str) -> io::Result<PathBuf> {
    let path = resolve_session_path(selector, true)?.ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::NotFound,
            format!("no saved session matches '{selector}'"),
        )
    })?;
    if path.extension().and_then(|ext| ext.to_str()) == Some("zst") {
        return Ok(path);
    }
    let compressed_path = path.with_extension("jsonl.zst");
    let _owner = super::retention::acquire_idle_owner(&path)?;
    let _lock = acquire_file_lock(&path)?;
    let mut records = iter_records(&path, HydrateImages::All)?;
    for record in records.by_ref() {
        record?;
    }
    if records.health != StoredSessionHealth::Healthy {
        return Err(super::writer::session_health_error(
            &path,
            records.health,
            records.issue.as_ref(),
        ));
    }
    let result = (|| {
        let input = open_regular_history_file(&path)?;
        let output = File::create(&compressed_path)?;
        if let Err(error) = zstd::stream::copy_encode(input, output, 3) {
            let _ = fs::remove_file(&compressed_path);
            return Err(io::Error::other(error));
        }
        fs::remove_file(&path)?;
        #[cfg(not(test))]
        {
            let archived = compressed_path.starts_with(archive_dir());
            let _ = session_index::move_path(&path, &compressed_path, archived);
        }
        Ok(compressed_path)
    })();
    result
}

pub(crate) fn load_thread_records(
    thread_id: &str,
) -> io::Result<(SessionMeta, Vec<StoredConversationRecord>)> {
    let path = find_session_path(thread_id, true)?.ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::NotFound,
            format!("no saved session matches '{thread_id}'"),
        )
    })?;
    let records = iter_records(&path, HydrateImages::NotToolMessages)?;
    let mut meta = None;
    let mut conversation_records = Vec::new();
    for record in records {
        let record = record?;
        if is_surface_coordinator_record(&record) {
            continue;
        }
        match record {
            SessionRecord::Meta(record_meta) => meta = Some(record_meta),
            SessionRecord::Message {
                id,
                turn_id,
                message,
            } => conversation_records.push(StoredConversationRecord {
                item_id: id,
                turn_id,
                message,
                completed_model_items: None,
            }),
            SessionRecord::SemanticEvent { event } => {
                if let Some(record) = conversation_record_from_semantic_event(&event)? {
                    conversation_records.push(record);
                }
            }
            _ => {}
        }
    }
    let meta = meta.ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("session '{thread_id}' is missing metadata"),
        )
    })?;
    Ok((meta, conversation_records))
}

pub fn list_sessions(limit: usize) -> io::Result<Vec<SessionSummary>> {
    list_sessions_with_archived(limit, false)
}

pub fn list_session_page(
    offset: usize,
    limit: usize,
    include_archived: bool,
    search_term: Option<&str>,
) -> io::Result<SessionSummaryPage> {
    session_index::list_page(offset, limit, include_archived, search_term)
}

/// A page of unarchived sessions whose working directory is exactly `cwd`.
pub fn list_session_page_in_cwd(
    offset: usize,
    limit: usize,
    cwd: &str,
) -> io::Result<SessionSummaryPage> {
    session_index::list_page_in_cwd(offset, limit, cwd)
}

pub fn list_sessions_with_archived(
    limit: usize,
    include_archived: bool,
) -> io::Result<Vec<SessionSummary>> {
    if limit == usize::MAX {
        session_index::ensure_backfill_complete()?;
    }
    Ok(list_session_page(0, limit, include_archived, None)?.sessions)
}

pub fn load_session(selector: &str) -> io::Result<SessionTranscript> {
    let path = if is_latest_selector(selector) {
        latest_session_path(false)?
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no saved sessions"))?
    } else {
        find_session_path(selector, true)?.ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                format!("no saved session matches '{selector}'"),
            )
        })?
    };

    // Resume callers also use this read for workspace and policy checks. Let
    // them see the complete source before the writer reconciles it under lock.
    let source = select_transcript_sibling(&path)?;
    read_transcript(source.as_deref().unwrap_or(&path))
}

pub(crate) fn load_session_preview(
    selector: &str,
    max_decoded_bytes: u64,
) -> io::Result<Option<SessionTranscript>> {
    let path = resolve_session_path(selector, true)?.ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::NotFound,
            format!("no saved session matches '{selector}'"),
        )
    })?;
    super::writer::read_transcript_preview(&path, max_decoded_bytes)
}

/// Like [`load_session`], but restores only the message log up to the
/// persisted conversation item id `boundary_message_id` (inclusive).
pub fn load_session_until(
    selector: &str,
    boundary_message_id: &str,
) -> io::Result<SessionTranscript> {
    let path = if is_latest_selector(selector) {
        latest_session_path(false)?
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no saved sessions"))?
    } else {
        find_session_path(selector, true)?.ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                format!("no saved session matches '{selector}'"),
            )
        })?
    };

    read_transcript_until(&path, boundary_message_id)
}

pub(crate) fn summarize_session_with_archive_flag(
    path: &Path,
    archived: bool,
) -> io::Result<SessionSummary> {
    let scan = scan_session(path)?;
    let updated_at = fs::metadata(path)
        .and_then(|metadata| metadata.modified())
        .ok()
        .map(DateTime::<Utc>::from)
        .unwrap_or_else(Utc::now);
    let meta = scan.records.iter().find_map(|record| match record {
        SessionRecord::Meta(meta) => Some(meta.clone()),
        _ => None,
    });
    // The catalog identity deliberately comes from storage rather than the
    // JSONL metadata. A damaged file may contain an absent, malformed, or
    // duplicated session id, but it must still have its own visible row.
    let storage_identity = storage_identity_for_path(path);
    let (
        session_id,
        title,
        cwd,
        provider,
        model,
        created_at,
        parent_id,
        forked,
        approval_mode,
        active_permission_profile,
        runtime_workspace_roots,
        permission_rule_count,
        additional_working_directories,
        network_domain_permissions,
    ) = match meta {
        Some(meta) => (
            meta.session_id,
            meta.title,
            meta.cwd,
            meta.provider,
            meta.model,
            meta.created_at,
            meta.parent_id,
            meta.forked,
            meta.approval_mode,
            meta.active_permission_profile,
            meta.runtime_workspace_roots,
            meta.permission_rules.rules.len(),
            meta.additional_working_directories,
            meta.network_domain_permissions,
        ),
        None => (
            storage_identity.clone(),
            path.file_name()
                .and_then(|name| name.to_str())
                .unwrap_or("Unreadable session")
                .to_string(),
            String::new(),
            "unknown".to_string(),
            None,
            updated_at,
            None,
            false,
            None,
            None,
            Vec::new(),
            0,
            Vec::new(),
            HashMap::new(),
        ),
    };

    Ok(SessionSummary {
        session_id,
        title,
        cwd,
        provider,
        model,
        created_at,
        updated_at,
        path: path.to_path_buf(),
        archived,
        parent_id,
        forked,
        approval_mode,
        active_permission_profile,
        runtime_workspace_roots,
        permission_rule_count,
        additional_working_directories,
        network_domain_permissions,
        health: scan.health,
        health_issue: scan.health_issue,
        source_fingerprint: scan.source_fingerprint,
        storage_identity,
    })
}

pub(crate) fn storage_identity_for_path(path: &Path) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(b"orca-storage-identity-v1\n");
    hasher.update(path.to_string_lossy().as_bytes());
    format!("storage-{}", orca_core::hex::lower(&hasher.finalize()))
}

pub fn search_sessions(query: &str, include_archived: bool) -> io::Result<Vec<SearchHit>> {
    let mut hits = Vec::new();
    // The in-process backend searches only the inspected prefix. Ripgrep can
    // also match raw lines past that limit, with each hit checked against the
    // bounded catalog health and its own skippable marker.
    let used_ripgrep = search_roots_with_ripgrep(query, include_archived, &mut hits)?;
    let mut seen: HashSet<(PathBuf, usize)> = hits
        .iter()
        .map(|hit| (hit.path.clone(), hit.line_number))
        .collect();

    if !used_ripgrep {
        search_root_in_process(&sessions_dir(), false, query, &mut hits, &mut seen)?;
    } else {
        search_compressed_root(&sessions_dir(), false, query, &mut hits, &mut seen)?;
    }
    if include_archived {
        if !used_ripgrep {
            search_root_in_process(&archive_dir(), true, query, &mut hits, &mut seen)?;
        } else {
            search_compressed_root(&archive_dir(), true, query, &mut hits, &mut seen)?;
        }
    }
    Ok(hits)
}

#[derive(Clone, Debug)]
pub struct SearchHit {
    pub session_id: String,
    pub title: String,
    pub archived: bool,
    pub path: PathBuf,
    pub line_number: usize,
    pub line: String,
}

const THREAD_SEARCH_TIMEOUT: Duration = Duration::from_secs(120);
const THREAD_SEARCH_MAX_JSON_LINE_BYTES: usize = 1024 * 1024;
const THREAD_SEARCH_MAX_SNIPPET_BYTES: usize = 8 * 1024;
const THREAD_SEARCH_MAX_PROCESS_HITS: usize = 4_096;

struct RipgrepSearchMatch {
    path: PathBuf,
    archived: bool,
    line_number: usize,
    line: String,
}

struct RipgrepSearchCollector {
    archive_root: PathBuf,
    matches: Vec<RipgrepSearchMatch>,
}

impl RipgrepSearchCollector {
    fn new() -> Self {
        Self {
            archive_root: archive_dir(),
            matches: Vec::new(),
        }
    }

    fn push(&mut self, line: orca_tools::process::BoundedLine<'_>) {
        if line.omitted_bytes > 0 || self.matches.len() >= THREAD_SEARCH_MAX_PROCESS_HITS {
            return;
        }
        let Ok(value) = serde_json::from_slice::<serde_json::Value>(line.bytes) else {
            return;
        };
        if value["type"].as_str() != Some("match") {
            return;
        }
        let Some(path_text) = value["data"]["path"]["text"].as_str() else {
            return;
        };
        let Some(line_number) = value["data"]["line_number"].as_u64() else {
            return;
        };
        let Some(line_text) = value["data"]["lines"]["text"].as_str() else {
            return;
        };
        if is_ignorable_search_line(line_text) {
            return;
        }
        let path = PathBuf::from(path_text);
        let (line, _) = truncate_output(
            line_text.trim_end_matches('\n').to_string(),
            THREAD_SEARCH_MAX_SNIPPET_BYTES,
        );
        self.matches.push(RipgrepSearchMatch {
            archived: path.starts_with(&self.archive_root),
            path,
            line_number: line_number as usize,
            line,
        });
    }
}

fn ripgrep_search_command(query: &str, roots: &[PathBuf]) -> Command {
    let mut command = Command::new("rg");
    command
        .arg("--no-config")
        .arg("--json")
        .arg("--fixed-strings")
        .arg("--glob")
        .arg("*.jsonl")
        .arg(format!("--regexp={query}"))
        .arg("--")
        .args(roots)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    command
}

fn search_roots_with_ripgrep(
    query: &str,
    include_archived: bool,
    hits: &mut Vec<SearchHit>,
) -> io::Result<bool> {
    let mut roots = Vec::new();
    if sessions_dir().exists() {
        roots.push(sessions_dir());
    }
    if include_archived && archive_dir().exists() {
        roots.push(archive_dir());
    }
    if roots.is_empty() {
        return Ok(true);
    }

    let mut command = ripgrep_search_command(query, &roots);
    orca_tools::process::prepare_non_interactive_command(&mut command);
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let (child, process_job, _receipt) =
        match orca_tools::process::spawn_user_trusted(command, "thread-store:search", &cwd) {
            Ok(spawned) => spawned,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(error) => return Err(error),
        };
    let output = orca_tools::process::wait_for_child_stdout_lines_with_timeout(
        child,
        process_job,
        THREAD_SEARCH_TIMEOUT,
        THREAD_SEARCH_MAX_JSON_LINE_BYTES,
        RipgrepSearchCollector::new(),
        |collector, line| {
            collector.push(line);
            Ok(())
        },
    )?;

    if output.timed_out {
        return Err(io::Error::new(
            io::ErrorKind::TimedOut,
            format!(
                "thread search timed out after {}s",
                THREAD_SEARCH_TIMEOUT.as_secs()
            ),
        ));
    }

    if !output.status.success() && output.status.code() != Some(1) {
        return Ok(false);
    }

    for matched in output.value.matches {
        push_search_hit(
            &matched.path,
            matched.archived,
            matched.line_number,
            matched.line,
            hits,
        );
    }

    Ok(true)
}

fn search_root_in_process(
    root: &Path,
    archived: bool,
    query: &str,
    hits: &mut Vec<SearchHit>,
    seen: &mut HashSet<(PathBuf, usize)>,
) -> io::Result<()> {
    if !root.exists() {
        return Ok(());
    }
    collect_session_files(root, &mut |path| {
        if let Ok(lines) = read_history_lines(path) {
            push_matching_lines(path, archived, query, &lines, hits, seen);
        }
    })
}

fn search_compressed_root(
    root: &Path,
    archived: bool,
    query: &str,
    hits: &mut Vec<SearchHit>,
    seen: &mut HashSet<(PathBuf, usize)>,
) -> io::Result<()> {
    if !root.exists() {
        return Ok(());
    }
    collect_session_files(root, &mut |path| {
        if path.extension().and_then(|ext| ext.to_str()) != Some("zst") {
            return;
        }
        if let Ok(lines) = read_history_lines(path) {
            push_matching_lines(path, archived, query, &lines, hits, seen);
        }
    })
}

fn push_matching_lines(
    path: &Path,
    archived: bool,
    query: &str,
    lines: &[Option<String>],
    hits: &mut Vec<SearchHit>,
    seen: &mut HashSet<(PathBuf, usize)>,
) {
    for (index, line) in lines.iter().enumerate() {
        let line_number = index + 1;
        if let Some(line) = line
            && line.contains(query)
            && seen.insert((path.to_path_buf(), line_number))
        {
            push_search_hit(path, archived, line_number, line.clone(), hits);
        }
    }
}

fn push_search_hit(
    path: &Path,
    archived: bool,
    line_number: usize,
    line: String,
    hits: &mut Vec<SearchHit>,
) {
    // A bounded index scan may be incomplete without making its prefix
    // unusable for search or turning a large transcript into a corrupt one.
    if let Ok(summary) = summarize_session_with_archive_flag(path, archived) {
        if summary.health.blocks_mutation() {
            return;
        }
        hits.push(SearchHit {
            session_id: summary.session_id,
            title: summary.title,
            archived,
            path: path.to_path_buf(),
            line_number,
            line,
        });
    }
}

pub(crate) fn find_session_path(
    selector: &str,
    include_archived: bool,
) -> io::Result<Option<PathBuf>> {
    #[cfg(not(test))]
    if let Ok(Some(path)) = session_index::find_path(selector, include_archived)
        && path.exists()
    {
        return Ok(Some(path));
    }
    let mut candidates: Vec<PathBuf> = Vec::new();
    collect_matching_paths(&sessions_dir(), selector, &mut candidates)?;
    if include_archived {
        collect_matching_paths(&archive_dir(), selector, &mut candidates)?;
    }

    if candidates.is_empty() {
        return Ok(None);
    }

    candidates.sort_by(|a, b| b.cmp(a));
    Ok(Some(candidates.into_iter().next().unwrap()))
}

pub(crate) fn resolve_session_path(
    selector: &str,
    include_archived: bool,
) -> io::Result<Option<PathBuf>> {
    if is_latest_selector(selector) {
        return latest_session_path(include_archived);
    }
    find_session_path(selector, include_archived)
}

fn collect_matching_paths(
    root: &Path,
    selector: &str,
    candidates: &mut Vec<PathBuf>,
) -> io::Result<()> {
    if is_latest_selector(selector) {
        return Ok(());
    }
    if !root.exists() {
        return Ok(());
    }
    collect_session_files(root, &mut |path| {
        let Some(file_name) = path.file_name().and_then(|name| name.to_str()) else {
            return;
        };
        // A quarantined transcript may not have a trusted or parseable
        // metadata session id. Its picker row therefore uses the
        // storage-derived identity. Keep that selector usable even when the
        // rebuildable SQLite catalog is unavailable or still backfilling.
        if file_name.contains(selector) || storage_identity_for_path(path) == selector {
            candidates.push(path.to_path_buf());
        }
    })
}

pub(crate) fn is_latest_selector(selector: &str) -> bool {
    matches!(selector, "latest" | "last")
}

/// The most recently updated conversation, which is what `latest` and
/// `last` name. The threads subagents and workflow children ran in are
/// skipped: they are often written after the conversation that started them.
fn latest_session_path(include_archived: bool) -> io::Result<Option<PathBuf>> {
    let mut offset = 0;
    loop {
        let page = list_session_page(offset, 32, include_archived, None)?;
        if let Some(session) = page
            .sessions
            .iter()
            .find(|session| !session.is_child_thread())
        {
            return Ok(Some(session.path.clone()));
        }
        match page.next_offset {
            Some(next) if next > offset => offset = next,
            _ => return Ok(None),
        }
    }
}

pub(crate) fn collect_session_files(dir: &Path, on_file: &mut dyn FnMut(&Path)) -> io::Result<()> {
    collect_history_files(dir, false, on_file)
}

pub(super) fn collect_pending_deletions(
    dir: &Path,
    on_file: &mut dyn FnMut(&Path),
) -> io::Result<()> {
    collect_history_files(dir, true, on_file)
}

fn collect_history_files(
    dir: &Path,
    pending: bool,
    on_file: &mut dyn FnMut(&Path),
) -> io::Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let file_type = entry.file_type()?;
        let path = entry.path();
        if file_type.is_dir()
            && !entry
                .file_name()
                .to_string_lossy()
                .ends_with(".jsonl.assets")
        {
            collect_history_files(&path, pending, on_file)?;
        } else if file_type.is_file()
            && if pending {
                super::retention::original_path(&path).is_some_and(|path| is_history_file(&path))
            } else {
                is_history_file(&path)
            }
        {
            on_file(&path);
        }
    }
    Ok(())
}

pub(crate) fn is_regular_history_file(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|metadata| metadata.file_type().is_file())
        && is_history_file(path)
}

fn is_history_file(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
        return false;
    };
    name.ends_with(".jsonl") || name.ends_with(".jsonl.zst")
}

pub(crate) fn sessions_dir() -> PathBuf {
    orca_home().join("sessions")
}

pub(crate) fn archive_dir() -> PathBuf {
    orca_home().join("archive")
}

pub(crate) fn orca_home() -> PathBuf {
    orca_core::home::orca_home().unwrap_or_else(|| std::env::temp_dir().join("orca"))
}

impl ThreadStore for JsonlThreadStore {
    fn create_live_thread(
        &self,
        cwd: &Path,
        provider: &str,
        model: Option<String>,
        prompt: &str,
    ) -> io::Result<LiveThread> {
        let meta = self.create_meta(cwd, provider, model, prompt);
        let thread_id = meta.session_id.clone();
        let writer = self.start_writer_from_meta(meta)?;
        Ok(LiveThread { thread_id, writer })
    }

    fn create_live_thread_with_permissions(
        &self,
        cwd: &Path,
        provider: &str,
        model: Option<String>,
        prompt: &str,
        active_permission_profile: Option<ActivePermissionProfile>,
        approval_mode: ApprovalMode,
        permission_rules: PermissionRules,
        additional_working_directories: Vec<AdditionalWorkingDirectory>,
    ) -> io::Result<LiveThread> {
        let meta = self.create_meta_with_permissions(
            cwd,
            provider,
            model,
            prompt,
            active_permission_profile,
            approval_mode,
            permission_rules,
            additional_working_directories,
        );
        let thread_id = meta.session_id.clone();
        let writer = self.start_writer_from_meta(meta)?;
        Ok(LiveThread { thread_id, writer })
    }

    fn update_thread_metadata(
        &self,
        thread_id: &str,
        patch: ThreadMetadataPatch,
    ) -> io::Result<SessionSummary> {
        if patch.title.is_none()
            && patch.approval_mode.is_none()
            && patch.active_permission_profile.is_none()
            && !patch.clear_active_permission_profile
            && patch.runtime_workspace_roots.is_none()
            && patch.permission_rules.is_none()
            && patch.additional_working_directories.is_none()
            && patch.metadata_writable_directories.is_none()
            && patch.network_domain_permissions.is_none()
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "thread metadata patch did not include any supported fields",
            ));
        }
        let path = find_session_path(thread_id, true)?.ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                format!("no saved session matches '{thread_id}'"),
            )
        })?;
        let _lock = acquire_file_lock(&path)?;
        let records = iter_records(&path, HydrateImages::All)?
            .require_metadata()
            .preserve_whitespace();
        let mut patched = false;
        let records = records.map(|record| {
            let mut record = record?;
            if !patched && let SessionRecord::Meta(meta) = &mut record {
                if let Some(title) = &patch.title {
                    meta.title = title.clone();
                    patched = true;
                }
                if let Some(approval_mode) = patch.approval_mode {
                    meta.approval_mode = Some(approval_mode);
                    patched = true;
                }
                if patch.clear_active_permission_profile {
                    meta.active_permission_profile = None;
                    patched = true;
                } else if let Some(active_permission_profile) = &patch.active_permission_profile {
                    meta.active_permission_profile = Some(active_permission_profile.clone());
                    patched = true;
                }
                if let Some(runtime_workspace_roots) = &patch.runtime_workspace_roots {
                    meta.runtime_workspace_roots = runtime_workspace_roots.clone();
                    patched = true;
                }
                if let Some(permission_rules) = &patch.permission_rules {
                    meta.permission_rules = permission_rules.clone();
                    patched = true;
                }
                if let Some(additional_working_directories) = &patch.additional_working_directories
                {
                    meta.additional_working_directories = additional_working_directories.clone();
                    patched = true;
                }
                if let Some(metadata_writable_directories) = &patch.metadata_writable_directories {
                    meta.metadata_writable_directories = metadata_writable_directories.clone();
                    patched = true;
                }
                if let Some(network_domain_permissions) = &patch.network_domain_permissions {
                    meta.network_domain_permissions = network_domain_permissions.clone();
                    patched = true;
                }
            }
            Ok(record)
        });
        rewrite_records_unlocked(&path, records)?;
        let summary = summarize_session_with_archive_flag(&path, path.starts_with(archive_dir()))?;
        #[cfg(not(test))]
        let _ = session_index::upsert_summary(&summary);
        Ok(summary)
    }

    fn read_thread(
        &self,
        thread_id: &str,
        include_messages: bool,
        include_turns: bool,
    ) -> io::Result<StoredThreadProjection> {
        let path = find_session_path(thread_id, true)?.ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                format!("no saved session matches '{thread_id}'"),
            )
        })?;
        // Project the same persisted health that catalog/search callers see.
        // `load_thread_records` still rescans before reading the records, so a
        // source that changes after this summary cannot be resumed silently.
        let summary = summarize_session_with_archive_flag(&path, path.starts_with(archive_dir()))?;
        let (meta, conversation_records) = load_thread_records(thread_id)?;
        let stored_messages = normalized_stored_messages(&conversation_records);
        let projected_messages = if include_messages {
            stored_messages
                .iter()
                .map(stored_message_to_thread_json)
                .collect()
        } else {
            Vec::new()
        };
        let turns = if include_turns {
            conversation_records_to_thread_turns(
                &meta.session_id,
                &conversation_records,
                usize::MAX,
                TurnItemsView::Full,
            )?
        } else {
            Vec::new()
        };
        Ok(StoredThreadProjection {
            thread_id: meta.session_id,
            title: meta.title,
            cwd: meta.cwd,
            health: summary.health,
            health_issue: summary.health_issue,
            source_fingerprint: summary.source_fingerprint,
            storage_identity: summary.storage_identity,
            runtime_workspace_roots: meta.runtime_workspace_roots,
            active_permission_profile: meta.active_permission_profile,
            additional_working_directories: meta.additional_working_directories,
            metadata_writable_directories: meta.metadata_writable_directories,
            network_domain_permissions: meta.network_domain_permissions,
            message_count: stored_messages.len(),
            messages: projected_messages,
            turns,
        })
    }

    fn list_threads(
        &self,
        cursor: Option<&str>,
        limit: usize,
        filters: ThreadListFilters,
        sort_key: ThreadSortKey,
        sort_direction: SortDirection,
        search_term: Option<&str>,
    ) -> io::Result<StoredThreadSummaryPage> {
        let mut summaries = self
            .list_sessions_with_archived(usize::MAX, filters.archived)?
            .into_iter()
            .map(StoredThreadSummary::from)
            .collect::<Vec<_>>();
        let all_summaries = summaries.clone();
        summaries
            .retain(|summary| thread_summary_matches_filters(summary, &filters, &all_summaries));
        if let Some(search_term) = search_term.filter(|term| !term.is_empty()) {
            summaries.retain(|summary| thread_summary_matches(summary, search_term));
        }
        sort_thread_summaries(&mut summaries, sort_key);
        if sort_direction == SortDirection::Asc {
            summaries.reverse();
        }
        let (data, next_cursor, backwards_cursor) = page_vec(summaries, cursor, limit);
        Ok(StoredThreadSummaryPage {
            data,
            next_cursor,
            backwards_cursor,
        })
    }

    fn search_threads(
        &self,
        query: &str,
        cursor: Option<&str>,
        limit: usize,
        include_archived: bool,
        sort_key: ThreadSortKey,
        sort_direction: SortDirection,
    ) -> io::Result<StoredThreadSearchPage> {
        // The catalog is the source of truth for health. Search backends may
        // skip a corrupt file before they can construct a text hit, so collect
        // diagnostics independently from matching snippets.
        let catalog = self.list_sessions_with_archived(usize::MAX, include_archived)?;
        let mut diagnostic_identities = HashSet::new();
        let mut diagnostics = catalog
            .iter()
            .filter(|summary| summary.health != StoredSessionHealth::Healthy)
            .filter_map(|summary| {
                diagnostic_identities
                    .insert(summary.storage_identity.clone())
                    .then(|| StoredThreadSearchDiagnostic {
                        storage_identity: summary.storage_identity.clone(),
                        health: summary.health,
                        issue: summary.health_issue.clone(),
                    })
            })
            .collect::<Vec<_>>();
        let mut hits = Vec::new();
        // A search worker failure must not make one bad transcript erase
        // healthy results or the catalog diagnostics already collected above.
        let raw_hits = self
            .search_sessions(query, include_archived)
            .unwrap_or_default();
        for hit in raw_hits {
            let archived = hit.archived;
            let snippet = hit.line.clone();
            match summarize_session_with_archive_flag(&hit.path, archived) {
                Ok(summary) => {
                    if summary.health != StoredSessionHealth::Healthy
                        && diagnostic_identities.insert(summary.storage_identity.clone())
                    {
                        diagnostics.push(StoredThreadSearchDiagnostic {
                            storage_identity: summary.storage_identity.clone(),
                            health: summary.health,
                            issue: summary.health_issue.clone(),
                        });
                    }
                    hits.push(StoredThreadSearchHit {
                        thread: StoredThreadSummary::from(summary),
                        snippet,
                    });
                }
                Err(_) => {
                    if diagnostic_identities.insert(hit.session_id.clone()) {
                        diagnostics.push(StoredThreadSearchDiagnostic {
                            storage_identity: hit.session_id.clone(),
                            health: StoredSessionHealth::Quarantined,
                            issue: None,
                        });
                    }
                }
            }
        }
        sort_thread_search_hits(&mut hits, sort_key);
        if sort_direction == SortDirection::Asc {
            hits.reverse();
        }
        let (data, next_cursor, backwards_cursor) = page_vec(hits, cursor, limit);
        Ok(StoredThreadSearchPage {
            data,
            next_cursor,
            backwards_cursor,
            diagnostics,
        })
    }

    fn list_thread_turns(
        &self,
        thread_id: &str,
        cursor: Option<&str>,
        limit: usize,
        sort_direction: SortDirection,
        items_view: TurnItemsView,
    ) -> io::Result<StoredThreadTurnPage> {
        let (meta, records) = load_thread_records(thread_id)?;
        Ok(page_thread_turns(
            conversation_records_to_thread_turns(
                &meta.session_id,
                &records,
                usize::MAX,
                items_view,
            )?,
            cursor,
            limit,
            sort_direction,
        ))
    }

    fn list_thread_items(
        &self,
        thread_id: &str,
        turn_id: Option<&str>,
        cursor: Option<&str>,
        limit: usize,
        sort_direction: SortDirection,
    ) -> io::Result<StoredThreadItemPage> {
        let (meta, records) = load_thread_records(thread_id)?;
        Ok(page_thread_items(
            conversation_records_to_thread_items(&meta.session_id, &records, turn_id, usize::MAX)?,
            cursor,
            limit,
            sort_direction,
        ))
    }
}

pub(crate) fn thread_summary_matches(summary: &StoredThreadSummary, search_term: &str) -> bool {
    summary.title.contains(search_term)
        || summary.cwd.contains(search_term)
        || summary.provider.contains(search_term)
        || summary
            .model
            .as_deref()
            .is_some_and(|model| model.contains(search_term))
}

pub(crate) fn thread_summary_matches_filters(
    summary: &StoredThreadSummary,
    filters: &ThreadListFilters,
    all_summaries: &[StoredThreadSummary],
) -> bool {
    if summary.archived != filters.archived {
        return false;
    }
    if let Some(model_providers) = &filters.model_providers {
        if !model_providers.is_empty()
            && !model_providers
                .iter()
                .any(|provider| provider == &summary.provider)
        {
            return false;
        }
    }
    if let Some(model_names) = &filters.model_names {
        if !model_names.is_empty()
            && !summary
                .model
                .as_ref()
                .is_some_and(|model| model_names.iter().any(|expected| expected == model))
        {
            return false;
        }
    }
    if !filters.cwd_filters.is_empty() && !filters.cwd_filters.iter().any(|cwd| cwd == &summary.cwd)
    {
        return false;
    }
    match &filters.relation {
        Some(ThreadRelationFilter::DirectChildrenOf(parent_id)) => {
            summary.parent_id.as_deref() == Some(parent_id.as_str())
        }
        Some(ThreadRelationFilter::DescendantsOf(ancestor_id)) => {
            thread_descends_from(summary, ancestor_id, all_summaries)
        }
        None => true,
    }
}

fn thread_descends_from(
    summary: &StoredThreadSummary,
    ancestor_id: &str,
    all_summaries: &[StoredThreadSummary],
) -> bool {
    let mut next_parent = summary.parent_id.as_deref();
    while let Some(parent_id) = next_parent {
        if parent_id == ancestor_id {
            return true;
        }
        next_parent = all_summaries
            .iter()
            .find(|candidate| candidate.thread_id == parent_id)
            .and_then(|candidate| candidate.parent_id.as_deref());
    }
    false
}

pub(crate) fn sort_thread_summaries(
    summaries: &mut [StoredThreadSummary],
    sort_key: ThreadSortKey,
) {
    summaries.sort_by(|a, b| match sort_key {
        ThreadSortKey::CreatedAt => b
            .created_at
            .cmp(&a.created_at)
            .then_with(|| b.updated_at.cmp(&a.updated_at)),
        ThreadSortKey::UpdatedAt | ThreadSortKey::RecencyAt => b
            .updated_at
            .cmp(&a.updated_at)
            .then_with(|| b.created_at.cmp(&a.created_at)),
    });
}

pub(crate) fn sort_thread_search_hits(hits: &mut [StoredThreadSearchHit], sort_key: ThreadSortKey) {
    hits.sort_by(|a, b| match sort_key {
        ThreadSortKey::CreatedAt => b
            .thread
            .created_at
            .cmp(&a.thread.created_at)
            .then_with(|| b.thread.updated_at.cmp(&a.thread.updated_at)),
        ThreadSortKey::UpdatedAt | ThreadSortKey::RecencyAt => b
            .thread
            .updated_at
            .cmp(&a.thread.updated_at)
            .then_with(|| b.thread.created_at.cmp(&a.thread.created_at)),
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn surface_commit_loader_recovers_large_log_within_bounded_time() {
        use std::io::{BufWriter, Write};
        use std::time::{Duration, Instant};

        const COMMIT_COUNT: usize = 25_000;
        const MAX_RECOVERY_TIME: Duration = Duration::from_secs(5);

        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("surface.jsonl");
        let file = File::create(&path).unwrap();
        let mut writer = BufWriter::new(file);
        let digest = vec![0_u8; 32];
        let batch = serde_json::json!({
            "version": 1,
            "cursor_before": {
                "thread_id": "00000000-0000-7000-8000-000000000001",
                "incarnation": "00000000-0000-7000-8000-000000000002",
                "next_seq": 0,
                "source_revision": { "Recorded": { "durable_revision": 1 } }
            },
            "cursor_after": {
                "thread_id": "00000000-0000-7000-8000-000000000001",
                "incarnation": "00000000-0000-7000-8000-000000000002",
                "next_seq": 1,
                "source_revision": { "Recorded": { "durable_revision": 2 } }
            },
            "commit_class": {
                "Recorded": {
                    "thread_owner_epoch": 1,
                    "durable_revision": 2,
                    "commit_id": "00000000-0000-7000-8000-000000000003"
                }
            },
            "event_count": 1,
            "batch_digest": digest,
            "events": []
        });

        for index in 0..COMMIT_COUNT {
            let commit_id = format!("commit-{index:05}");
            serde_json::to_writer(
                &mut writer,
                &serde_json::json!({
                    "type": "runtime.surface_commit.prepared",
                    "commit_id": commit_id,
                    "event_count": 1,
                    "batch_digest": digest,
                    "cursor_before": index,
                    "cursor_after": index + 1,
                    "durable_revision": index + 1,
                    "batch": &batch
                }),
            )
            .unwrap();
            writer.write_all(b"\n").unwrap();
            serde_json::to_writer(
                &mut writer,
                &serde_json::json!({
                    "type": "runtime.surface_commit.committed",
                    "commit_id": commit_id,
                    "event_count": 1,
                    "batch_digest": digest,
                    "cursor_after": index + 1,
                    "durable_revision": index + 1
                }),
            )
            .unwrap();
            writer.write_all(b"\n").unwrap();
        }
        writer.flush().unwrap();

        let started = Instant::now();
        let recovered = JsonlThreadStore
            .load_surface_commit_batches(&path)
            .expect("load large surface commit log");
        let elapsed = started.elapsed();

        assert_eq!(recovered.len(), COMMIT_COUNT);
        assert!(
            elapsed <= MAX_RECOVERY_TIME,
            "surface commit recovery took {elapsed:?}, expected at most {MAX_RECOVERY_TIME:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn session_discovery_ignores_non_regular_history_entries() {
        use std::ffi::CString;
        use std::os::unix::fs::symlink;

        let root = tempfile::tempdir().unwrap();
        let regular = root.path().join("regular.jsonl");
        fs::write(&regular, b"{}\n").unwrap();

        let fifo = root.path().join("blocked.jsonl");
        let fifo_path = CString::new(fifo.as_os_str().as_encoded_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(fifo_path.as_ptr(), 0o600) }, 0);

        let symlink_path = root.path().join("linked.jsonl");
        symlink(&regular, &symlink_path).unwrap();

        let mut discovered = Vec::new();
        collect_session_files(root.path(), &mut |path| {
            discovered.push(path.to_path_buf());
        })
        .unwrap();
        discovered.sort();

        assert_eq!(discovered, vec![regular]);
    }

    fn match_line(path: &Path, line_text: &str, line_number: usize) -> Vec<u8> {
        serde_json::to_vec(&serde_json::json!({
            "type": "match",
            "data": {
                "path": { "text": path.display().to_string() },
                "line_number": line_number,
                "lines": { "text": line_text },
            }
        }))
        .expect("match json")
    }

    #[test]
    fn an_empty_query_does_not_match_a_skipped_record() {
        let home = tempfile::tempdir().unwrap();
        crate::history::with_test_orca_home(home.path(), |_| {
            let root = sessions_dir();
            fs::create_dir_all(&root).unwrap();
            let path = root.join("compat.jsonl");
            let meta = serde_json::to_string(&SessionRecord::Meta(crate::history::create_meta(
                home.path(),
                "mock",
                None,
                "searchable session",
            )))
            .unwrap();
            let skipped = r#"{"type":"future.note","ignorable":true}"#;
            let message = r#"{"type":"conversation.message","message":{"role":"user","content":"after skipped record"}}"#;
            let lines = [meta.as_str(), "", skipped, message];
            fs::write(&path, format!("{}\n", lines.join("\n"))).unwrap();

            let mut hits = Vec::new();
            search_root_in_process(&root, false, "", &mut hits, &mut HashSet::new()).unwrap();
            assert_eq!(
                hits.iter().map(|hit| hit.line_number).collect::<Vec<_>>(),
                [1, 2, 4]
            );

            let mut collector = RipgrepSearchCollector::new();
            for (index, line) in lines.iter().enumerate() {
                let frame = match_line(&path, line, index + 1);
                collector.push(orca_tools::process::BoundedLine {
                    bytes: &frame,
                    observed_bytes: frame.len(),
                    omitted_bytes: 0,
                });
            }
            assert_eq!(
                collector
                    .matches
                    .iter()
                    .map(|hit| hit.line_number)
                    .collect::<Vec<_>>(),
                [1, 2, 4]
            );
        });
    }

    #[test]
    fn ripgrep_search_collector_bounds_snippets_and_hit_count() {
        let path = sessions_dir().join("thread.jsonl");
        let mut collector = RipgrepSearchCollector::new();
        let large = match_line(&path, &format!("needle {}", "x".repeat(32 * 1024)), 1);
        collector.push(orca_tools::process::BoundedLine {
            bytes: &large,
            observed_bytes: large.len(),
            omitted_bytes: 0,
        });

        assert_eq!(collector.matches.len(), 1);
        assert!(collector.matches[0].line.len() <= THREAD_SEARCH_MAX_SNIPPET_BYTES);
        assert!(
            collector.matches[0]
                .line
                .contains("tool output micro-compacted")
        );

        let small = match_line(&path, "needle", 2);
        for _ in 0..THREAD_SEARCH_MAX_PROCESS_HITS {
            collector.push(orca_tools::process::BoundedLine {
                bytes: &small,
                observed_bytes: small.len(),
                omitted_bytes: 0,
            });
        }
        assert_eq!(collector.matches.len(), THREAD_SEARCH_MAX_PROCESS_HITS);
    }

    #[test]
    fn ripgrep_search_collector_rejects_truncated_json_frames() {
        let mut collector = RipgrepSearchCollector::new();
        collector.push(orca_tools::process::BoundedLine {
            bytes: br#"{"type":"match""#,
            observed_bytes: THREAD_SEARCH_MAX_JSON_LINE_BYTES + 1,
            omitted_bytes: 1,
        });

        assert!(collector.matches.is_empty());
    }

    fn record_searchable_session(workspace: &Path, text: &str) -> String {
        let store = JsonlThreadStore::new();
        let mut session = store
            .create_live_thread(workspace, "mock", None, "search transcript")
            .expect("create transcript");
        let session_id = session.thread_id().to_string();
        session
            .writer_mut()
            .enter_turn(orca_core::thread_identity::TurnId::new());
        session
            .writer_mut()
            .append_message(&orca_core::conversation::Message::user(text.to_string()))
            .expect("write searchable message");
        session.complete("success").expect("complete transcript");
        session_id
    }

    #[test]
    fn session_search_passes_the_query_and_roots_as_values() {
        let roots = [PathBuf::from("sessions"), PathBuf::from("archived")];
        let command = ripgrep_search_command("-> Result", &roots);

        assert_eq!(
            command.get_args().collect::<Vec<_>>(),
            [
                "--no-config",
                "--json",
                "--fixed-strings",
                "--glob",
                "*.jsonl",
                "--regexp=-> Result",
                "--",
                "sessions",
                "archived",
            ]
            .map(std::ffi::OsStr::new),
        );
    }

    #[test]
    fn a_session_search_for_text_starting_with_a_dash_finds_it() {
        let home = tempfile::tempdir().expect("temporary Orca home");
        crate::history::with_test_orca_home(home.path(), |home| {
            let session_id = record_searchable_session(home, "-> Result");

            let hits = search_sessions("-> Result", false).expect("search for text");
            assert_eq!(hits.len(), 1);
            assert_eq!(hits[0].session_id, session_id);
        });
    }

    #[test]
    fn a_session_search_for_an_rg_option_name_is_literal() {
        let home = tempfile::tempdir().expect("temporary Orca home");
        crate::history::with_test_orca_home(home.path(), |home| {
            let session_id = record_searchable_session(home, "see --help for details");
            record_searchable_session(home, "see the help page for details");

            let hits = search_sessions("--help", false).expect("search for text");
            assert_eq!(hits.len(), 1);
            assert_eq!(hits[0].session_id, session_id);
        });
    }

    #[test]
    fn thread_search_returns_healthy_hits_and_quarantine_diagnostics_together() {
        let home = tempfile::tempdir().expect("temporary Orca home");
        crate::history::with_test_orca_home(home.path(), |home| {
            let store = JsonlThreadStore::new();
            let mut healthy = store
                .create_live_thread(home, "mock", None, "healthy search transcript")
                .expect("create healthy transcript");
            let healthy_id = healthy.thread_id().to_string();
            healthy
                .writer_mut()
                .enter_turn(orca_core::thread_identity::TurnId::new());
            healthy
                .writer_mut()
                .append_message(&orca_core::conversation::Message::user(
                    "needle in healthy transcript".to_string(),
                ))
                .expect("write searchable message");
            healthy
                .complete("success")
                .expect("complete healthy transcript");

            let corrupt_path = sessions_dir()
                .join("2026")
                .join("01")
                .join("01")
                .join("corrupt.jsonl");
            fs::create_dir_all(corrupt_path.parent().expect("corrupt parent"))
                .expect("create corrupt parent");
            fs::write(
                &corrupt_path,
                b"{\"type\":\"session.meta\",\"title\":\"needle\",bad}\n",
            )
            .expect("write corrupt transcript");

            let page = store
                .search_threads(
                    "needle",
                    None,
                    20,
                    false,
                    ThreadSortKey::UpdatedAt,
                    SortDirection::Desc,
                )
                .expect("search must isolate corrupt session");
            assert!(
                page.data
                    .iter()
                    .any(|hit| hit.thread.thread_id == healthy_id)
            );
            assert!(page.diagnostics.iter().any(|diagnostic| {
                diagnostic.health == StoredSessionHealth::Quarantined
                    && diagnostic.storage_identity.starts_with("storage-")
            }));
        });
    }

    #[test]
    fn storage_identity_fallback_keeps_quarantined_sessions_manageable_without_index() {
        let home = tempfile::tempdir().expect("temporary Orca home");
        crate::history::with_test_orca_home(home.path(), |_| {
            let corrupt_path = sessions_dir()
                .join("2026")
                .join("01")
                .join("01")
                .join("corrupt.jsonl");
            fs::create_dir_all(corrupt_path.parent().expect("corrupt parent"))
                .expect("create corrupt parent");
            fs::write(&corrupt_path, b"{\"type\":\"session.meta\",bad}\n")
                .expect("write corrupt transcript");

            let storage_identity = storage_identity_for_path(&corrupt_path);
            assert_eq!(
                find_session_path(&storage_identity, false).expect("resolve storage selector"),
                Some(corrupt_path.clone())
            );
            assert!(
                load_session(&storage_identity).is_err(),
                "resume/fork's shared transcript loader must reject quarantine"
            );
            assert!(
                rename_session(&storage_identity, "should not rename").is_err(),
                "metadata rewrites must reject quarantine"
            );
            assert_eq!(
                fs::read(&corrupt_path).expect("read untouched source"),
                b"{\"type\":\"session.meta\",bad}\n"
            );

            let archived = archive_session(&storage_identity).expect("archive corrupt source");
            let archived_identity = storage_identity_for_path(&archived);
            assert_eq!(unarchive_session(&archived_identity).unwrap(), corrupt_path);
            assert!(!archived.exists());
            assert_eq!(
                fs::read(&corrupt_path).unwrap(),
                b"{\"type\":\"session.meta\",bad}\n"
            );
            let archived = archive_session(&storage_identity).unwrap();
            assert_eq!(
                delete_session(&archived_identity).expect("delete corrupt source"),
                archived
            );
        });
    }

    #[test]
    fn the_storage_identity_of_a_path_is_stable() {
        // Selectors name a session by this identity, so it must not change
        // from one release to the next.
        assert_eq!(
            storage_identity_for_path(Path::new("/orca/pin/workspace")),
            "storage-791c488b9fb032cf020e1261bd3b0de10f6a36d201332f3b90f4cd8011c24a10"
        );
    }
}
