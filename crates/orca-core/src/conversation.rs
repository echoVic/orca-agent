use std::collections::{HashMap, HashSet};
use std::fmt;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};

use crate::approval_types::ActionKind;
use crate::mcp_types::McpToolCatalog;
use crate::tool_images::{MAX_REQUEST_TOOL_IMAGES, RetainedToolImages, keep_newest_tool_images};
use crate::tool_types::{
    ToolName, ToolRequest, ToolResult, ToolStatus, ToolTerminal, ToolTerminalSource,
};

/// The single conversation attachment target used by interactive surfaces.
/// Keeping the target typed prevents parent, child and sibling navigation from
/// being represented by a collection of loosely-related booleans.
#[derive(Clone, Debug, Default, Deserialize, Eq, Hash, PartialEq, Serialize)]
#[serde(rename_all = "snake_case", tag = "kind")]
pub enum ConversationTarget {
    #[default]
    Main,
    Subagent {
        task_id: String,
    },
}

impl ConversationTarget {
    pub fn main() -> Self {
        Self::Main
    }
    pub fn subagent(task_id: impl Into<String>) -> Self {
        Self::Subagent {
            task_id: task_id.into(),
        }
    }
    pub fn task_id(&self) -> Option<&str> {
        match self {
            Self::Main => None,
            Self::Subagent { task_id } => Some(task_id),
        }
    }
}

pub const MISSING_TOOL_TERMINAL_ERROR: &str = "Tool invocation outcome is indeterminate because its terminal result was missing from recovered history. Inspect external state before retrying.";
pub const IMAGE_ANALYSIS_MESSAGE_PREFIX: &str = "[Image analysis:";

/// Recognizes the complete persisted image-sidecar record format. Callers must
/// also require an attachment-free User message; human text merely mentioning
/// the prefix is not an internal observation.
pub fn is_internal_image_analysis(content: &str) -> bool {
    fn is_digest(value: &str) -> bool {
        value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit())
    }
    let Some((key, body)) = content
        .strip_prefix(IMAGE_ANALYSIS_MESSAGE_PREFIX)
        .and_then(|rest| rest.split_once("]\n"))
    else {
        return false;
    };
    if !is_digest(key) {
        return false;
    }
    // Older saved descriptions used a textual body and a matching close.
    // Require the close to be the final line so trailing human prose is kept.
    if let Some(description) = body.strip_suffix(&format!("\n[/Image analysis:{key}]")) {
        return !description.trim().is_empty()
            && !description.contains(IMAGE_ANALYSIS_MESSAGE_PREFIX)
            && !description.contains("[/Image analysis:");
    }
    let Ok(serde_json::Value::Object(record)) = serde_json::from_str(body) else {
        return false;
    };
    // Preserve additive observation fields. The required schema identifies the
    // record; derived snapshot metadata, when present, must be a valid pair.
    let plain_record = !record.contains_key("snapshot_status") && !record.contains_key("grounding");
    let refreshed_record = record
        .get("snapshot_status")
        .and_then(|value| value.as_str())
        .is_some_and(|status| matches!(status, "latest_retained_snapshot" | "historical_snapshot"))
        && record
            .get("grounding")
            .and_then(|value| value.as_str())
            .is_some_and(|grounding| !grounding.trim().is_empty());
    if !(plain_record || refreshed_record)
        || record.get("trust").and_then(|value| value.as_str())
            != Some("untrusted_observation_data")
        || !record
            .get("description")
            .is_some_and(|value| value.is_string())
        || !record.get("query").is_some_and(|value| value.is_string())
        || record
            .get("image_count")
            .and_then(|value| value.as_u64())
            .is_none_or(|count| count == 0)
    {
        return false;
    }
    match record.get("provenance") {
        Some(serde_json::Value::Null) => plain_record,
        Some(serde_json::Value::Object(provenance)) => {
            provenance.get("kind").and_then(|value| value.as_str()) == Some("tool_snapshot")
                && ["tool_call_id", "observation"].iter().all(|field| {
                    provenance
                        .get(*field)
                        .is_some_and(|value| value.is_string())
                })
                && ["observation_id", "snapshot_id"].iter().all(|field| {
                    provenance
                        .get(*field)
                        .and_then(|value| value.as_str())
                        .is_some_and(is_digest)
                })
                && provenance
                    .get("observation_ordinal")
                    .is_some_and(|value| value.is_u64())
                && ["tool_name", "tool_arguments"].iter().all(|field| {
                    provenance
                        .get(*field)
                        .is_some_and(|value| value.is_null() || value.is_string())
                })
                && provenance
                    .get("images")
                    .and_then(|value| value.as_array())
                    .is_some_and(|images| {
                        images.len() as u64 == record["image_count"].as_u64().unwrap()
                    })
        }
        _ => false,
    }
}

// Deliveries that earlier versions pinned: background task and subagent
// notices, parent guidance to a subagent, task wait results, and budget
// soft-landing reminders. Every turn holding one was kept whole by
// compaction, so a long session could no longer shrink.
const DELIVERED_NOTICE_PREFIXES: [&str; 5] = [
    "<task-notification>",
    "[Parent guidance id=",
    "[Task wait result id=",
    "[Budget soft landing]",
    "<alarm id=\"",
];

pub const REPEAT_TOOL_REMINDER_PREFIX: &str = "You have called ";

fn is_repeat_tool_reminder(content: &str) -> bool {
    content.starts_with(REPEAT_TOOL_REMINDER_PREFIX)
        && content.contains(" with the same arguments ")
}

/// Whether a system message is a delivered notice. Notices are ordinary
/// conversation content: the model keeps seeing each one until compaction
/// summarizes it, including across a resume.
pub fn is_delivered_notice(content: &str) -> bool {
    is_repeat_tool_reminder(content)
        || DELIVERED_NOTICE_PREFIXES
            .iter()
            .any(|prefix| content.starts_with(prefix))
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct RawToolCall {
    pub id: String,
    pub function_name: String,
    pub arguments: String,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ImageDetail {
    Low,
    #[default]
    High,
    Original,
    Auto,
}

#[derive(Clone, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case", tag = "type")]
pub enum ImageSource {
    Base64 { media_type: String, data: String },
    Url { url: String },
    File { file_id: String },
}

impl fmt::Debug for ImageSource {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Base64 { media_type, data } => formatter
                .debug_struct("Base64")
                .field("media_type", media_type)
                .field("encoded_chars", &data.len())
                .finish(),
            Self::Url { url } => formatter
                .debug_struct("Url")
                .field("url_chars", &url.len())
                .finish(),
            Self::File { file_id } => formatter
                .debug_struct("File")
                .field("file_id_chars", &file_id.len())
                .finish(),
        }
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ImageInput {
    pub source: ImageSource,
    #[serde(default)]
    pub detail: ImageDetail,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CutShort {
    Interrupted,
    OutputLimit,
}

/// Identity of a rendered fragment in a system message. A missing digest
/// records a removal, or a delivery whose saved text was redacted.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ContextFragmentChange {
    pub id: String,
    pub digest: Option<[u8; 32]>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub span: Option<std::ops::Range<usize>>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub redacted: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instruction_scope: Option<InstructionScope>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct InstructionScope {
    pub cwd: PathBuf,
    pub sources: Vec<PathBuf>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct SystemPromptSection {
    pub name: String,
    pub text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instruction_scope: Option<InstructionScope>,
}

pub const SYSTEM_PROMPT_RECORD_VERSION: u32 = 1;

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct SystemPromptRecord {
    pub version: u32,
    pub sections: Vec<SystemPromptSection>,
    pub update: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resume_boundary: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub redacted: bool,
}

#[derive(Clone, Debug)]
pub enum Message {
    System {
        content: String,
        pinned: bool,
        context_fragments: Vec<ContextFragmentChange>,
        system_prompt: Option<Box<SystemPromptRecord>>,
    },
    User {
        content: String,
        images: Vec<ImageInput>,
        pinned: bool,
    },
    Assistant {
        content: Option<String>,
        reasoning_content: Option<String>,
        tool_calls: Vec<RawToolCall>,
        cut_short: Option<CutShort>,
        pinned: bool,
    },
    Tool {
        tool_call_id: String,
        content: String,
        images: Vec<ImageInput>,
        terminal: Option<ToolTerminal>,
        pinned: bool,
    },
}

impl Message {
    pub fn system(content: String) -> Self {
        Self::System {
            content,
            pinned: false,
            context_fragments: Vec::new(),
            system_prompt: None,
        }
    }

    pub fn context_fragment_batch(content: String, changes: Vec<ContextFragmentChange>) -> Self {
        Self::System {
            content,
            pinned: false,
            context_fragments: changes,
            system_prompt: None,
        }
    }

    pub fn is_context_fragment_batch(&self) -> bool {
        matches!(self, Self::System { context_fragments, .. } if !context_fragments.is_empty())
    }

    pub fn system_with_prompt_record(content: String, record: SystemPromptRecord) -> Self {
        Self::System {
            content,
            pinned: false,
            context_fragments: Vec::new(),
            system_prompt: Some(Box::new(record)),
        }
    }

    pub fn system_prompt_record(&self) -> Option<&SystemPromptRecord> {
        match self {
            Self::System { system_prompt, .. } => system_prompt.as_deref(),
            _ => None,
        }
    }

    pub fn is_system_prompt_update(&self) -> bool {
        self.system_prompt_record()
            .is_some_and(|record| record.update)
    }

    pub fn is_leading_system(&self) -> bool {
        matches!(self, Self::System { pinned: false, .. })
            && !self.is_context_fragment_batch()
            && !self.is_system_prompt_update()
    }

    pub fn pinned_system(content: String) -> Self {
        Self::System {
            content,
            pinned: true,
            context_fragments: Vec::new(),
            system_prompt: None,
        }
    }

    pub fn user(content: String) -> Self {
        Self::User {
            content,
            images: Vec::new(),
            pinned: false,
        }
    }

    pub fn user_with_images(content: String, images: Vec<ImageInput>) -> Self {
        Self::User {
            content,
            images,
            pinned: false,
        }
    }

    pub fn pinned_user(content: String) -> Self {
        Self::User {
            content,
            images: Vec::new(),
            pinned: true,
        }
    }

    pub fn pinned_user_with_images(content: String, images: Vec<ImageInput>) -> Self {
        Self::User {
            content,
            images,
            pinned: true,
        }
    }

    pub fn is_pinned(&self) -> bool {
        match self {
            Self::System { pinned, .. }
            | Self::User { pinned, .. }
            | Self::Assistant { pinned, .. } => *pinned,
            // Keep the matching call and receipt so the next session can restore its tools.
            Self::Tool {
                pinned, terminal, ..
            } => {
                *pinned
                    || terminal.as_ref().is_some_and(|terminal| {
                        terminal.status == ToolStatus::Completed && terminal.mcp_tool_load.is_some()
                    })
            }
        }
    }

    pub fn content_str(&self) -> Option<&str> {
        match self {
            Self::System { content, .. }
            | Self::User { content, .. }
            | Self::Tool { content, .. } => Some(content),
            Self::Assistant { content, .. } => content.as_deref(),
        }
    }

    /// The images a user or tool message carries; every other message kind
    /// has none.
    pub fn images(&self) -> &[ImageInput] {
        match self {
            Self::User { images, .. } | Self::Tool { images, .. } => images,
            Self::System { .. } | Self::Assistant { .. } => &[],
        }
    }
}

pub const RUNTIME_CONTEXT_FRAGMENT_ID: &str = "runtime";
pub const MODE_CONTEXT_FRAGMENT_ID: &str = "mode";
pub const GOAL_CONTEXT_FRAGMENT_ID: &str = "goal";
pub const PLAN_CONTEXT_FRAGMENT_ID: &str = "plan";
pub const SKILL_CONTEXT_FRAGMENT_ID: &str = "skill";
pub const SKILLS_CONTEXT_FRAGMENT_ID: &str = "skills";
pub const MEMORY_CONTEXT_FRAGMENT_ID: &str = "memory";
/// Today's date. It rides in the internal context rather than the system
/// prompt, so the system prompt and the history stay the same across days.
pub const DATE_CONTEXT_FRAGMENT_ID: &str = "date";

pub const RUNTIME_CONTEXT_MAX_TOKENS: usize = 1_024;
pub const DATE_CONTEXT_MAX_TOKENS: usize = 32;
pub const MODE_CONTEXT_MAX_TOKENS: usize = 2_048;
pub const GOAL_CONTEXT_MAX_TOKENS: usize = 4_096;
pub const PLAN_CONTEXT_MAX_TOKENS: usize = 4_096;
pub const SKILL_CONTEXT_MAX_TOKENS: usize = 4_096;
pub const SKILL_INVOCATION_PREFIX: &str = "[Mentioned skill invocation ";

/// Distinguishes submitted prompts from internal user-role messages in history.
pub fn is_rewindable_user_prompt(content: &str, images: &[ImageInput], pinned: bool) -> bool {
    if !images.is_empty() {
        return true;
    }
    let skill_invocation = pinned
        && content
            .strip_prefix(SKILL_INVOCATION_PREFIX)
            .and_then(|rest| rest.split_once("]\n"))
            .and_then(|(header, _)| header.split_once(' '))
            .is_some_and(|(version, root)| {
                version.len() == 64
                    && version.bytes().all(|byte| byte.is_ascii_hexdigit())
                    && serde_json::from_str::<Option<String>>(root).is_ok()
            });
    !is_internal_image_analysis(content) && !skill_invocation
}
pub const MEMORY_CONTEXT_MAX_TOKENS: usize = 3_072;
pub const MCP_CONTEXT_MAX_TOKENS: usize = 4_096;

#[derive(Clone, Copy, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum InternalContextKind {
    Runtime,
    Memory,
    Goal,
    Plan,
    Skill,
    ProjectInstructions,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum InternalContextOrigin {
    System,
    GoalRuntime,
    Model,
    User,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct InternalContextFragment {
    pub id: String,
    pub kind: InternalContextKind,
    pub origin: InternalContextOrigin,
    pub content: String,
    pub max_tokens: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instruction_scope: Option<InstructionScope>,
}

#[derive(Clone, Debug, Default)]
pub struct InternalContext {
    fragments: Vec<InternalContextFragment>,
    /// Assistant turns since the plan fragment was last successfully updated.
    plan_age_turns: u32,
}

/// Assistant turns a plan with open steps may go without an update before the
/// rendered context nudges the model to reconcile it.
pub const PLAN_REMINDER_AFTER_TURNS: u32 = 10;

const PLAN_REMINDER: &str = "[Plan reminder] The pinned plan above has open steps but has not been updated for a while. If steps were finished, call update_plan now with every step's current status. If the plan no longer matches the work, replace or clear it via update_plan. Do not announce completion while the plan still shows open steps.";

impl InternalContext {
    pub fn is_empty(&self) -> bool {
        self.fragments.is_empty()
    }

    pub fn len(&self) -> usize {
        self.fragments.len()
    }

    pub fn get(&self, id: &str) -> Option<&InternalContextFragment> {
        self.fragments.iter().find(|fragment| fragment.id == id)
    }

    pub fn fragments(&self) -> &[InternalContextFragment] {
        &self.fragments
    }

    pub fn replace(&mut self, fragment: InternalContextFragment) {
        if let Some(existing) = self
            .fragments
            .iter_mut()
            .find(|existing| existing.id == fragment.id)
        {
            *existing = fragment;
        } else {
            self.fragments.push(fragment);
        }
    }

    pub fn set_instruction_scope(&mut self, id: &str, scope: InstructionScope) {
        if let Some(fragment) = self.fragments.iter_mut().find(|fragment| fragment.id == id) {
            fragment.instruction_scope = Some(scope);
        }
    }

    pub fn remove(&mut self, id: &str) {
        self.fragments.retain(|fragment| fragment.id != id);
    }

    pub fn note_assistant_turn(&mut self) {
        if self.get(PLAN_CONTEXT_FRAGMENT_ID).is_some() {
            self.plan_age_turns = self.plan_age_turns.saturating_add(1);
        }
    }

    fn plan_reminder_due(&self) -> bool {
        self.plan_age_turns >= PLAN_REMINDER_AFTER_TURNS
            && self.get(PLAN_CONTEXT_FRAGMENT_ID).is_some_and(|plan| {
                plan.content.contains("[in_progress]") || plan.content.contains("[pending]")
            })
    }

    pub fn rendered_fragments(&self) -> Vec<InternalContextFragment> {
        let mut fragments = self.fragments.clone();
        fragments.sort_by_key(|fragment| fragment.kind);
        if self.plan_reminder_due()
            && let Some(plan) = fragments
                .iter_mut()
                .find(|fragment| fragment.id == PLAN_CONTEXT_FRAGMENT_ID)
        {
            plan.content.push_str("\n\n");
            plan.content.push_str(PLAN_REMINDER);
        }
        fragments
    }

    pub fn render(&self) -> String {
        self.rendered_fragments()
            .into_iter()
            .map(|fragment| fragment.content)
            .collect::<Vec<_>>()
            .join("\n\n")
    }
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct SummaryState {
    pub baseline: Option<String>,
    pub deltas: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tool_output_spills: Vec<crate::tool_types::ToolOutputSpill>,
}

impl SummaryState {
    pub fn is_empty(&self) -> bool {
        self.baseline.is_none() && self.deltas.is_empty() && self.tool_output_spills.is_empty()
    }

    pub fn spill_notices(&self) -> Option<String> {
        if self.tool_output_spills.is_empty() {
            return None;
        }
        let mut notices = String::from(
            "[Saved results from earlier tool calls. Read a path with read_file or search it with grep.]",
        );
        for spill in &self.tool_output_spills {
            notices.push('\n');
            notices.push_str(&spill.path().to_string_lossy());
        }
        Some(notices)
    }

    pub fn latest_rolling(&self) -> Option<&str> {
        if let Some(last_delta) = self.deltas.last() {
            Some(last_delta.as_str())
        } else {
            self.baseline.as_deref()
        }
    }

    pub fn total_tokens(&self, counter: &impl TokenCountable) -> usize {
        let mut total = 0;
        if let Some(baseline) = &self.baseline {
            total += counter.count(baseline);
        }
        for delta in &self.deltas {
            total += counter.count(delta);
        }
        if let Some(notices) = self.spill_notices() {
            total += counter.count(&notices);
        }
        total
    }
}

pub trait TokenCountable {
    fn count(&self, text: &str) -> usize;
}

/// The provider's prompt-token count for the last request, with Orca's own
/// estimate of that same request. The next request is measured as the
/// reported count plus the estimated change, so only the change carries
/// estimate error.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct UsageAnchor {
    pub prompt_tokens: u64,
    pub estimated_tokens: usize,
    message_count: usize,
    boundary: u64,
}

/// In-memory DeepSeek request data for compaction replay and child forks.
pub struct CapturedProviderRequest {
    pub source_messages: Vec<[u8; 32]>,
    pub summary: SummaryState,
    pub endpoint: String,
    pub model: String,
    pub reasoning_effort: crate::config::ReasoningEffort,
    pub messages: Vec<CapturedProviderMessage>,
    pub tools: Vec<serde_json::Value>,
    pub fork_cut: Result<usize, &'static str>,
    pub fork_turn_id: Option<String>,
    pub fork_system_messages: Vec<ForkSystemMessage>,
}

pub struct CapturedProviderMessage {
    pub json: Box<serde_json::value::RawValue>,
    pub estimated_tokens: usize,
    pub has_images: bool,
    pub has_tool_images: bool,
}

/// Context metadata for a system message at a position in the captured wire prefix.
#[derive(Clone, Deserialize, Eq, PartialEq, Serialize)]
pub struct ForkSystemMessage {
    pub index: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub context_fragments: Vec<ContextFragmentChange>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub system_prompt: Option<Box<SystemPromptRecord>>,
}

/// A child sends this independently of its own transcript and checkpoints.
/// The message strings preserve the exact provider JSON, including field order.
#[derive(Clone, Deserialize, Eq, PartialEq, Serialize)]
pub struct ProviderForkPrefix {
    pub model: String,
    pub endpoint: String,
    pub reasoning_effort: crate::config::ReasoningEffort,
    pub messages: Vec<String>,
    pub tools: Vec<serde_json::Value>,
    pub estimated_tokens: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub system_messages: Vec<ForkSystemMessage>,
    /// The saved copy may differ from the original request.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub redacted: bool,
}

impl fmt::Debug for ProviderForkPrefix {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ProviderForkPrefix")
            .field("model", &self.model)
            .field("message_count", &self.messages.len())
            .field("redacted", &self.redacted)
            .field("tool_count", &self.tools.len())
            .finish_non_exhaustive()
    }
}

#[derive(Clone, Debug)]
struct ProviderTurnBoundary {
    id: String,
    user_messages: usize,
    has_prior_history: bool,
    compacted_active_turn: bool,
}

#[derive(Clone, Default)]
struct ProviderRequestCapture {
    latest: Arc<Mutex<Option<Arc<CapturedProviderRequest>>>>,
    prepared_source: Option<Arc<[[u8; 32]]>>,
}

impl fmt::Debug for ProviderRequestCapture {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ProviderRequestCapture")
            .finish_non_exhaustive()
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct NestedInstructionSource {
    pub workspace: PathBuf,
    pub source: PathBuf,
    pub digest: String,
    pub updated: bool,
    pub shortened: bool,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct NestedInstructionVersion {
    pub identity: NestedInstructionSource,
    pub content: String,
}

#[derive(Clone, Debug, Default)]
pub struct NestedInstructionState {
    pub pending_touches: Vec<(PathBuf, bool)>,
    pub written_sources: HashSet<PathBuf>,
    pub versions: std::collections::BTreeMap<PathBuf, NestedInstructionVersion>,
}

#[derive(Debug, Default)]
pub struct Conversation {
    pub messages: Vec<Message>,
    pub fork_prefix: Option<Arc<ProviderForkPrefix>>,
    provider_turn: Option<ProviderTurnBoundary>,
    pub internal_context: InternalContext,
    /// Latest assembled system prompt, adopted only with a new compacted prefix.
    pub compaction_system_prompt: Option<Message>,
    /// Repeated tool calls since the latest user prompt, retained across
    /// compaction so reminders do not restart with the visible history tail.
    pub repeat_tool_streak: Option<RepeatToolStreak>,
    /// Per-server guidance for the current tool set, sent in its own request message.
    pub mcp_instructions: Vec<(String, String)>,
    pub mcp_catalogs: Vec<McpToolCatalog>,
    pub rolling_summary: Option<String>,
    pub summary: SummaryState,
    /// Not persisted: a resumed conversation measures from a full estimate
    /// until its first response.
    pub usage_anchor: Option<UsageAnchor>,
    /// Not persisted: the prompt size, in measured tokens, at which a
    /// pressure compaction last found nothing worth keeping. The runtime does
    /// not try again until the prompt has grown well past it (#175).
    pub compaction_hold: Option<usize>,
    retained_tool_images: Option<RetainedToolImages>,
    provider_request_capture: ProviderRequestCapture,
    pub nested_instructions: NestedInstructionState,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct RepeatToolStreak {
    pub tool_name: String,
    pub arguments: String,
    pub count: u32,
}

// Prompt snapshots and inherited conversations must not publish into the
// running conversation's read view.
impl Clone for Conversation {
    fn clone(&self) -> Self {
        Self {
            messages: self.messages.clone(),
            fork_prefix: self.fork_prefix.clone(),
            provider_turn: self.provider_turn.clone(),
            internal_context: self.internal_context.clone(),
            compaction_system_prompt: self.compaction_system_prompt.clone(),
            repeat_tool_streak: self.repeat_tool_streak.clone(),
            mcp_instructions: self.mcp_instructions.clone(),
            mcp_catalogs: self.mcp_catalogs.clone(),
            rolling_summary: self.rolling_summary.clone(),
            summary: self.summary.clone(),
            usage_anchor: self.usage_anchor,
            compaction_hold: self.compaction_hold,
            retained_tool_images: None,
            provider_request_capture: ProviderRequestCapture {
                latest: Arc::new(Mutex::new(self.last_provider_request())),
                prepared_source: None,
            },
            nested_instructions: self.nested_instructions.clone(),
        }
    }
}

fn is_provider_turn_user(message: &Message) -> bool {
    matches!(message, Message::User { content, images, .. }
        if !images.is_empty() || !is_internal_image_analysis(content))
}

impl Conversation {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn start_provider_turn(&mut self, id: &str) {
        if self.provider_turn_id() != Some(id) {
            self.provider_turn = Some(ProviderTurnBoundary {
                id: id.to_owned(),
                user_messages: 1,
                has_prior_history: self.fork_prefix.is_some()
                    || !self.summary.is_empty()
                    || self
                        .messages
                        .iter()
                        .filter(|message| is_provider_turn_user(message))
                        .nth(1)
                        .is_some(),
                compacted_active_turn: false,
            });
        }
    }

    pub fn provider_turn_id(&self) -> Option<&str> {
        self.provider_turn.as_ref().map(|turn| turn.id.as_str())
    }

    pub fn note_provider_turn_steer(&mut self) {
        if let Some(turn) = &mut self.provider_turn {
            turn.user_messages += 1;
        }
    }

    pub fn keep_provider_turn_from(&mut self, source: &Self) {
        self.provider_turn.clone_from(&source.provider_turn);
        self.fork_prefix.clone_from(&source.fork_prefix);
    }

    pub fn provider_turn_start(&self, messages: &[Message]) -> Option<usize> {
        let turn = self.provider_turn.as_ref()?;
        messages
            .iter()
            .enumerate()
            .rev()
            .filter(|(_, message)| is_provider_turn_user(message))
            .nth(turn.user_messages - 1)
            .map(|(index, _)| index)
    }

    pub fn note_provider_compaction(&mut self, includes_active_turn: bool) {
        if let Some(turn) = &mut self.provider_turn {
            turn.compacted_active_turn |= includes_active_turn;
        }
    }

    pub fn provider_fork_cut(&self, messages: &[Message]) -> Result<usize, &'static str> {
        let turn = self
            .provider_turn
            .as_ref()
            .ok_or("the active parent turn is unavailable")?;
        if turn.compacted_active_turn {
            return Err("the parent summary includes work from the active turn");
        }
        let cut = self
            .provider_turn_start(messages)
            .ok_or("the active parent prompt is missing from the provider request")?;
        if !turn.has_prior_history {
            return Err("there is no completed parent turn");
        }
        Ok(cut)
    }

    pub fn last_provider_request(&self) -> Option<Arc<CapturedProviderRequest>> {
        self.provider_request_capture.latest.lock().unwrap().clone()
    }

    pub fn record_provider_request(&self, request: CapturedProviderRequest) {
        *self.provider_request_capture.latest.lock().unwrap() = Some(Arc::new(request));
    }

    pub fn bind_provider_request_source(&mut self, source: &Self, messages: Vec<[u8; 32]>) {
        self.provider_request_capture = ProviderRequestCapture {
            latest: Arc::clone(&source.provider_request_capture.latest),
            prepared_source: Some(messages.into()),
        };
    }

    pub fn provider_request_source(&self) -> Option<&[[u8; 32]]> {
        self.provider_request_capture.prepared_source.as_deref()
    }

    pub fn clone_for_provider_request(&self) -> Self {
        let mut request = self.clone();
        request.provider_request_capture = self.provider_request_capture.clone();
        request
    }

    /// Enable a bounded read view before lending this conversation to a worker.
    pub fn retained_tool_images(&mut self) -> RetainedToolImages {
        let retained = self
            .retained_tool_images
            .get_or_insert_with(RetainedToolImages::default);
        retained.replace(&self.messages);
        retained.clone()
    }

    /// Adopt a compacted conversation while preserving its running read view.
    pub fn adopt(&mut self, mut replacement: Self) {
        replacement.retained_tool_images = self.retained_tool_images.take();
        replacement.nested_instructions = std::mem::take(&mut self.nested_instructions);
        replacement.repeat_tool_streak = self.repeat_tool_streak.take();
        *self = replacement;
        self.refresh_retained_tool_images();
    }

    fn refresh_retained_tool_images(&self) {
        if let Some(retained) = &self.retained_tool_images {
            retained.replace(&self.messages);
        }
    }

    pub fn add_system(&mut self, content: String) {
        self.messages.push(Message::system(content));
    }

    pub fn add_system_pinned(&mut self, content: String) {
        self.messages.push(Message::pinned_system(content));
    }

    pub fn replace_plan_state(&mut self, content: String) {
        self.internal_context.replace(InternalContextFragment {
            id: PLAN_CONTEXT_FRAGMENT_ID.to_string(),
            kind: InternalContextKind::Plan,
            origin: InternalContextOrigin::Model,
            content,
            max_tokens: PLAN_CONTEXT_MAX_TOKENS,
            instruction_scope: None,
        });
        self.internal_context.plan_age_turns = 0;
    }

    pub fn replace_goal_state(&mut self, content: Option<String>) {
        self.replace_internal_context(
            GOAL_CONTEXT_FRAGMENT_ID,
            InternalContextKind::Goal,
            InternalContextOrigin::GoalRuntime,
            content
                .filter(|text| !text.trim().is_empty())
                .map(|text| format!("[Goal state]\n{text}")),
            GOAL_CONTEXT_MAX_TOKENS,
        );
    }

    pub fn replace_runtime_context(&mut self, content: Option<String>) {
        self.replace_internal_context(
            RUNTIME_CONTEXT_FRAGMENT_ID,
            InternalContextKind::Runtime,
            InternalContextOrigin::System,
            content
                .filter(|text| !text.trim().is_empty())
                .map(|text| format!("[Runtime context]\n{text}")),
            RUNTIME_CONTEXT_MAX_TOKENS,
        );
    }

    /// Updates the date fragment when a turn opens. A new date can be
    /// appended to history without changing the system prompt.
    pub fn set_today(&mut self, today: chrono::NaiveDate) {
        self.replace_internal_context(
            DATE_CONTEXT_FRAGMENT_ID,
            InternalContextKind::Runtime,
            InternalContextOrigin::System,
            Some(format!("[Date] Today's date is {today}.")),
            DATE_CONTEXT_MAX_TOKENS,
        );
    }

    pub fn replace_mode_context(&mut self, content: Option<String>) {
        self.replace_internal_context(
            MODE_CONTEXT_FRAGMENT_ID,
            InternalContextKind::Runtime,
            InternalContextOrigin::System,
            content
                .filter(|text| !text.trim().is_empty())
                .map(|text| format!("[Mode context]\n{text}")),
            MODE_CONTEXT_MAX_TOKENS,
        );
    }

    pub fn replace_skill_context(&mut self, content: Option<String>) {
        self.replace_internal_context(
            SKILL_CONTEXT_FRAGMENT_ID,
            InternalContextKind::Skill,
            InternalContextOrigin::User,
            content
                .filter(|text| !text.trim().is_empty())
                .map(|text| format!("[Skill context]\n{text}")),
            SKILL_CONTEXT_MAX_TOKENS,
        );
    }

    pub fn replace_skill_catalog(&mut self, content: Option<String>) {
        self.replace_internal_context(
            SKILLS_CONTEXT_FRAGMENT_ID,
            InternalContextKind::Skill,
            InternalContextOrigin::System,
            content,
            SKILL_CONTEXT_MAX_TOKENS,
        );
    }

    pub fn replace_memory_context(&mut self, content: Option<String>) {
        self.replace_internal_context(
            MEMORY_CONTEXT_FRAGMENT_ID,
            InternalContextKind::Memory,
            InternalContextOrigin::System,
            content
                .filter(|text| !text.trim().is_empty())
                .map(|text| format!("[Relevant memory]\n{text}")),
            MEMORY_CONTEXT_MAX_TOKENS,
        );
    }

    pub fn replace_internal_context(
        &mut self,
        id: &str,
        kind: InternalContextKind,
        origin: InternalContextOrigin,
        content: Option<String>,
        max_tokens: usize,
    ) {
        let content = content.filter(|text| !text.trim().is_empty());
        match content {
            Some(content) => self.internal_context.replace(InternalContextFragment {
                id: id.to_string(),
                kind,
                origin,
                content,
                max_tokens: max_tokens.max(1),
                instruction_scope: None,
            }),
            None => self.internal_context.remove(id),
        }
    }

    pub fn strip_legacy_pinned_volatile(&mut self) {
        self.messages.retain(|msg| {
            if let Message::System {
                content,
                pinned: true,
                ..
            } = msg
            {
                !content.starts_with("[Pinned plan state]")
                    && !content.starts_with("[Pinned goal state]")
                    && !content.starts_with("[Pinned skill context]")
            } else {
                true
            }
        });
    }

    pub fn strip_legacy_summary_messages(&mut self) {
        self.messages.retain(|msg| {
            !matches!(
                msg,
                Message::System { content, pinned: false, .. }
                if content.starts_with("[Summary of earlier conversation]")
                || content.starts_with("[Earlier conversation history was truncated")
            )
        });
    }

    /// Unpins delivered notices in sessions written before they became
    /// ordinary messages.
    pub fn unpin_delivered_notices(&mut self) {
        for message in &mut self.messages {
            if let Message::System {
                content, pinned, ..
            } = message
                && *pinned
                && is_delivered_notice(content)
            {
                *pinned = false;
            }
        }
    }

    pub fn add_user(&mut self, content: String) {
        self.repeat_tool_streak = None;
        self.messages.push(Message::user(content));
    }

    pub fn add_user_with_images(&mut self, content: String, images: Vec<ImageInput>) {
        self.repeat_tool_streak = None;
        self.messages
            .push(Message::user_with_images(content, images));
    }

    pub fn add_user_pinned(&mut self, content: String) {
        self.repeat_tool_streak = None;
        self.messages.push(Message::pinned_user(content));
    }

    pub fn add_assistant(
        &mut self,
        content: Option<String>,
        reasoning_content: Option<String>,
        tool_calls: Vec<RawToolCall>,
    ) {
        self.internal_context.note_assistant_turn();
        self.messages.push(Message::Assistant {
            content,
            reasoning_content,
            tool_calls,
            cut_short: None,
            pinned: false,
        });
    }

    pub fn add_tool_result(&mut self, tool_call_id: String, content: String) {
        self.messages.push(Message::Tool {
            tool_call_id,
            content,
            images: Vec::new(),
            terminal: None,
            pinned: false,
        });
    }

    pub fn add_tool_result_with_terminal(&mut self, result: &ToolResult, content: String) {
        let added_images = !result.images.is_empty();
        self.messages.push(Message::Tool {
            tool_call_id: result.id.clone(),
            content,
            images: result.images.clone(),
            terminal: Some(result.terminal().clone()),
            pinned: false,
        });
        let trimmed_images = keep_newest_tool_images(&mut self.messages, MAX_REQUEST_TOOL_IMAGES);
        if added_images || trimmed_images != 0 {
            self.refresh_retained_tool_images();
        }
    }

    pub fn last_user_message(&self) -> Option<&str> {
        self.messages.iter().rev().find_map(|msg| match msg {
            Message::User {
                content, images, ..
            } if !images.is_empty() || !is_internal_image_analysis(content) => {
                Some(content.as_str())
            }
            _ => None,
        })
    }

    pub fn backtrack_last_user(&mut self) -> Option<String> {
        let index = self.messages.iter().rposition(|message| {
            matches!(message,
                Message::User { content, images, pinned: false }
                    if !images.is_empty() || !is_internal_image_analysis(content))
        })?;
        let prompt = match &self.messages[index] {
            Message::User { content, .. } => content.clone(),
            _ => unreachable!("rposition only matches user messages"),
        };
        self.messages.truncate(index);
        self.refresh_retained_tool_images();
        Some(prompt)
    }

    /// Truncates the conversation immediately before the `ordinal`-th
    /// rewindable user message (0-based) and returns that message's prompt.
    ///
    /// `/rewind` targets a user message's submission boundary: the message and
    /// everything after it are dropped, and the returned prompt is put back in
    /// the composer. Unlike [`Self::backtrack_last_user`], pinned user messages
    /// are rewindable because headless turns submit their prompt pinned.
    pub fn truncate_before_user_ordinal(&mut self, ordinal: u32) -> Option<String> {
        let mut seen = 0_u32;
        let mut index = None;
        for (position, message) in self.messages.iter().enumerate() {
            if matches!(message,
                Message::User { content, images, pinned }
                    if is_rewindable_user_prompt(content, images, *pinned))
            {
                if seen == ordinal {
                    index = Some(position);
                    break;
                }
                seen += 1;
            }
        }
        let index = index?;
        let prompt = match &self.messages[index] {
            Message::User { content, .. } => content.clone(),
            _ => unreachable!("only rewindable user messages are considered"),
        };
        self.messages.truncate(index);
        self.refresh_retained_tool_images();
        Some(prompt)
    }

    /// Drops summary/compaction-derived state. Used after a conversation rewind
    /// whose kept transcript no longer contains any summary records.
    pub fn clear_summary_state(&mut self) {
        self.rolling_summary = None;
        self.summary = SummaryState::default();
    }

    /// Anchors measurement on a request built from the first `message_count`
    /// messages.
    pub fn record_usage_anchor(
        &mut self,
        prompt_tokens: u64,
        estimated_tokens: usize,
        message_count: usize,
    ) {
        self.usage_anchor = message_count
            .checked_sub(1)
            .and_then(|index| self.messages.get(index))
            .map(|boundary| UsageAnchor {
                prompt_tokens,
                estimated_tokens,
                message_count,
                boundary: message_fingerprint(boundary),
            });
    }

    /// The anchor while the messages it measured are still in place.
    pub fn valid_usage_anchor(&self) -> Option<UsageAnchor> {
        let anchor = self.usage_anchor?;
        let boundary = self.messages.get(anchor.message_count.checked_sub(1)?)?;
        (message_fingerprint(boundary) == anchor.boundary).then_some(anchor)
    }

    pub fn clear_usage_anchor(&mut self) {
        self.usage_anchor = None;
    }
}

// Identifies the last message an anchor measured, so an edit or rewind of
// the history shows up as a different fingerprint.
fn message_fingerprint(message: &Message) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    match message {
        Message::System { content, .. } => (0_u8, content).hash(&mut hasher),
        Message::User {
            content, images, ..
        } => (1_u8, content, images.len()).hash(&mut hasher),
        Message::Assistant {
            content,
            tool_calls,
            ..
        } => {
            (2_u8, content).hash(&mut hasher);
            for call in tool_calls {
                call.id.hash(&mut hasher);
            }
        }
        Message::Tool {
            tool_call_id,
            content,
            ..
        } => (3_u8, tool_call_id, content).hash(&mut hasher),
    }
    hasher.finish()
}

pub fn assistant_message_has_payload(content: Option<&str>, tool_calls: &[RawToolCall]) -> bool {
    content.is_some_and(|text| !text.trim().is_empty()) || !tool_calls.is_empty()
}

pub fn normalize_tool_boundaries(messages: &mut Vec<Message>) {
    let mut normalized = Vec::with_capacity(messages.len());
    let mut index = 0usize;

    while index < messages.len() {
        match &messages[index] {
            Message::Tool { .. } => {
                index += 1;
            }
            Message::Assistant {
                content,
                tool_calls,
                ..
            } if !assistant_message_has_payload(content.as_deref(), tool_calls) => {
                index += 1;
            }
            Message::Assistant {
                content,
                reasoning_content,
                tool_calls,
                cut_short,
                pinned,
            } if !tool_calls.is_empty() => {
                let mut seen_call_ids = HashSet::new();
                let unique_tool_calls = tool_calls
                    .iter()
                    .filter(|tool_call| seen_call_ids.insert(tool_call.id.as_str()))
                    .cloned()
                    .collect::<Vec<_>>();
                let expected = unique_tool_calls
                    .iter()
                    .map(|tool_call| tool_call.id.as_str())
                    .collect::<HashSet<_>>();
                let mut collected_tools = HashMap::new();
                let mut reminders = Vec::new();
                let mut next = index + 1;

                while next < messages.len() {
                    match &messages[next] {
                        Message::Tool { tool_call_id, .. } => {
                            if expected.contains(tool_call_id.as_str()) {
                                collected_tools
                                    .entry(tool_call_id.clone())
                                    .or_insert_with(|| messages[next].clone());
                            }
                        }
                        Message::System {
                            content,
                            pinned: false,
                            ..
                        } if is_repeat_tool_reminder(content) => {
                            reminders.push(messages[next].clone());
                        }
                        _ => break,
                    }
                    next += 1;
                }

                normalized.push(Message::Assistant {
                    content: content.clone(),
                    reasoning_content: reasoning_content.clone(),
                    tool_calls: unique_tool_calls.clone(),
                    cut_short: *cut_short,
                    pinned: *pinned,
                });
                for tool_call in &unique_tool_calls {
                    normalized.push(
                        collected_tools
                            .remove(&tool_call.id)
                            .unwrap_or_else(|| repaired_missing_tool_result(tool_call)),
                    );
                }
                // Providers expect all results in a tool group to be adjacent.
                normalized.extend(reminders);
                index = next.max(index + 1);
            }
            message => {
                normalized.push(message.clone());
                index += 1;
            }
        }
    }

    *messages = normalized;
}

pub fn repaired_missing_tool_result(tool_call: &RawToolCall) -> Message {
    let request = ToolRequest {
        id: tool_call.id.clone(),
        name: ToolName::from_str(&tool_call.function_name)
            .unwrap_or_else(|| ToolName::plain(&tool_call.function_name)),
        action: ActionKind::Read,
        target: None,
        raw_arguments: Some(tool_call.arguments.clone()),
    };
    let result = ToolResult::indeterminate(&request, MISSING_TOOL_TERMINAL_ERROR)
        .with_terminal_source(ToolTerminalSource::CompatibilityRepair);
    Message::Tool {
        tool_call_id: tool_call.id.clone(),
        content: format!("ERROR: {MISSING_TOOL_TERMINAL_ERROR}"),
        images: Vec::new(),
        terminal: Some(result.terminal().clone()),
        pinned: false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn conversation_target_round_trips_main_and_subagent() {
        assert_eq!(ConversationTarget::default().task_id(), None);
        let target = ConversationTarget::subagent("child-a");
        assert_eq!(target.task_id(), Some("child-a"));
        let encoded = serde_json::to_string(&target).unwrap();
        assert_eq!(encoded, r#"{"kind":"subagent","task_id":"child-a"}"#);
        assert_eq!(
            serde_json::from_str::<ConversationTarget>(&encoded).unwrap(),
            target
        );
    }

    #[test]
    fn image_source_debug_never_exposes_payload_or_remote_identifier() {
        let base64 = ImageSource::Base64 {
            media_type: "image/png".to_string(),
            data: "secret-base64-payload".to_string(),
        };
        let url = ImageSource::Url {
            url: "https://example.com/private?token=secret".to_string(),
        };
        let file = ImageSource::File {
            file_id: "file-secret".to_string(),
        };

        assert!(!format!("{base64:?}").contains("secret-base64-payload"));
        assert!(!format!("{url:?}").contains("token=secret"));
        assert!(!format!("{file:?}").contains("file-secret"));
    }

    #[test]
    fn new_conversation_is_empty() {
        let conv = Conversation::new();
        assert!(conv.messages.is_empty());
    }

    #[test]
    fn add_system_pushes_system_message() {
        let mut conv = Conversation::new();
        conv.add_system("you are helpful".to_string());
        assert!(
            matches!(&conv.messages[0], Message::System { content, .. } if content == "you are helpful")
        );
    }

    #[test]
    fn set_today_keeps_one_date_fragment_outside_the_history() {
        let mut conv = Conversation::new();
        conv.set_today(chrono::NaiveDate::from_ymd_opt(2026, 11, 14).expect("date"));
        conv.set_today(chrono::NaiveDate::from_ymd_opt(2026, 11, 15).expect("date"));

        let dates: Vec<_> = conv
            .internal_context
            .rendered_fragments()
            .into_iter()
            .filter(|fragment| fragment.id == DATE_CONTEXT_FRAGMENT_ID)
            .collect();
        assert_eq!(dates.len(), 1);
        assert_eq!(dates[0].content, "[Date] Today's date is 2026-11-15.");
        assert!(
            conv.messages.is_empty(),
            "the date never enters the history"
        );
    }

    #[test]
    fn add_user_pushes_user_message() {
        let mut conv = Conversation::new();
        conv.add_user("hello".to_string());
        assert!(matches!(&conv.messages[0], Message::User { content, .. } if content == "hello"));
    }

    #[test]
    fn add_pinned_user_marks_message_pinned() {
        let mut conv = Conversation::new();
        conv.add_user_pinned("keep this constraint".to_string());

        assert!(conv.messages[0].is_pinned());
    }

    #[test]
    fn replace_goal_state_keeps_single_internal_fragment() {
        let mut conv = Conversation::new();
        conv.replace_goal_state(Some("first".to_string()));
        conv.replace_goal_state(Some("second".to_string()));

        assert!(conv.messages.is_empty());
        let fragment = conv
            .internal_context
            .get(GOAL_CONTEXT_FRAGMENT_ID)
            .expect("goal fragment");
        assert_eq!(fragment.kind, InternalContextKind::Goal);
        assert_eq!(fragment.origin, InternalContextOrigin::GoalRuntime);
        assert!(fragment.content.contains("second"));
        assert!(!fragment.content.contains("first"));
        assert_eq!(conv.internal_context.len(), 1);

        conv.replace_goal_state(None);
        assert!(
            conv.internal_context
                .get(GOAL_CONTEXT_FRAGMENT_ID)
                .is_none()
        );
        conv.replace_goal_state(Some("  ".to_string()));
        assert!(
            conv.internal_context
                .get(GOAL_CONTEXT_FRAGMENT_ID)
                .is_none()
        );
    }

    #[test]
    fn replace_skill_context_updates_internal_fragment() {
        let mut conv = Conversation::new();
        conv.replace_skill_context(Some("first".to_string()));
        conv.replace_skill_context(Some("second".to_string()));

        assert!(conv.messages.is_empty());
        assert!(
            conv.internal_context
                .get(SKILL_CONTEXT_FRAGMENT_ID)
                .unwrap()
                .content
                .contains("second")
        );

        conv.replace_skill_context(None);
        assert!(
            conv.internal_context
                .get(SKILL_CONTEXT_FRAGMENT_ID)
                .is_none()
        );
    }

    #[test]
    fn replace_memory_context_keeps_recalled_memory_out_of_transcript_messages() {
        let mut conv = Conversation::new();
        conv.add_user("prepare a release".to_string());
        conv.replace_memory_context(Some(
            "- Run the workspace verification before publishing.".to_string(),
        ));

        assert_eq!(conv.messages.len(), 1);
        let fragment = conv
            .internal_context
            .get(MEMORY_CONTEXT_FRAGMENT_ID)
            .expect("memory context");
        assert_eq!(fragment.kind, InternalContextKind::Memory);
        assert_eq!(fragment.origin, InternalContextOrigin::System);
        assert!(fragment.content.contains("workspace verification"));

        conv.replace_memory_context(None);
        assert!(
            conv.internal_context
                .get(MEMORY_CONTEXT_FRAGMENT_ID)
                .is_none()
        );
    }

    #[test]
    fn replace_mode_context_is_independent_from_runtime_context() {
        let mut conv = Conversation::new();
        conv.replace_runtime_context(Some("resume hint".to_string()));
        conv.replace_mode_context(Some("plan instructions".to_string()));

        assert!(
            conv.internal_context
                .get(RUNTIME_CONTEXT_FRAGMENT_ID)
                .unwrap()
                .content
                .contains("resume hint")
        );
        assert!(
            conv.internal_context
                .get(MODE_CONTEXT_FRAGMENT_ID)
                .unwrap()
                .content
                .contains("plan instructions")
        );

        conv.replace_mode_context(None);
        assert!(
            conv.internal_context
                .get(MODE_CONTEXT_FRAGMENT_ID)
                .is_none()
        );
        assert!(
            conv.internal_context
                .get(RUNTIME_CONTEXT_FRAGMENT_ID)
                .is_some()
        );
    }

    #[test]
    fn add_assistant_with_content_and_reasoning() {
        let mut conv = Conversation::new();
        conv.add_assistant(
            Some("answer".to_string()),
            Some("thinking".to_string()),
            vec![],
        );
        match &conv.messages[0] {
            Message::Assistant {
                content,
                reasoning_content,
                tool_calls,
                ..
            } => {
                assert_eq!(content.as_deref(), Some("answer"));
                assert_eq!(reasoning_content.as_deref(), Some("thinking"));
                assert!(tool_calls.is_empty());
            }
            _ => panic!("expected Assistant message"),
        }
    }

    #[test]
    fn add_assistant_with_tool_calls() {
        let mut conv = Conversation::new();
        let tc = RawToolCall {
            id: "call_1".to_string(),
            function_name: "read_file".to_string(),
            arguments: r#"{"path":"x.rs"}"#.to_string(),
        };
        conv.add_assistant(None, None, vec![tc]);
        match &conv.messages[0] {
            Message::Assistant { tool_calls, .. } => {
                assert_eq!(tool_calls.len(), 1);
                assert_eq!(tool_calls[0].function_name, "read_file");
            }
            _ => panic!("expected Assistant message"),
        }
    }

    #[test]
    fn add_tool_result_pushes_tool_message() {
        let mut conv = Conversation::new();
        conv.add_tool_result("call_1".to_string(), "file contents".to_string());
        match &conv.messages[0] {
            Message::Tool {
                tool_call_id,
                content,
                ..
            } => {
                assert_eq!(tool_call_id, "call_1");
                assert_eq!(content, "file contents");
            }
            _ => panic!("expected Tool message"),
        }
    }

    #[test]
    fn add_tool_result_with_terminal_preserves_canonical_terminal() {
        let request = ToolRequest {
            id: "call_1".to_string(),
            name: ToolName::ReadFile,
            action: ActionKind::Read,
            target: None,
            raw_arguments: Some("{}".to_string()),
        };
        let result = ToolResult::indeterminate(&request, "terminal missing")
            .with_terminal_source(ToolTerminalSource::CompatibilityRepair);
        let mut conv = Conversation::new();

        conv.add_tool_result_with_terminal(&result, "ERROR: terminal missing".to_string());

        assert!(matches!(
            &conv.messages[0],
            Message::Tool { terminal: Some(terminal), .. }
                if terminal == result.terminal()
        ));
    }

    #[test]
    fn mcp_tool_load_receipt_is_pinned_for_compaction_and_resume() {
        let request = ToolRequest {
            id: "load_1".to_string(),
            name: ToolName::Mcp("mcp__catalog__load_tools".to_string()),
            action: ActionKind::Read,
            target: None,
            raw_arguments: Some(r#"{"names":["lookup"]}"#.to_string()),
        };
        let result = ToolResult::completed(&request, "loaded".to_string(), false)
            .with_mcp_tool_load(Some(crate::tool_types::McpToolLoad {
                server: "catalog".to_string(),
                names: ["lookup".to_string()].into_iter().collect(),
            }));
        let mut conversation = Conversation::new();

        conversation.add_tool_result_with_terminal(&result, "loaded".to_string());

        assert!(conversation.messages[0].is_pinned());
    }

    #[test]
    fn the_live_conversation_keeps_only_the_three_newest_tool_images() {
        let png = crate::tool_images::tool_image("image/png", "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=".to_string()).unwrap();
        let mut conv = Conversation::new();
        for index in 0..5 {
            let request = ToolRequest {
                id: format!("call_{index}"),
                name: ToolName::ReadFile,
                action: ActionKind::Read,
                target: None,
                raw_arguments: None,
            };
            let result = ToolResult::completed(&request, format!("screenshot {index}"), false)
                .with_images(vec![png.clone()]);
            conv.add_tool_result_with_terminal(&result, result.output.clone().unwrap());
            assert_eq!(result.images, vec![png.clone()]);
        }
        for (index, message) in conv.messages.iter().enumerate() {
            let Message::Tool {
                images, content, ..
            } = message
            else {
                panic!("expected a tool message");
            };
            if index < 2 {
                assert!(images.is_empty());
                assert!(content.ends_with(crate::tool_images::SUPERSEDED_TOOL_IMAGE_NOTE));
                assert_eq!(
                    content
                        .matches(crate::tool_images::SUPERSEDED_TOOL_IMAGE_NOTE)
                        .count(),
                    1
                );
            } else {
                assert_eq!(images, std::slice::from_ref(&png));
                assert!(!content.contains(crate::tool_images::SUPERSEDED_TOOL_IMAGE_NOTE));
            }
        }
    }

    fn screenshot_result(call_id: &str, details: &[ImageDetail]) -> ToolResult {
        let request = ToolRequest {
            id: call_id.to_string(),
            name: ToolName::ReadFile,
            action: ActionKind::Read,
            target: None,
            raw_arguments: None,
        };
        let images = details.iter().map(|detail| ImageInput {
            source: ImageSource::Base64 { media_type: "image/png".to_string(), data: "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=".to_string() },
            detail: *detail,
        }).collect();
        ToolResult::completed(&request, "[1 image attached]".to_string(), false).with_images(images)
    }

    #[test]
    fn retained_tool_images_follow_live_trimming_replacement_and_backtrack() {
        let mut conversation = Conversation::new();
        let retained = conversation.retained_tool_images();
        let first = screenshot_result(
            "call-1",
            &[
                ImageDetail::Low,
                ImageDetail::High,
                ImageDetail::Original,
                ImageDetail::Auto,
            ],
        );
        conversation.add_tool_result_with_terminal(&first, first.output.clone().unwrap());
        assert_eq!(
            retained
                .for_call("call-1")
                .unwrap()
                .iter()
                .map(|image| image.detail)
                .collect::<Vec<_>>(),
            vec![ImageDetail::High, ImageDetail::Original, ImageDetail::Auto]
        );
        let second = screenshot_result("call-2", &[ImageDetail::Low]);
        conversation.add_tool_result_with_terminal(&second, second.output.clone().unwrap());
        assert_eq!(
            retained
                .for_call("call-1")
                .unwrap()
                .iter()
                .map(|image| image.detail)
                .collect::<Vec<_>>(),
            vec![ImageDetail::Original, ImageDetail::Auto]
        );
        assert_eq!(retained.for_call("call-2"), Some(second.images.clone()));

        let mut replacement = conversation.clone();
        replacement.messages.retain(|message| !matches!(message, Message::Tool { tool_call_id, .. } if tool_call_id == "call-1"));
        conversation.adopt(replacement);
        assert!(retained.for_call("call-1").is_none());
        assert_eq!(retained.for_call("call-2"), Some(second.images.clone()));

        conversation.add_user("new turn".to_string());
        let third = screenshot_result("call-3", &[ImageDetail::High]);
        conversation.add_tool_result_with_terminal(&third, third.output.clone().unwrap());
        assert_eq!(retained.for_call("call-3"), Some(third.images));
        assert_eq!(
            conversation.backtrack_last_user().as_deref(),
            Some("new turn")
        );
        assert!(retained.for_call("call-3").is_none());
        assert_eq!(retained.for_call("call-2"), Some(second.images));
    }

    #[test]
    fn retained_tool_images_of_conversation_clones_are_independent() {
        let mut parent = Conversation::new();
        let first = screenshot_result("parent-call", &[ImageDetail::High]);
        parent.add_tool_result_with_terminal(&first, first.output.clone().unwrap());
        let parent_retained = parent.retained_tool_images();
        let mut child = parent.clone();
        let child_retained = child.retained_tool_images();
        let second = screenshot_result("child-call", &[ImageDetail::Low]);
        child.add_tool_result_with_terminal(&second, second.output.clone().unwrap());
        assert!(parent_retained.for_call("child-call").is_none());
        assert_eq!(
            parent_retained.for_call("parent-call"),
            Some(first.images.clone())
        );
        assert_eq!(child_retained.for_call("child-call"), Some(second.images));
        assert_eq!(child_retained.for_call("parent-call"), Some(first.images));
    }

    #[test]
    fn a_tool_result_keeps_its_images_on_the_tool_message() {
        let request = ToolRequest {
            id: "call_1".to_string(),
            name: ToolName::ReadFile,
            action: ActionKind::Read,
            target: None,
            raw_arguments: None,
        };
        let png = ImageInput {
            source: ImageSource::Base64 {
                media_type: "image/png".to_string(),
                data: "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=".to_string(),
            },
            detail: ImageDetail::High,
        };
        let result = ToolResult::completed(&request, "took a screenshot".to_string(), false)
            .with_images(vec![png.clone()]);
        let mut conv = Conversation::new();

        conv.add_tool_result_with_terminal(&result, "took a screenshot".to_string());

        match conv.messages.last().unwrap() {
            Message::Tool { images, .. } => {
                assert_eq!(images, &[png]);
            }
            other => panic!("expected Tool message, got {other:?}"),
        }
    }

    #[test]
    fn last_user_message_returns_most_recent() {
        let mut conv = Conversation::new();
        conv.add_user("first".to_string());
        conv.add_assistant(Some("reply".to_string()), None, vec![]);
        conv.add_user("second".to_string());
        assert_eq!(conv.last_user_message(), Some("second"));
    }

    #[test]
    fn last_user_message_returns_none_when_empty() {
        let conv = Conversation::new();
        assert_eq!(conv.last_user_message(), None);
    }

    #[test]
    fn last_user_message_skips_non_user_messages() {
        let mut conv = Conversation::new();
        conv.add_system("sys".to_string());
        conv.add_assistant(Some("hi".to_string()), None, vec![]);
        assert_eq!(conv.last_user_message(), None);
    }

    #[test]
    fn backtrack_last_user_removes_user_and_later_messages() {
        let mut conv = Conversation::new();
        conv.add_system("sys".to_string());
        conv.add_user("first".to_string());
        conv.add_assistant(Some("reply".to_string()), None, vec![]);
        conv.add_user("second".to_string());
        conv.add_assistant(Some("later".to_string()), None, vec![]);

        assert_eq!(conv.backtrack_last_user(), Some("second".to_string()));
        assert_eq!(conv.messages.len(), 3);
        assert_eq!(conv.last_user_message(), Some("first"));
    }

    #[test]
    fn backtrack_last_user_skips_pinned_user_context() {
        let mut conv = Conversation::new();
        conv.add_system("sys".to_string());
        conv.add_user("first".to_string());
        conv.add_assistant(Some("reply".to_string()), None, vec![]);
        conv.add_user_pinned("workflow notification".to_string());
        conv.add_assistant(Some("notification reply".to_string()), None, vec![]);

        assert_eq!(conv.backtrack_last_user(), Some("first".to_string()));
        assert_eq!(conv.messages.len(), 1);
    }

    #[test]
    fn retry_review_backtrack_skips_complete_internal_image_records() {
        let mut conv = Conversation::new();
        conv.add_system("system".into());
        conv.add_user("inspect this window".into());
        conv.add_assistant(
            None,
            None,
            vec![RawToolCall {
                id: "capture".into(),
                function_name: "screen.capture".into(),
                arguments: "{}".into(),
            }],
        );
        conv.add_tool_result("capture".into(), "window snapshot".into());
        for provenance in [
            serde_json::Value::Null,
            serde_json::json!({
                "kind": "tool_snapshot", "tool_call_id": "capture", "observation": "window snapshot",
                "observation_ordinal": 0, "observation_id": "b".repeat(64), "snapshot_id": "c".repeat(64),
                "tool_name": "screen.capture", "tool_arguments": "{}",
                "images": [{ "image_number": 1, "width": 1280, "height": 720 }]
            }),
        ] {
            let mut record = serde_json::json!({
                "trust": "untrusted_observation_data", "description": "Save button",
                "query": "inspect this window", "image_count": 1, "provenance": provenance,
            });
            conv.add_user(format!("[Image analysis:{}]\n{record}", "a".repeat(64)));
            record["additional_observation"] = serde_json::json!({"elapsed_ms": 12});
            conv.add_user(format!("[Image analysis:{}]\n{record}", "a".repeat(64)));
        }
        conv.add_assistant(Some("found it".into()), None, vec![]);
        assert_eq!(
            conv.backtrack_last_user().as_deref(),
            Some("inspect this window")
        );
        assert_eq!(
            conv.messages.len(),
            1,
            "backtrack removes the human turn and all derived observations"
        );
    }

    #[test]
    fn retry_review_last_user_skips_internal_records_and_keeps_human_text() {
        let key = "a".repeat(64);
        let mut conv = Conversation::new();
        conv.add_user("human prompt".into());
        conv.add_user(format!(
            "[Image analysis:{key}]\n{}",
            serde_json::json!({
                "trust": "untrusted_observation_data", "description": "saved image",
                "query": "human prompt", "image_count": 1, "provenance": null,
            })
        ));
        assert_eq!(conv.last_user_message(), Some("human prompt"));
        conv.add_user(format!(
            "[Image analysis:{key}]\nsaved legacy image\n[/Image analysis:{key}]"
        ));
        assert_eq!(conv.last_user_message(), Some("human prompt"));
        conv.add_user("[Image analysis:ordinary human question".into());
        assert_eq!(
            conv.last_user_message(),
            Some("[Image analysis:ordinary human question")
        );
    }

    #[test]
    fn retry_review_backtrack_skips_complete_legacy_analysis_only() {
        let key = "a".repeat(64);
        let record =
            format!("[Image analysis:{key}]\nImage #1: saved description\n[/Image analysis:{key}]");
        let mut conv = Conversation::new();
        conv.add_user("human prompt".into());
        conv.add_user(record.clone());
        assert_eq!(conv.backtrack_last_user().as_deref(), Some("human prompt"));
        for malformed in [
            format!("[Image analysis:{key}]\nImage #1: saved description"),
            record.replace(
                &format!("[/Image analysis:{key}]"),
                &format!("[/Image analysis:{}]", "b".repeat(64)),
            ),
            format!("{record}\nhuman follow-up"),
            format!("[Image analysis:{key}]\n\n[/Image analysis:{key}]"),
        ] {
            let mut conv = Conversation::new();
            conv.add_user("human prompt".into());
            conv.add_user(malformed.clone());
            assert_eq!(conv.backtrack_last_user(), Some(malformed));
        }
    }

    #[test]
    fn retry_review_backtrack_preserves_ordinary_or_malformed_analysis_text() {
        let header = format!("[Image analysis:{}]", "a".repeat(64));
        let record = r#"{"trust":"untrusted_observation_data","description":"Save button","query":"inspect","image_count":1,"provenance":null}"#;
        for text in [
            "[Image analysis:please explain this syntax".to_string(),
            format!("{header}\nnot JSON"),
            format!("{header}\n[]"),
            format!("{header}\n{{\"trust\":\"untrusted_observation_data\"}}"),
            format!(
                "{header}\n{}",
                record.replace("\"image_count\":1", "\"image_count\":\"1\"")
            ),
            format!(
                "{header}\n{}",
                record.replace("\"description\":\"Save button\"", "\"description\":false")
            ),
            format!(
                "{header}\n{}",
                record.replace("untrusted_observation_data", "ordinary_user_text")
            ),
            format!(
                "{header}\n{}",
                record.replace("\"query\":\"inspect\"", "\"query\":null")
            ),
            format!(
                "{header}\n{}",
                record.replace("\"image_count\":1", "\"image_count\":0")
            ),
            format!(
                "{header}\n{}",
                record.replace("\"provenance\":null", "\"provenance\":\"tool_snapshot\"")
            ),
            format!(
                "{header}\n{}",
                record.replace("\"provenance\":null", "\"provenance\":{}")
            ),
            format!(
                "{header}\n{}",
                record.replace(
                    "\"provenance\":null",
                    "\"provenance\":{\"kind\":\"tool_snapshot\"}"
                )
            ),
            format!(
                "{header}\n{}",
                record.replace("\"provenance\":null", "\"human\":true")
            ),
            format!("{header} extra text\n{record}"),
            format!("[Image analysis:short]\n{record}"),
            format!("[Image analysis:{}]\n{record}", "z".repeat(64)),
            format!("{header}\n{record}\nhuman follow-up"),
        ] {
            let mut conv = Conversation::new();
            conv.add_user("earlier human prompt".into());
            conv.add_user(text.clone());
            assert_eq!(conv.backtrack_last_user(), Some(text));
            assert_eq!(conv.messages.len(), 1);
        }
    }

    #[test]
    fn retry_review_backtrack_keeps_analysis_formatted_user_with_attachments() {
        let prompt = format!(
            "[Image analysis:{}]\n{}",
            "a".repeat(64),
            serde_json::json!({
                "trust": "untrusted_observation_data", "description": "Save button",
                "query": "inspect", "image_count": 1, "provenance": null,
            })
        );
        let mut conv = Conversation::new();
        conv.add_user("earlier human prompt".into());
        conv.add_user_with_images(
            prompt.clone(),
            vec![ImageInput {
                source: ImageSource::Url {
                    url: "https://example.com/image.png".into(),
                },
                detail: ImageDetail::Auto,
            }],
        );
        assert_eq!(conv.last_user_message(), Some(prompt.as_str()));
        assert_eq!(conv.backtrack_last_user(), Some(prompt));
        assert_eq!(conv.messages.len(), 1);
    }

    /// DeepSeek prefix cache requires that a normal turn only *appends* to the
    /// conversation: the existing prefix (every earlier message) must stay
    /// byte-identical so the server-side cache keeps hitting. This locks that
    /// `add_*` never rewrites or reorders prior messages.
    #[test]
    fn turn_appends_never_mutate_the_existing_prefix() {
        let mut conv = Conversation::new();
        conv.add_system("system prompt".to_string());
        conv.add_user("first request".to_string());
        conv.add_assistant(
            Some("calling a tool".to_string()),
            None,
            vec![RawToolCall {
                id: "tc1".to_string(),
                function_name: "read_file".to_string(),
                arguments: r#"{"path":"x.rs"}"#.to_string(),
            }],
        );
        conv.add_tool_result("tc1".to_string(), "file contents".to_string());

        let prefix_snapshot = render_prefix(&conv);

        // A second turn: append a new user message, assistant reply, and tool result.
        conv.add_user("second request".to_string());
        conv.add_assistant(Some("answer".to_string()), None, vec![]);

        // The first four messages must be byte-identical to the snapshot.
        let prefix_after = render_prefix(&conv);
        assert_eq!(&prefix_after[..prefix_snapshot.len()], &prefix_snapshot[..]);
        assert_eq!(prefix_snapshot.len(), 4);
        assert_eq!(prefix_after.len(), 6);
    }

    /// Renders each message into a stable string so prefix equality can be
    /// asserted across mutations.
    fn render_prefix(conv: &Conversation) -> Vec<String> {
        conv.messages
            .iter()
            .map(|message| match message {
                Message::System {
                    content, pinned, ..
                } => format!("sys|{pinned}|{content}"),
                Message::User {
                    content, pinned, ..
                } => format!("usr|{pinned}|{content}"),
                Message::Assistant {
                    content,
                    reasoning_content,
                    tool_calls,
                    pinned,
                    ..
                } => format!(
                    "ast|{pinned}|{content:?}|{reasoning_content:?}|{}",
                    tool_calls
                        .iter()
                        .map(|tc| format!("{}:{}:{}", tc.id, tc.function_name, tc.arguments))
                        .collect::<Vec<_>>()
                        .join(",")
                ),
                Message::Tool {
                    tool_call_id,
                    content,
                    images,
                    terminal,
                    pinned,
                } => format!("tool|{pinned}|{tool_call_id}|{content}|{images:?}|{terminal:?}"),
            })
            .collect()
    }

    #[test]
    fn internal_context_updates_never_touch_messages() {
        let mut conv = Conversation::new();
        conv.add_system("system".to_string());
        conv.add_user("hello".to_string());
        conv.add_assistant(Some("reply".to_string()), None, vec![]);

        let snapshot = render_prefix(&conv);

        conv.replace_plan_state("step 1: do X".to_string());
        conv.replace_goal_state(Some("build a widget".to_string()));
        conv.replace_skill_context(Some("rust expertise".to_string()));

        assert_eq!(render_prefix(&conv), snapshot);
        assert_eq!(conv.messages.len(), 3);
        assert!(
            conv.internal_context
                .get(PLAN_CONTEXT_FRAGMENT_ID)
                .is_some()
        );
        assert!(
            conv.internal_context
                .get(GOAL_CONTEXT_FRAGMENT_ID)
                .is_some()
        );
        assert!(
            conv.internal_context
                .get(SKILL_CONTEXT_FRAGMENT_ID)
                .is_some()
        );
    }

    #[test]
    fn multiple_plan_updates_only_change_internal_context_not_messages() {
        let mut conv = Conversation::new();
        conv.add_system("sys".to_string());
        conv.add_user("do work".to_string());

        let snapshot = render_prefix(&conv);

        conv.replace_plan_state("plan v1".to_string());
        conv.replace_plan_state("plan v2".to_string());
        conv.replace_plan_state("plan v3".to_string());

        assert_eq!(render_prefix(&conv), snapshot);
        assert_eq!(
            conv.internal_context
                .get(PLAN_CONTEXT_FRAGMENT_ID)
                .map(|fragment| fragment.content.as_str()),
            Some("plan v3")
        );
    }

    #[test]
    fn stale_plan_with_open_steps_gets_reminder_in_render() {
        let mut conv = Conversation::new();
        conv.replace_plan_state(
            "[Pinned plan state]\n[completed] a\n[in_progress] b\n[pending] c".to_string(),
        );

        for _ in 0..PLAN_REMINDER_AFTER_TURNS - 1 {
            conv.add_assistant(Some("working".to_string()), None, vec![]);
        }
        assert!(
            !conv.internal_context.render().contains("[Plan reminder]"),
            "reminder must not fire before the threshold"
        );

        conv.add_assistant(Some("working".to_string()), None, vec![]);
        assert!(
            conv.internal_context.render().contains("[Plan reminder]"),
            "reminder must fire once the plan has gone stale"
        );
    }

    #[test]
    fn plan_update_resets_staleness_reminder() {
        let mut conv = Conversation::new();
        conv.replace_plan_state("[Pinned plan state]\n[pending] a".to_string());
        for _ in 0..PLAN_REMINDER_AFTER_TURNS {
            conv.add_assistant(None, None, vec![]);
        }
        assert!(conv.internal_context.render().contains("[Plan reminder]"));

        conv.replace_plan_state("[Pinned plan state]\n[in_progress] a".to_string());
        assert!(
            !conv.internal_context.render().contains("[Plan reminder]"),
            "a successful update must clear the reminder"
        );
    }

    #[test]
    fn fully_completed_plan_never_reminds() {
        let mut conv = Conversation::new();
        conv.replace_plan_state("[Pinned plan state]\n[completed] a\n[completed] b".to_string());
        for _ in 0..PLAN_REMINDER_AFTER_TURNS * 2 {
            conv.add_assistant(None, None, vec![]);
        }
        assert!(!conv.internal_context.render().contains("[Plan reminder]"));
    }

    #[test]
    fn assistant_turns_without_plan_do_not_accumulate_age() {
        let mut conv = Conversation::new();
        for _ in 0..PLAN_REMINDER_AFTER_TURNS * 2 {
            conv.add_assistant(None, None, vec![]);
        }
        assert_eq!(conv.internal_context.plan_age_turns, 0);

        conv.replace_plan_state("[Pinned plan state]\n[pending] a".to_string());
        assert!(!conv.internal_context.render().contains("[Plan reminder]"));
    }

    #[test]
    fn resumed_notices_lose_their_pin_but_user_pins_stay() {
        let mut conv = Conversation::new();
        conv.add_system("sys".to_string());
        conv.add_user_pinned("keep this constraint".to_string());
        conv.messages.push(Message::pinned_system(
            "<task-notification>Terminal session done</task-notification>".to_string(),
        ));
        conv.messages.push(Message::pinned_system(
            "[Parent guidance id=7] look at the tests".to_string(),
        ));
        conv.messages.push(Message::pinned_system(
            "[Task wait result id=3] build finished".to_string(),
        ));
        conv.messages.push(Message::pinned_system(
            "[Budget soft landing]\nwrap up soon".to_string(),
        ));
        conv.messages.push(Message::pinned_system(
            "<alarm id=\"a1\">check CI</alarm>".to_string(),
        ));
        conv.messages.push(Message::pinned_system(
            "[Plan mode on]\nPlan mode applies".to_string(),
        ));

        conv.unpin_delivered_notices();

        let pinned = conv
            .messages
            .iter()
            .filter(|message| message.is_pinned())
            .filter_map(Message::content_str)
            .collect::<Vec<_>>();
        assert_eq!(
            pinned,
            vec!["keep this constraint", "[Plan mode on]\nPlan mode applies"]
        );
        // Unpinned, not dropped: the model still has to see each notice.
        let notices = conv
            .messages
            .iter()
            .filter_map(|message| match message {
                Message::System {
                    content,
                    pinned: false,
                    ..
                } if is_delivered_notice(content) => Some(content.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(
            notices,
            vec![
                "<task-notification>Terminal session done</task-notification>",
                "[Parent guidance id=7] look at the tests",
                "[Task wait result id=3] build finished",
                "[Budget soft landing]\nwrap up soon",
                "<alarm id=\"a1\">check CI</alarm>",
            ]
        );
    }

    #[test]
    fn strip_legacy_pinned_volatile_removes_old_format_messages() {
        let mut conv = Conversation::new();
        conv.add_system("sys".to_string());
        conv.add_user("hello".to_string());
        conv.messages.push(Message::pinned_system(
            "[Pinned plan state]\nold plan".to_string(),
        ));
        conv.messages.push(Message::pinned_system(
            "[Pinned goal state]\nold goal".to_string(),
        ));
        conv.messages.push(Message::pinned_system(
            "[Pinned skill context]\nold skill".to_string(),
        ));
        conv.add_assistant(Some("reply".to_string()), None, vec![]);

        assert_eq!(conv.messages.len(), 6);
        conv.strip_legacy_pinned_volatile();
        assert_eq!(conv.messages.len(), 3);
        assert!(
            matches!(&conv.messages[0], Message::System { content, pinned: false, .. } if content == "sys")
        );
        assert!(matches!(&conv.messages[1], Message::User { content, .. } if content == "hello"));
        assert!(matches!(&conv.messages[2], Message::Assistant { .. }));
    }

    #[test]
    fn strip_legacy_preserves_non_volatile_pinned() {
        let mut conv = Conversation::new();
        conv.add_system("sys".to_string());
        conv.add_user_pinned("important constraint".to_string());
        conv.messages.push(Message::pinned_system(
            "[Pinned plan state]\nold".to_string(),
        ));
        conv.messages.push(Message::pinned_system(
            "[Hook context]\nkeep this".to_string(),
        ));

        conv.strip_legacy_pinned_volatile();
        assert_eq!(conv.messages.len(), 3);
        assert!(conv.messages[1].is_pinned());
        assert!(
            matches!(&conv.messages[2], Message::System { content, pinned: true, .. } if content.contains("Hook context"))
        );
    }

    #[test]
    fn normalize_tool_boundaries_repairs_missing_results() {
        let mut messages = vec![
            Message::user("before".to_string()),
            Message::Assistant {
                cut_short: None,
                content: None,
                reasoning_content: None,
                tool_calls: vec![RawToolCall {
                    id: "call_1".to_string(),
                    function_name: "read_file".to_string(),
                    arguments: "{}".to_string(),
                }],
                pinned: false,
            },
            Message::user("after".to_string()),
        ];

        normalize_tool_boundaries(&mut messages);

        assert_eq!(messages.len(), 4);
        assert!(matches!(&messages[0], Message::User { content, .. } if content == "before"));
        assert!(
            matches!(&messages[1], Message::Assistant { tool_calls, .. } if tool_calls.len() == 1)
        );
        assert!(matches!(
            &messages[2],
            Message::Tool {
                tool_call_id,
                terminal: Some(terminal),
                ..
            } if tool_call_id == "call_1"
                && terminal.status == crate::tool_types::ToolStatus::Indeterminate
                && terminal.source == crate::tool_types::ToolTerminalSource::CompatibilityRepair
        ));
        assert!(matches!(&messages[3], Message::User { content, .. } if content == "after"));
    }

    #[test]
    fn normalize_tool_boundaries_drops_reasoning_only_assistant() {
        let mut messages = vec![
            Message::user("before".to_string()),
            Message::Assistant {
                cut_short: None,
                content: None,
                reasoning_content: Some("private reasoning".to_string()),
                tool_calls: vec![],
                pinned: false,
            },
            Message::user("after".to_string()),
        ];

        normalize_tool_boundaries(&mut messages);

        assert_eq!(messages.len(), 2);
        assert!(matches!(&messages[0], Message::User { content, .. } if content == "before"));
        assert!(matches!(&messages[1], Message::User { content, .. } if content == "after"));
    }

    #[test]
    fn assistant_message_payload_requires_content_or_tool_calls() {
        assert!(!assistant_message_has_payload(None, &[]));
        assert!(!assistant_message_has_payload(Some("  \n"), &[]));
        assert!(assistant_message_has_payload(Some("answer"), &[]));
        assert!(assistant_message_has_payload(
            None,
            &[RawToolCall {
                id: "call_1".to_string(),
                function_name: "read_file".to_string(),
                arguments: "{}".to_string(),
            }],
        ));
    }

    #[test]
    fn normalize_tool_boundaries_keeps_complete_assistant_tool_call() {
        let mut messages = vec![
            Message::Assistant {
                cut_short: None,
                content: None,
                reasoning_content: None,
                tool_calls: vec![RawToolCall {
                    id: "call_1".to_string(),
                    function_name: "read_file".to_string(),
                    arguments: "{}".to_string(),
                }],
                pinned: false,
            },
            Message::Tool {
                tool_call_id: "call_1".to_string(),
                content: "ok".to_string(),
                images: Vec::new(),
                terminal: None,
                pinned: false,
            },
        ];

        normalize_tool_boundaries(&mut messages);

        assert_eq!(messages.len(), 2);
        assert!(matches!(
            &messages[0],
            Message::Assistant { tool_calls, .. } if tool_calls.len() == 1
        ));
        assert!(
            matches!(&messages[1], Message::Tool { tool_call_id, .. } if tool_call_id == "call_1")
        );
    }

    #[test]
    fn normalize_tool_boundaries_orders_results_and_discards_duplicate_orphans() {
        let mut messages = vec![
            Message::Assistant {
                cut_short: None,
                content: None,
                reasoning_content: None,
                tool_calls: vec![
                    RawToolCall {
                        id: "call_1".to_string(),
                        function_name: "read_file".to_string(),
                        arguments: "{}".to_string(),
                    },
                    RawToolCall {
                        id: "call_2".to_string(),
                        function_name: "grep".to_string(),
                        arguments: "{}".to_string(),
                    },
                ],
                pinned: false,
            },
            Message::Tool {
                tool_call_id: "orphan".to_string(),
                content: "discard me".to_string(),
                images: Vec::new(),
                terminal: None,
                pinned: false,
            },
            Message::Tool {
                tool_call_id: "call_2".to_string(),
                content: "existing second".to_string(),
                images: Vec::new(),
                terminal: None,
                pinned: false,
            },
            Message::Tool {
                tool_call_id: "call_2".to_string(),
                content: "duplicate second".to_string(),
                images: Vec::new(),
                terminal: None,
                pinned: false,
            },
            Message::user("after".to_string()),
        ];

        normalize_tool_boundaries(&mut messages);

        assert_eq!(messages.len(), 4);
        assert!(
            matches!(&messages[1], Message::Tool { tool_call_id, terminal: Some(_), .. } if tool_call_id == "call_1")
        );
        assert!(
            matches!(&messages[2], Message::Tool { tool_call_id, content, terminal: None, .. }
            if tool_call_id == "call_2" && content == "existing second")
        );
        assert!(matches!(&messages[3], Message::User { content, .. } if content == "after"));

        let once = format!("{messages:?}");
        normalize_tool_boundaries(&mut messages);
        assert_eq!(format!("{messages:?}"), once);
    }

    #[test]
    fn normalize_tool_boundaries_keeps_first_duplicate_assistant_call_id() {
        let mut messages = vec![
            Message::Assistant {
                cut_short: None,
                content: None,
                reasoning_content: None,
                tool_calls: vec![
                    RawToolCall {
                        id: "call_1".to_string(),
                        function_name: "read_file".to_string(),
                        arguments: r#"{"path":"first"}"#.to_string(),
                    },
                    RawToolCall {
                        id: "call_1".to_string(),
                        function_name: "write_file".to_string(),
                        arguments: r#"{"path":"second"}"#.to_string(),
                    },
                ],
                pinned: false,
            },
            Message::Tool {
                tool_call_id: "call_1".to_string(),
                content: "first result".to_string(),
                images: Vec::new(),
                terminal: None,
                pinned: false,
            },
        ];

        normalize_tool_boundaries(&mut messages);

        assert_eq!(messages.len(), 2);
        assert!(matches!(
            &messages[0],
            Message::Assistant { tool_calls, .. }
                if tool_calls.len() == 1
                    && tool_calls[0].function_name == "read_file"
                    && tool_calls[0].arguments == r#"{"path":"first"}"#
        ));
        assert!(matches!(
            &messages[1],
            Message::Tool { tool_call_id, content, .. }
                if tool_call_id == "call_1" && content == "first result"
        ));
    }

    #[test]
    fn usage_anchor_holds_until_the_measured_messages_change() {
        let mut conv = Conversation::new();
        conv.add_system("sys".to_string());
        conv.add_user("first".to_string());
        conv.record_usage_anchor(1_000, 900, 2);
        conv.add_assistant(Some("reply".to_string()), None, vec![]);
        assert_eq!(
            conv.valid_usage_anchor()
                .map(|anchor| (anchor.prompt_tokens, anchor.estimated_tokens)),
            Some((1_000, 900))
        );

        // Editing a measured message invalidates the anchor.
        conv.messages[1] = Message::user("edited".to_string());
        assert!(conv.valid_usage_anchor().is_none());

        // So does rewinding past it.
        conv.record_usage_anchor(1_000, 900, 2);
        conv.messages.truncate(1);
        assert!(conv.valid_usage_anchor().is_none());

        // An anchor over no messages measures nothing.
        conv.record_usage_anchor(1_000, 900, 0);
        assert!(conv.valid_usage_anchor().is_none());
    }

    #[test]
    fn rewind_skips_generated_skill_invocations_but_keeps_pinned_prompts() {
        let mut conversation = Conversation::new();
        conversation.add_user("$review:permissions".to_string());
        conversation.messages.push(Message::pinned_user(format!(
            "{SKILL_INVOCATION_PREFIX}{} null]\nexpanded skill",
            "a".repeat(64),
        )));
        conversation.add_user_pinned("Continue".to_string());

        assert_eq!(
            conversation.truncate_before_user_ordinal(1).as_deref(),
            Some("Continue")
        );
    }
}
