//! Transcript messages, revision tracking, rendering caches, and stream parsers.
//!
//! `AppState` embeds this owner as one aggregate field; transcript-specific
//! invariants do not leak into protocol, viewport, or interaction state.

use std::collections::HashMap;

use orca_core::plan_types::PlanItem;
use orca_core::proposed_plan::ProposedPlanStreamParser;
use orca_runtime::schedules::delivery::{DeliveryKind, PresentedDelivery};

use crate::composer_images::TuiImage;
use crate::diagnostics::TuiDiagnostic;
use crate::streaming_markdown::StreamingMarkdownAssembler;
use crate::transcript_search::TranscriptSearchState;
use crate::transcript_view::TranscriptRenderCache;

#[derive(Debug, Clone)]
pub enum ChatMessage {
    User(String),
    Image(TuiImage),
    Reasoning {
        text: String,
        expanded: bool,
    },
    Assistant(String),
    AssistantCutShort(orca_core::conversation::CutShort),
    AssistantChunk {
        text: String,
        trailing_blank: bool,
    },
    ProposedPlan(String),
    ToolCall {
        id: String,
        name: String,
        target: Option<String>,
        status: String,
        output: Option<String>,
        diff: Option<String>,
        kind: Option<String>,
        expanded: bool,
    },
    PlanUpdate {
        explanation: Option<String>,
        plan: Vec<PlanItem>,
    },
    Diagnostic(TuiDiagnostic),
    Error(String),
    Delivery(PresentedDelivery),
    System {
        text: String,
        expanded: bool,
    },
}

impl ChatMessage {
    pub(crate) fn is_alarm_delivery(&self) -> bool {
        matches!(self, Self::Delivery(delivery) if delivery.kind == DeliveryKind::Alarm)
    }

    pub(crate) fn is_alarm_wake_note(&self) -> bool {
        matches!(self, Self::System { text, .. } if text == crate::state_reducer::ALARM_WAKE_NOTE)
    }
}

#[derive(Default)]
pub(crate) struct TranscriptState {
    pub(crate) messages: Vec<ChatMessage>,
    pub(crate) message_revisions: Vec<u64>,
    pub(crate) tool_call_indices: HashMap<String, usize>,
    /// The parts of each `run_script` row, by tool call id. The row's
    /// `output` is their arrangement (`ScriptRun::body`).
    pub(crate) script_runs: HashMap<String, crate::script_run::ScriptRun>,
    /// Output a tool's record holds, by its call id, that arrived while the
    /// call had no row: a session attached after the call was requested
    /// receives it just before the result that makes the row.
    pub(crate) recorded_output_without_row: Option<(String, String)>,
    pub(crate) next_message_revision: u64,
    pub(crate) render_cache: TranscriptRenderCache,
    pub(crate) welcome_render_cache: TranscriptRenderCache,
    pub(crate) search: TranscriptSearchState,
    pub(crate) finalized_count: usize,
    pub(crate) flushed_count: usize,
    /// Where the current model call's reasoning and reply start: the
    /// messages before it came from earlier calls, even when no row, such as
    /// a tool shown only in a panel, separates them.
    pub(crate) call_start: usize,
    pub(crate) proposed_plan_parser: ProposedPlanStreamParser,
    pub(crate) assistant_stream: StreamingMarkdownAssembler,
    pub(crate) assistant_stream_tail: Option<usize>,
    pub(crate) assistant_reply_open: bool,
    pub(crate) pending_deliveries: Vec<PresentedDelivery>,
}

impl TranscriptState {
    pub(crate) fn new() -> Self {
        Self {
            next_message_revision: 1,
            ..Self::default()
        }
    }
}

#[cfg(test)]
#[path = "transcript_state_tests.rs"]
mod tests;
