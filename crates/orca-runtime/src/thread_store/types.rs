use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use orca_core::approval_rules::PermissionRules;
use orca_core::approval_types::ApprovalMode;
use orca_core::config::{
    ActivePermissionProfile, AdditionalWorkingDirectory, PermissionProfileNetworkAccess,
};
use orca_core::conversation::{
    ImageInput, Message, NestedInstructionSource, NestedInstructionVersion, RawToolCall,
};
use orca_core::cost_types::UsageTotals;
use orca_core::event_schema::EventEnvelope;
use orca_core::plan_types::PlanItem;
use orca_core::thread_identity::{ConversationItemId, TurnId};
use orca_core::thread_item_projection::{CompletedModelItem, CompletedModelResponse};
use orca_core::tool_types::{
    McpToolLoad, ToolInvocationStarted, ToolOutputSpill, ToolResultKind, ToolStatus, ToolTerminal,
    ToolTerminalSource,
};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;

use super::LiveThread;
use crate::history::{CompactionRecord, ContextSummaryRecord};

/// Health of a persisted session transcript as observed by the bounded
/// storage scanner. This is deliberately separate from live runtime/session
/// health: it describes the bytes on disk, not an active actor connection.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum StoredSessionHealth {
    #[default]
    Healthy,
    RecoverableTail,
    Quarantined,
    InspectionLimited,
    NewerVersion,
}

impl StoredSessionHealth {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Healthy => "healthy",
            Self::RecoverableTail => "recoverable_tail",
            Self::Quarantined => "quarantined",
            Self::InspectionLimited => "inspection_limited",
            Self::NewerVersion => "newer_version",
        }
    }

    pub fn is_readable(self) -> bool {
        matches!(self, Self::Healthy | Self::RecoverableTail)
    }

    pub fn blocks_mutation(self) -> bool {
        // A partial inspection is not proof of corruption. Resume performs
        // its own complete streaming validation before allowing mutation.
        matches!(self, Self::Quarantined | Self::NewerVersion)
    }
}

/// Safe, bounded evidence explaining a non-healthy transcript classification.
/// The scanner never stores raw malformed bytes or process diagnostics here.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct StoredSessionHealthIssue {
    pub code: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub offset: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub record_type: Option<String>,
}

/// Durable identity for a thread that executes a subagent task.
///
/// This is intentionally metadata rather than an in-memory UI hint: opening
/// the child transcript in a fresh process must reconstruct the same role,
/// depth and parent task registry before the first turn can run.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct StoredAgentScope {
    pub root_thread_id: String,
    pub depth: u32,
    pub subagent_type: orca_core::subagent_types::SubagentType,
    pub task_id: String,
    pub task_registry_session_id: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct SessionMeta {
    pub schema_version: u32,
    pub session_id: String,
    pub cwd: String,
    pub provider: String,
    pub model: Option<String>,
    pub title: String,
    pub created_at: DateTime<Utc>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_scope: Option<StoredAgentScope>,
    #[serde(default)]
    pub forked: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approval_mode: Option<ApprovalMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_permission_profile: Option<ActivePermissionProfile>,
    #[serde(default)]
    pub runtime_workspace_roots: Vec<PathBuf>,
    #[serde(default)]
    pub permission_rules: PermissionRules,
    #[serde(default)]
    pub additional_working_directories: Vec<AdditionalWorkingDirectory>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub metadata_writable_directories: Vec<PathBuf>,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub network_domain_permissions: HashMap<String, PermissionProfileNetworkAccess>,
    /// Fields written by newer versions are carried through transcript rewrites.
    #[serde(flatten)]
    pub additional_fields: serde_json::Map<String, Value>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct SessionSummary {
    pub session_id: String,
    pub title: String,
    pub cwd: String,
    pub provider: String,
    pub model: Option<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub path: PathBuf,
    pub archived: bool,
    pub parent_id: Option<String>,
    pub forked: bool,
    pub approval_mode: Option<ApprovalMode>,
    pub active_permission_profile: Option<ActivePermissionProfile>,
    pub runtime_workspace_roots: Vec<PathBuf>,
    pub permission_rule_count: usize,
    pub additional_working_directories: Vec<AdditionalWorkingDirectory>,
    pub network_domain_permissions: HashMap<String, PermissionProfileNetworkAccess>,
    #[serde(default)]
    pub health: StoredSessionHealth,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub health_issue: Option<StoredSessionHealthIssue>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_fingerprint: Option<String>,
    /// Storage-derived catalog identity, independent from JSONL metadata. It
    /// is the only selector trusted for an unreadable session.
    #[serde(default)]
    pub storage_identity: String,
}

impl SessionSummary {
    /// Reads the existing marker from the saved transcript, including compressed transcripts.
    pub fn is_scheduled_run(&self) -> io::Result<bool> {
        super::retention::has_scheduled_run_marker(&self.path)
    }

    /// Classifies a saved child from the records before and including its first turn record.
    pub fn is_scheduled_run_for_catalog(&self) -> io::Result<bool> {
        super::writer::catalog_scheduled_run(super::writer::open_history_reader(&self.path)?)
    }

    /// A thread a subagent or workflow child ran in: it records the thread
    /// that started it, and unlike a fork it is not a conversation of its
    /// own to resume.
    pub fn is_child_thread(&self) -> bool {
        self.parent_id.is_some() && !self.forked
    }
}

#[derive(Clone, Debug)]
pub struct TranscriptDelivery {
    pub message: usize,
    pub delivery: crate::schedules::delivery::PresentedDelivery,
}

#[derive(Clone, Debug)]
pub struct SessionTranscript {
    pub meta: SessionMeta,
    pub messages: Vec<Message>,
    pub deliveries: Vec<TranscriptDelivery>,
    pub repeat_tool_streak: Option<orca_core::conversation::RepeatToolStreak>,
    pub compactions: Vec<CompactionRecord>,
    pub summaries: Vec<ContextSummaryRecord>,
    pub usage: Option<UsageTotals>,
    pub plan: Option<(Option<String>, Vec<PlanItem>)>,
    pub completion_status: Option<String>,
    pub completion_error: Option<String>,
    pub next_event_seq: u64,
    pub semantic_events: Vec<EventEnvelope>,
    pub path: PathBuf,
    pub nested_instructions: Vec<NestedInstructionVersion>,
    pub written_instruction_sources: Vec<PathBuf>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub(crate) struct ManualCompactionSnapshotRecord {
    pub snapshot_id: String,
    pub operation_id: crate::runtime_surface::SurfaceOperationId,
    pub strategy: String,
    pub compacted_at: DateTime<Utc>,
    pub before_messages: usize,
    pub messages: Vec<StoredMessage>,
    pub rolling_summary: Option<String>,
    pub summary_state: orca_core::conversation::SummaryState,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub nested_instructions: Vec<NestedInstructionVersion>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub written_instruction_sources: Vec<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repeat_tool_streak: Option<orca_core::conversation::RepeatToolStreak>,
}

#[derive(Clone, Debug)]
pub(crate) struct ManualCompactionDurableSnapshot {
    pub operation_id: crate::runtime_surface::SurfaceOperationId,
    pub strategy: String,
    pub before_messages: usize,
    pub conversation: orca_core::conversation::Conversation,
}

/// Write `"ignorable": true` on a new record type only when older Orca versions
/// can safely skip it. Other new types require a newer Orca to open the session.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(tag = "type")]
pub(crate) enum SessionRecord {
    #[serde(rename = "session.meta")]
    Meta(SessionMeta),
    #[serde(rename = "conversation.message")]
    Message {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<ConversationItemId>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        turn_id: Option<TurnId>,
        message: StoredMessage,
    },
    #[serde(rename = "session.completed")]
    Completed {
        status: String,
        completed_at: DateTime<Utc>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
    #[serde(rename = "background_task.provider_response")]
    BackgroundTaskProviderResponse {
        task_id: String,
        status: String,
        completed_at: DateTime<Utc>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        usage: Option<UsageTotals>,
    },
    #[serde(rename = "context.collapsed")]
    ContextCollapsed(CompactionRecord),
    #[serde(rename = "context.summary")]
    ContextSummary(ContextSummaryRecord),
    #[serde(rename = "context.manual_compaction_snapshot")]
    ManualCompactionSnapshot(ManualCompactionSnapshotRecord),
    #[serde(rename = "session.usage")]
    Usage(UsageTotals),
    #[serde(rename = "session.usage_baseline")]
    UsageBaseline(UsageTotals),
    #[serde(rename = "event.sequence.reserved")]
    EventSequenceReserved { next_seq: u64 },
    #[serde(rename = "event.semantic")]
    SemanticEvent { event: EventEnvelope },
    #[serde(rename = "runtime.surface_commit.prepared")]
    SurfaceCommitPrepared {
        commit_id: String,
        event_count: u32,
        batch_digest: Vec<u8>,
        cursor_before: u64,
        cursor_after: u64,
        durable_revision: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        batch: Option<crate::runtime_surface::StoredSurfaceCommitBatchV1>,
    },
    #[serde(rename = "runtime.surface_commit.committed")]
    SurfaceCommitCommitted {
        commit_id: String,
        event_count: u32,
        batch_digest: Vec<u8>,
        cursor_after: u64,
        durable_revision: u64,
    },
    #[serde(rename = "runtime.surface_owner_epoch")]
    SurfaceOwnerEpoch { owner_epoch: u64 },
    #[serde(rename = "runtime.surface_finalize_intent")]
    SurfaceFinalizeIntent {
        finalize_intent_id: crate::runtime_surface::SurfaceFinalizeIntentId,
        expected_settlements: Vec<crate::runtime_surface::SurfaceSettlementId>,
    },
    #[serde(rename = "runtime.surface_settlement")]
    SurfaceSettlement {
        settlement_id: String,
        receipt_digest: Vec<u8>,
    },
    #[serde(rename = "runtime.surface_shutdown_barrier")]
    SurfaceShutdownBarrier {
        barrier_id: String,
        plan_digest: Vec<u8>,
        record: crate::runtime_surface::StoredShutdownBarrierRecordV1,
    },
    #[serde(rename = "runtime.prompt_queue.snapshot")]
    PromptQueueSnapshot(crate::prompt_queue::PromptQueueSnapshot),
    #[serde(rename = "runtime.alarms.snapshot")]
    AlarmsSnapshot(crate::alarms::AlarmsRecord),
    #[serde(rename = "runtime.schedules.snapshot")]
    SchedulesSnapshot(crate::schedules::SchedulesRecord),
    #[serde(rename = "runtime.scheduled_run.marker")]
    ScheduledRunMarker {
        ignorable: bool,
        version: u32,
        owner_session: String,
        task_id: String,
        run_id: String,
        due_at_ms: i64,
    },
    #[serde(rename = "runtime.delivery.presented")]
    DeliveryPresented {
        ignorable: bool,
        version: u32,
        id: String,
        kind: String,
        label: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        run_session: Option<String>,
        at_ms: i64,
        item: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        surface_seq: Option<u64>,
    },
    #[serde(rename = "plan.state")]
    PlanState {
        explanation: Option<String>,
        plan: Vec<PlanItem>,
    },
    /// Typed soft-landing checkpoint written when a session stops against a
    /// resumable terminal (for example `budget_exhausted`). It records the
    /// durable boundary a continuation should resume from and the budget
    /// consumed up to that point; it is audit data, not execution state.
    #[serde(rename = "session.checkpoint")]
    Checkpoint(SessionCheckpointRecord),
    #[serde(rename = "provider.prompt_cache_checkpoint")]
    PromptCacheCheckpoint(SessionPromptCacheCheckpointRecord),
    /// Audit record for the file state captured at the end of a turn. It never
    /// contributes conversation messages; `/rewind` joins it with the
    /// transcript through `at_message_id`.
    #[serde(rename = "session.snapshot")]
    FileSnapshot(FileSnapshotRecord),
    /// Conversation rewind marker. Folding the transcript applies its kept
    /// counts so a resumed session sees the effective (rewound) history.
    #[serde(rename = "session.rewind")]
    SessionRewind(SessionRewindRecord),
    /// Retention watermark: snapshot ordinals up to and including this one have
    /// been evicted from the rewind store. Audit-only; never folded into the
    /// conversation.
    #[serde(rename = "session.snapshot_retention")]
    SnapshotRetention(SnapshotRetentionRecord),
    /// The original JSONL bytes of a record the reader can skip.
    #[serde(skip)]
    Ignorable(Vec<u8>),
    /// Serde fallback so new types are recognized from this enum's own tags.
    #[serde(other, skip_serializing)]
    Unrecognized,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct SessionCheckpointRecord {
    pub session_id: String,
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    pub budget_consumed: UsageTotals,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_committed_message_id: Option<String>,
    pub resumable: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_plan: Option<String>,
    pub recorded_at: DateTime<Utc>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub(crate) struct SessionPromptCacheCheckpointRecord {
    pub turn_id: TurnId,
    pub checkpoint: orca_provider::prompt_cache::PromptCacheCheckpoint,
    pub recorded_at: DateTime<Utc>,
}

/// Content-addressed reference to one pre-image blob stored under
/// `$ORCA_HOME/rewind/sessions/<session_id>/objects`.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct BlobRef {
    pub sha256: String,
    pub size: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<u32>,
    #[serde(default = "default_blob_encoding")]
    pub encoding: String,
}

fn default_blob_encoding() -> String {
    "raw".into()
}

/// Per-file state captured by a `session.snapshot` record. `pre` is the
/// state before the first write of the turn (`None` = the file did not exist,
/// i.e. a tombstone); `post_sha256` is the content digest after the last
/// successful write.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct SnapshotFileEntry {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pre: Option<BlobRef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub post_sha256: Option<String>,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize)]
pub struct SnapshotChangeStats {
    #[serde(default)]
    pub files: u32,
    #[serde(default)]
    pub insertions: u64,
    #[serde(default)]
    pub deletions: u64,
    #[serde(default)]
    pub omitted: bool,
}

/// One `session.snapshot` record: the durable, per-turn file checkpoint used
/// by `/rewind` to restore workspace files.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct FileSnapshotRecord {
    #[serde(default = "default_rewind_schema_version")]
    pub schema_version: u32,
    pub snapshot_id: String,
    pub session_id: String,
    pub at_message_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_id: Option<String>,
    pub ordinal: u32,
    pub root: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_fingerprint: Option<String>,
    #[serde(default)]
    pub complete: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start_digest: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub end_digest: Option<String>,
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub files: std::collections::BTreeMap<String, SnapshotFileEntry>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub created_directories: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub change_stats: Option<SnapshotChangeStats>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub untracked: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub limitations: Vec<String>,
    pub recorded_at: DateTime<Utc>,
}

fn default_rewind_schema_version() -> u32 {
    1
}

/// Conversation-only rewind payload stored inside a `session.rewind` record.
/// v1 only writes `kind: "truncate"`; the summarize kinds are reserved.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct ConversationRewindRecord {
    /// `"truncate"` (v1); `"summarize_from"`/`"summarize_up_to"` are reserved.
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary_usage: Option<UsageTotals>,
}

/// Files restored by a rewind that also restored workspace state.
#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize)]
pub struct RewindFilesSummary {
    #[serde(default)]
    pub restored: u32,
    #[serde(default)]
    pub deleted: u32,
    #[serde(default)]
    pub skipped: u32,
}

/// One `session.rewind` record: the durable conversation cut applied when a
/// transcript is folded. The kept counts are authoritative; `at_message_id`
/// is used by the UI and for consistency checks.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct SessionRewindRecord {
    #[serde(default = "default_rewind_schema_version")]
    pub schema_version: u32,
    pub session_id: String,
    pub rewind_id: String,
    pub at_message_id: String,
    pub kept_messages: u32,
    pub kept_compactions: u32,
    pub kept_summaries: u32,
    /// Messages removed from the front by `summarize_up_to` (0 for every other
    /// kind, and for records written before this field existed).
    #[serde(default)]
    pub dropped_messages: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conversation: Option<ConversationRewindRecord>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub files: Option<RewindFilesSummary>,
    pub recorded_at: DateTime<Utc>,
}

/// Retention watermark written by the rewind store: snapshots with
/// `ordinal <= evicted_through_ordinal` are no longer restorable (they stay in
/// the log as audit evidence). Audit-only for the transcript fold.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct SnapshotRetentionRecord {
    #[serde(default = "default_rewind_schema_version")]
    pub schema_version: u32,
    pub session_id: String,
    pub evicted_through_ordinal: u32,
    pub recorded_at: DateTime<Utc>,
}

#[derive(Clone, Debug)]
pub(crate) struct StoredConversationRecord {
    pub(crate) item_id: Option<ConversationItemId>,
    pub(crate) turn_id: Option<TurnId>,
    pub(crate) message: StoredMessage,
    pub(crate) completed_model_items: Option<Vec<CompletedModelItem>>,
}

impl StoredConversationRecord {
    pub(crate) fn legacy(message: StoredMessage) -> Self {
        Self {
            item_id: None,
            turn_id: None,
            message,
            completed_model_items: None,
        }
    }

    pub(crate) fn identified(
        item_id: ConversationItemId,
        turn_id: TurnId,
        message: StoredMessage,
    ) -> Self {
        Self {
            item_id: Some(item_id),
            turn_id: Some(turn_id),
            message,
            completed_model_items: None,
        }
    }

    pub(crate) fn completed_model_response(response: &CompletedModelResponse) -> Self {
        Self {
            item_id: Some(response.conversation_item_id().clone()),
            turn_id: Some(response.turn_id().clone()),
            message: StoredMessage::from(&response.assistant_message()),
            completed_model_items: Some(response.completed_items()),
        }
    }

    pub(crate) fn as_session_record(&self) -> SessionRecord {
        SessionRecord::Message {
            id: self.item_id.clone(),
            turn_id: self.turn_id.clone(),
            message: self.message.clone(),
        }
    }
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "snake_case", tag = "role")]
pub(crate) enum StoredMessage {
    System {
        content: String,
        #[serde(default)]
        pinned: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        nested_instruction: Option<Box<NestedInstructionSource>>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        context_fragments: Vec<orca_core::conversation::ContextFragmentChange>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        system_prompt: Option<Box<orca_core::conversation::SystemPromptRecord>>,
    },
    User {
        content: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        images: Vec<ImageInput>,
        #[serde(default)]
        pinned: bool,
    },
    Assistant {
        content: Option<String>,
        reasoning_content: Option<String>,
        tool_calls: Vec<RawToolCall>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cut_short: Option<orca_core::conversation::CutShort>,
        #[serde(default)]
        pinned: bool,
    },
    Tool {
        tool_call_id: String,
        content: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        images: Vec<ImageInput>,
        #[serde(flatten)]
        terminal: StoredToolTerminal,
        #[serde(default)]
        pinned: bool,
    },
}

#[derive(Clone, Debug, Default)]
pub(crate) struct StoredToolTerminal {
    terminal: Option<ToolTerminal>,
}

impl StoredToolTerminal {
    pub(crate) fn from_terminal(terminal: Option<&ToolTerminal>) -> Self {
        Self {
            terminal: terminal.cloned(),
        }
    }

    pub(crate) fn terminal(&self) -> Option<ToolTerminal> {
        self.terminal.clone()
    }

    pub(crate) fn terminal_ref(&self) -> Option<&ToolTerminal> {
        self.terminal.as_ref()
    }

    pub(crate) fn take_spill(&mut self) -> Option<Box<ToolOutputSpill>> {
        self.terminal.as_mut()?.spill.take()
    }

    pub(crate) fn error_mut(&mut self) -> Option<&mut String> {
        self.terminal.as_mut()?.error.as_mut()
    }
}

#[derive(Clone, Debug, Default, Deserialize)]
struct StoredToolTerminalWire {
    #[serde(default)]
    status: Option<ToolStatus>,
    #[serde(default)]
    error: Option<String>,
    #[serde(default)]
    exit_code: Option<i32>,
    #[serde(default)]
    truncated: bool,
    #[serde(default)]
    kind: Option<ToolResultKind>,
    #[serde(default)]
    terminal_source: Option<ToolTerminalSource>,
    #[serde(default)]
    invocation_started: Option<ToolInvocationStarted>,
    #[serde(default)]
    spill: Option<Box<ToolOutputSpill>>,
    #[serde(default)]
    mcp_tool_load: Option<McpToolLoad>,
}

impl StoredToolTerminalWire {
    fn into_terminal(self) -> Result<Option<ToolTerminal>, String> {
        if let Some(status) = self.status {
            return ToolTerminal::try_from_parts(
                status,
                self.error,
                self.exit_code,
                self.truncated,
                self.kind,
                self.terminal_source.unwrap_or_default(),
                self.invocation_started.unwrap_or_default(),
            )
            .map(|mut terminal| {
                terminal.spill = self.spill;
                terminal.mcp_tool_load = self.mcp_tool_load;
                Some(terminal)
            });
        }
        if self.kind.is_some()
            || self.terminal_source.is_some()
            || self.invocation_started.is_some()
            || self.spill.is_some()
            || self.mcp_tool_load.is_some()
        {
            return Err(
                "stored tool terminal kind/source/start metadata requires status".to_string(),
            );
        }
        if self.error.is_none() && self.exit_code.is_none() && !self.truncated {
            return Ok(None);
        }
        ToolTerminal::try_from_parts(
            ToolStatus::Indeterminate,
            self.error,
            self.exit_code,
            self.truncated,
            Some(ToolResultKind::Indeterminate),
            ToolTerminalSource::CompatibilityRepair,
            ToolInvocationStarted::Unknown,
        )
        .map(Some)
    }
}

pub(crate) fn validate_stored_tool_terminal_fields(message: &Value) -> Option<Result<(), String>> {
    let fields = [
        "status",
        "error",
        "exit_code",
        "truncated",
        "kind",
        "terminal_source",
        "invocation_started",
        "spill",
        "mcp_tool_load",
    ];
    let object = message.as_object()?;
    if !fields.iter().any(|field| object.contains_key(*field)) {
        return None;
    }
    Some(
        serde_json::from_value::<StoredToolTerminalWire>(message.clone())
            .map_err(|error| error.to_string())
            .and_then(|wire| wire.into_terminal().map(|_| ())),
    )
}

impl Serialize for StoredToolTerminal {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        use serde::ser::SerializeMap;

        let mut map = serializer.serialize_map(None)?;
        if let Some(terminal) = &self.terminal {
            map.serialize_entry("status", &terminal.status)?;
            if let Some(error) = &terminal.error {
                map.serialize_entry("error", error)?;
            }
            if let Some(exit_code) = terminal.exit_code {
                map.serialize_entry("exit_code", &exit_code)?;
            }
            if terminal.truncated {
                map.serialize_entry("truncated", &true)?;
            }
            map.serialize_entry("kind", &terminal.kind)?;
            if let Some(spill) = &terminal.spill {
                map.serialize_entry("spill", spill)?;
            }
            if terminal.source != ToolTerminalSource::Observed {
                map.serialize_entry("terminal_source", &terminal.source)?;
            }
            if terminal.started != ToolInvocationStarted::Unknown {
                map.serialize_entry("invocation_started", &terminal.started)?;
            }
            if let Some(load) = &terminal.mcp_tool_load {
                map.serialize_entry("mcp_tool_load", load)?;
            }
        }
        map.end()
    }
}

fn deserialize_prompt_metadata<'de, D>(
    deserializer: D,
) -> Result<Option<Box<orca_core::conversation::SystemPromptRecord>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let raw = serde_json::Value::deserialize(deserializer)?;
    Ok(serde_json::from_value(raw).ok())
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case", tag = "role")]
enum StoredMessageWire {
    System {
        content: String,
        #[serde(default)]
        pinned: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        nested_instruction: Option<Box<NestedInstructionSource>>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        context_fragments: Vec<orca_core::conversation::ContextFragmentChange>,
        #[serde(default, deserialize_with = "deserialize_prompt_metadata")]
        system_prompt: Option<Box<orca_core::conversation::SystemPromptRecord>>,
    },
    User {
        content: String,
        #[serde(default)]
        images: Vec<ImageInput>,
        #[serde(default)]
        pinned: bool,
    },
    Assistant {
        content: Option<String>,
        reasoning_content: Option<String>,
        tool_calls: Vec<RawToolCall>,
        #[serde(default)]
        cut_short: Option<orca_core::conversation::CutShort>,
        #[serde(default)]
        pinned: bool,
    },
    Tool {
        tool_call_id: String,
        content: String,
        #[serde(default)]
        images: Vec<ImageInput>,
        #[serde(flatten)]
        terminal: StoredToolTerminalWire,
        #[serde(default)]
        pinned: bool,
    },
}

impl<'de> Deserialize<'de> for StoredMessage {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        match StoredMessageWire::deserialize(deserializer)? {
            StoredMessageWire::System {
                content,
                pinned,
                nested_instruction,
                context_fragments,
                system_prompt,
            } => Ok(Self::System {
                content,
                pinned,
                nested_instruction,
                context_fragments,
                system_prompt,
            }),
            StoredMessageWire::User {
                content,
                images,
                pinned,
            } => Ok(Self::User {
                content,
                images,
                pinned,
            }),
            StoredMessageWire::Assistant {
                content,
                reasoning_content,
                tool_calls,
                cut_short,
                pinned,
            } => Ok(Self::Assistant {
                content,
                reasoning_content,
                tool_calls,
                cut_short,
                pinned,
            }),
            StoredMessageWire::Tool {
                tool_call_id,
                content,
                images,
                terminal,
                pinned,
            } => {
                let terminal = terminal.into_terminal().map_err(serde::de::Error::custom)?;
                Ok(Self::Tool {
                    tool_call_id,
                    content,
                    images,
                    terminal: StoredToolTerminal { terminal },
                    pinned,
                })
            }
        }
    }
}

impl From<&Message> for StoredMessage {
    fn from(message: &Message) -> Self {
        match message {
            Message::System {
                content,
                pinned,
                context_fragments,
                system_prompt,
            } => Self::System {
                content: content.clone(),
                pinned: *pinned,
                nested_instruction: None,
                context_fragments: context_fragments.clone(),
                system_prompt: system_prompt.clone(),
            },
            Message::User {
                content,
                images,
                pinned,
            } => Self::User {
                content: content.clone(),
                images: images.clone(),
                pinned: *pinned,
            },
            Message::Assistant {
                content,
                reasoning_content,
                tool_calls,
                cut_short,
                pinned,
            } => Self::Assistant {
                content: content.clone(),
                reasoning_content: reasoning_content.clone(),
                tool_calls: tool_calls.clone(),
                cut_short: *cut_short,
                pinned: *pinned,
            },
            Message::Tool {
                tool_call_id,
                content,
                images,
                terminal,
                pinned,
            } => Self::Tool {
                tool_call_id: tool_call_id.clone(),
                content: content.clone(),
                images: images.clone(),
                terminal: StoredToolTerminal::from_terminal(terminal.as_ref()),
                pinned: *pinned,
            },
        }
    }
}

impl From<StoredMessage> for Message {
    fn from(message: StoredMessage) -> Self {
        match message {
            StoredMessage::System {
                content,
                pinned,
                nested_instruction,
                context_fragments,
                system_prompt,
            } => Self::System {
                content: match nested_instruction {
                    Some(identity) => {
                        crate::instructions::render_nested_record(&identity, &content)
                    }
                    None => content,
                },
                pinned,
                context_fragments,
                system_prompt,
            },
            StoredMessage::User {
                content,
                images,
                pinned,
            } => Self::User {
                content,
                images,
                pinned,
            },
            StoredMessage::Assistant {
                content,
                reasoning_content,
                tool_calls,
                cut_short,
                pinned,
            } => Self::Assistant {
                content,
                reasoning_content,
                tool_calls,
                cut_short,
                pinned,
            },
            StoredMessage::Tool {
                tool_call_id,
                content,
                images,
                terminal,
                pinned,
            } => Self::Tool {
                tool_call_id,
                content,
                images,
                terminal: terminal.terminal(),
                pinned,
            },
        }
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ThreadMetadataPatch {
    pub title: Option<String>,
    pub active_permission_profile: Option<ActivePermissionProfile>,
    pub clear_active_permission_profile: bool,
    pub approval_mode: Option<ApprovalMode>,
    pub runtime_workspace_roots: Option<Vec<PathBuf>>,
    pub permission_rules: Option<PermissionRules>,
    pub additional_working_directories: Option<Vec<AdditionalWorkingDirectory>>,
    pub metadata_writable_directories: Option<Vec<PathBuf>>,
    pub network_domain_permissions: Option<HashMap<String, PermissionProfileNetworkAccess>>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct StoredThreadProjection {
    pub thread_id: String,
    pub title: String,
    pub cwd: String,
    pub health: StoredSessionHealth,
    pub health_issue: Option<StoredSessionHealthIssue>,
    pub source_fingerprint: Option<String>,
    pub storage_identity: String,
    pub runtime_workspace_roots: Vec<PathBuf>,
    pub active_permission_profile: Option<ActivePermissionProfile>,
    pub additional_working_directories: Vec<AdditionalWorkingDirectory>,
    pub metadata_writable_directories: Vec<PathBuf>,
    pub network_domain_permissions: HashMap<String, PermissionProfileNetworkAccess>,
    pub message_count: usize,
    pub messages: Vec<Value>,
    pub turns: Vec<StoredThreadTurn>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct StoredThreadSearchHit {
    pub thread: StoredThreadSummary,
    pub snippet: String,
}

#[derive(Clone, Debug, PartialEq)]
pub struct StoredThreadTurn {
    pub thread_id: String,
    pub turn_id: String,
    pub index: usize,
    pub role: String,
    pub items_view: TurnItemsView,
    pub items: Vec<Value>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct StoredThreadItem {
    pub thread_id: String,
    pub turn_id: String,
    pub item_id: String,
    pub index: usize,
    pub item: Value,
}

#[derive(Clone, Debug, PartialEq)]
pub struct StoredThreadTurnPage {
    pub data: Vec<StoredThreadTurn>,
    pub next_cursor: Option<String>,
    pub backwards_cursor: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct StoredThreadItemPage {
    pub data: Vec<StoredThreadItem>,
    pub next_cursor: Option<String>,
    pub backwards_cursor: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct StoredThreadSummaryPage {
    pub data: Vec<StoredThreadSummary>,
    pub next_cursor: Option<String>,
    pub backwards_cursor: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct StoredThreadSearchPage {
    pub data: Vec<StoredThreadSearchHit>,
    pub next_cursor: Option<String>,
    pub backwards_cursor: Option<String>,
    pub diagnostics: Vec<StoredThreadSearchDiagnostic>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct StoredThreadSearchDiagnostic {
    pub storage_identity: String,
    pub health: StoredSessionHealth,
    pub issue: Option<StoredSessionHealthIssue>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SortDirection {
    Asc,
    Desc,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ThreadSortKey {
    CreatedAt,
    UpdatedAt,
    RecencyAt,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ThreadListFilters {
    pub archived: bool,
    pub model_providers: Option<Vec<String>>,
    pub model_names: Option<Vec<String>>,
    pub cwd_filters: Vec<String>,
    pub relation: Option<ThreadRelationFilter>,
}

impl ThreadListFilters {
    pub fn active() -> Self {
        Self::default()
    }

    pub fn archived() -> Self {
        Self {
            archived: true,
            ..Self::default()
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ThreadRelationFilter {
    DirectChildrenOf(String),
    DescendantsOf(String),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TurnItemsView {
    NotLoaded,
    Summary,
    Full,
}

#[derive(Clone, Debug, PartialEq)]
pub struct StoredThreadSummary {
    pub thread_id: String,
    pub title: String,
    pub cwd: String,
    pub provider: String,
    pub model: Option<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub archived: bool,
    pub parent_id: Option<String>,
    pub forked: bool,
    pub approval_mode: Option<ApprovalMode>,
    pub active_permission_profile: Option<ActivePermissionProfile>,
    pub permission_rule_count: usize,
    pub runtime_workspace_roots: Vec<PathBuf>,
    pub additional_working_directories: Vec<AdditionalWorkingDirectory>,
    pub network_domain_permissions: HashMap<String, PermissionProfileNetworkAccess>,
    pub health: StoredSessionHealth,
    pub health_issue: Option<StoredSessionHealthIssue>,
    pub source_fingerprint: Option<String>,
    pub storage_identity: String,
}

pub trait ThreadStore {
    fn create_live_thread(
        &self,
        cwd: &Path,
        provider: &str,
        model: Option<String>,
        prompt: &str,
    ) -> io::Result<LiveThread>;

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
    ) -> io::Result<LiveThread>;

    fn update_thread_metadata(
        &self,
        thread_id: &str,
        patch: ThreadMetadataPatch,
    ) -> io::Result<SessionSummary>;

    fn read_thread(
        &self,
        thread_id: &str,
        include_messages: bool,
        include_turns: bool,
    ) -> io::Result<StoredThreadProjection>;

    fn list_threads(
        &self,
        cursor: Option<&str>,
        limit: usize,
        filters: ThreadListFilters,
        sort_key: ThreadSortKey,
        sort_direction: SortDirection,
        search_term: Option<&str>,
    ) -> io::Result<StoredThreadSummaryPage>;

    fn search_threads(
        &self,
        query: &str,
        cursor: Option<&str>,
        limit: usize,
        include_archived: bool,
        sort_key: ThreadSortKey,
        sort_direction: SortDirection,
    ) -> io::Result<StoredThreadSearchPage>;

    fn list_thread_turns(
        &self,
        thread_id: &str,
        cursor: Option<&str>,
        limit: usize,
        sort_direction: SortDirection,
        items_view: TurnItemsView,
    ) -> io::Result<StoredThreadTurnPage>;

    fn list_thread_items(
        &self,
        thread_id: &str,
        turn_id: Option<&str>,
        cursor: Option<&str>,
        limit: usize,
        sort_direction: SortDirection,
    ) -> io::Result<StoredThreadItemPage>;
}

#[cfg(test)]
mod tests {
    use super::SessionMeta;

    #[test]
    fn legacy_session_metadata_defaults_metadata_write_escalations_to_empty() {
        let metadata: SessionMeta = serde_json::from_value(serde_json::json!({
            "schema_version": 1,
            "session_id": "legacy-session",
            "cwd": "/workspace",
            "provider": "mock",
            "model": null,
            "title": "legacy",
            "created_at": "2026-07-28T00:00:00Z"
        }))
        .expect("legacy session metadata");

        assert!(metadata.metadata_writable_directories.is_empty());
        assert!(metadata.agent_scope.is_none());
    }

    #[test]
    fn subagent_scope_round_trips_in_session_metadata() {
        let value = serde_json::json!({
            "schema_version": 1,
            "session_id": "child-thread",
            "cwd": "/workspace",
            "provider": "mock",
            "model": null,
            "title": "child",
            "created_at": "2026-07-28T00:00:00Z",
            "parent_id": "parent-thread",
            "agent_scope": {
                "root_thread_id": "root-thread",
                "depth": 2,
                "subagent_type": "general",
                "task_id": "task-child",
                "task_registry_session_id": "parent-session"
            }
        });
        let metadata: SessionMeta = serde_json::from_value(value).unwrap();
        let scope = metadata.agent_scope.as_ref().unwrap();
        assert_eq!(scope.depth, 2);
        assert_eq!(scope.task_id, "task-child");
        assert_eq!(scope.task_registry_session_id, "parent-session");
        assert_eq!(
            serde_json::to_value(&metadata).unwrap()["agent_scope"]["root_thread_id"],
            "root-thread"
        );
    }
}
