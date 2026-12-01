use std::io;
#[cfg(test)]
use std::path::Path;
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use orca_approval::ApprovalPolicy;
use orca_core::cancel::CancelToken;
use orca_core::config::{ProviderKind, RunConfig};
use orca_core::conversation::{Conversation, CutShort, Message, assistant_message_has_payload};
use orca_core::event_schema::{EventFactory, RunStatus};
use orca_core::event_sink::EventSink;
use orca_core::model::{ImageRouteDecision, VISION_MODEL};
use orca_core::provider_types::{
    PartialReply, ProviderError, ProviderErrorKind, ProviderResponse, ProviderStep, Usage,
};
#[cfg(test)]
use orca_core::subagent_types::SubagentType;
use orca_core::thread_item_projection::ModelResponseIdentity;
#[cfg(test)]
use orca_mcp::McpRegistry;
use orca_provider::{ProviderConfig, ProviderStreamEvent, context};

use crate::agent_child::ChildAgentExecutor;
use crate::background_turn::RuntimeTurnContinuation;
use crate::compaction::{
    RuntimeCompactionPolicy, RuntimeCompactionRetryDecision, RuntimeCompactionRetryState,
    RuntimeCompactionStep,
};
use crate::cost::CostTracker;
use crate::extension::RuntimeExtensionContext;
use crate::hooks::{HookRunner, conversation_with_hook_context};
#[cfg(test)]
use crate::image_routing::prepare_image_conversation;
use crate::image_routing::prepare_image_conversation_with_usage;
#[cfg(test)]
use crate::instructions::ProjectInstructions;
use crate::lifecycle::{
    AgentLoopResult, RuntimeTaskActor, RuntimeTurnContext, RuntimeTurnStartError, TurnEndReason,
};
#[cfg(test)]
use crate::memory::MemoryBlock;
use crate::model_response::RuntimeModelResponse;
use crate::operation_context::OperationContext;
use crate::provider_retry::{ProviderRetryDecision, ProviderRetryPolicy};
use crate::provider_stream::RuntimeProviderSuspension;
use crate::runtime_conversation_bootstrap::RuntimePreparedConversation;
use crate::runtime_directive::conversation_with_runtime_system_messages;
use crate::runtime_steer::{RuntimeSteerInput, RuntimeSteerStep};
use crate::runtime_turn_kernel::RuntimeTurnKernel;
use crate::session::record_assistant_response_for_agent;
use crate::step_context::{
    RuntimeSamplingRequestState, RuntimeStepCapabilitySnapshot, RuntimeStepContext,
    RuntimeStepSnapshot,
};
use crate::tasks::TaskRegistry;
use crate::terminal_service::TerminalService;
use crate::thread_store::SessionWriter;
use crate::tool_invocation::{AgentToolPolicyContext, tool_requests_from_provider_steps};
use crate::tool_turn::{
    RuntimeToolTurnsContext, RuntimeToolTurnsExecutors, RuntimeToolTurnsIo, ToolTurnOutcome,
    run_tool_turns,
};
use crate::workflow::runner::SharedEventBuffer;
use crate::workflow_execution::BackgroundWorkflowRun;

pub(crate) struct RuntimeProviderErrorResultStep;
pub(crate) struct RuntimeProviderErrorStep {
    compaction_retry: RuntimeCompactionRetryState,
}
pub(crate) struct RuntimeProviderTurnResultStep;
pub(crate) struct RuntimeProviderTurnResultResultStep;

#[derive(Default)]
pub(crate) struct RuntimeProviderTurnStep {
    alarms: Option<Arc<crate::AlarmStore>>,
    terminal: Option<Arc<TerminalService>>,
}
pub(crate) struct RuntimeProviderResponseStep;
pub(crate) struct RuntimeProviderResponseResultStep;
pub(crate) struct RuntimeTurnProviderCycleStep {
    provider_error_step: RuntimeProviderErrorStep,
}

fn attach_provider_observation(
    draft: &mut orca_core::event_schema::EventDraft,
    response: &RuntimeModelResponse,
) {
    if let Some(observation) = &response.observation {
        draft.payload["observation"] =
            serde_json::to_value(observation).expect("provider observation serializes");
    }
}

fn elapsed_millis(started: Instant) -> u64 {
    u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX)
}

// Convert only configured remaining time to an absolute deadline.
fn retry_deadline_from_remaining(now: Instant, remaining: Option<Duration>) -> Option<Instant> {
    // Overflow of a finite limit must not turn into an unlimited operation.
    // Fail closed at now; ordinary representable deadlines remain exact.
    remaining.map(|remaining| now.checked_add(remaining).unwrap_or(now))
}

const PROVIDER_STEP_BATCH_LIMIT: usize = 32;
const PROVIDER_STEP_BATCH_MAX_DELAY: Duration = Duration::from_millis(16);

struct ProviderStepBatcher<'a> {
    ingress: Option<&'a dyn crate::runtime_surface::RuntimeProviderResponseIngress>,
    identity: ModelResponseIdentity,
    pending: Vec<ProviderStep>,
    started_at: Instant,
    cancel: &'a CancelToken,
    delivered: PartialReply,
}

impl<'a> ProviderStepBatcher<'a> {
    fn new(
        ingress: Option<&'a dyn crate::runtime_surface::RuntimeProviderResponseIngress>,
        identity: &ModelResponseIdentity,
        cancel: &'a CancelToken,
    ) -> Self {
        Self {
            ingress,
            identity: identity.clone(),
            pending: Vec::with_capacity(PROVIDER_STEP_BATCH_LIMIT),
            started_at: Instant::now(),
            cancel,
            delivered: PartialReply {
                content: String::new(),
                reasoning: None,
            },
        }
    }

    fn push(&mut self, step: ProviderStep) -> io::Result<()> {
        if self.ingress.is_none() {
            extend_partial_reply(&mut self.delivered, &step);
            return Ok(());
        }
        if self.pending.is_empty() {
            self.started_at = Instant::now();
        }
        self.pending.push(step);
        if self.pending.len() >= PROVIDER_STEP_BATCH_LIMIT
            || self.started_at.elapsed() >= PROVIDER_STEP_BATCH_MAX_DELAY
        {
            self.flush()?;
        }
        Ok(())
    }

    fn flush_if_due(&mut self) -> io::Result<()> {
        if !self.pending.is_empty() && self.started_at.elapsed() >= PROVIDER_STEP_BATCH_MAX_DELAY {
            self.flush()?;
        }
        Ok(())
    }

    fn flush(&mut self) -> io::Result<()> {
        if self.pending.is_empty() {
            return Ok(());
        }
        let Some(ingress) = self.ingress else {
            self.pending.clear();
            return Ok(());
        };
        // Only acknowledge text that the surface accepted before cancellation.
        match ingress.publish_provider_steps(&self.identity, &self.pending) {
            Ok(()) => {
                for step in &self.pending {
                    extend_partial_reply(&mut self.delivered, step);
                }
            }
            Err(_) if self.cancel.is_cancelled() => {}
            Err(error) => return Err(error),
        }
        self.pending.clear();
        self.started_at = Instant::now();
        Ok(())
    }
}

pub(crate) fn extend_partial_reply(reply: &mut PartialReply, step: &ProviderStep) {
    match step {
        ProviderStep::MessageDelta(text) => reply.content.push_str(text),
        ProviderStep::ReasoningDelta(text) if !text.is_empty() => {
            reply
                .reasoning
                .get_or_insert_with(String::new)
                .push_str(text);
        }
        _ => {}
    }
}

pub(crate) struct RuntimeProviderCycleInput<'a, 'runtime, W: io::Write> {
    pub(crate) actor: &'a mut RuntimeTaskActor<'runtime>,
    pub(crate) operation: &'a mut OperationContext,
    pub(crate) provider: ProviderKind,
    pub(crate) continuation: Option<RuntimeTurnContinuation>,
    pub(crate) turn_context: RuntimeTurnContext<'a>,
    pub(crate) turn_provider_config: &'a ProviderConfig,
    pub(crate) image_route: ImageRouteDecision,
    pub(crate) runtime_system_messages: &'a [String],
    pub(crate) context_config: &'a context::ContextConfig,
    pub(crate) capabilities: RuntimeStepCapabilitySnapshot<'a>,
    pub(crate) cost_tracker: &'a mut CostTracker,
    pub(crate) events: &'a mut EventFactory,
    pub(crate) sink: &'a mut EventSink<W>,
    pub(crate) conversation: &'a mut RuntimePreparedConversation<'runtime>,
    pub(crate) config: &'a RunConfig,
    pub(crate) tool_policy: AgentToolPolicyContext<'a>,
    pub(crate) policy: &'a ApprovalPolicy,
    pub(crate) extensions: RuntimeExtensionContext<'a>,
    pub(crate) background_workflows: &'a mut Vec<BackgroundWorkflowRun>,
}

pub(crate) struct RuntimeProviderTurnInput<'a, 'runtime, W: io::Write> {
    pub(crate) actor: &'a mut RuntimeTaskActor<'runtime>,
    pub(crate) operation: &'a mut OperationContext,
    pub(crate) provider: ProviderKind,
    pub(crate) runtime_system_messages: &'a [String],
    pub(crate) provider_config: &'a ProviderConfig,
    pub(crate) image_route: ImageRouteDecision,
    pub(crate) turn_context: RuntimeTurnContext<'a>,
    pub(crate) hooks: &'a HookRunner,
    pub(crate) cancel: &'a CancelToken,
    /// This request's budget: the reply reservation to trim per request, and
    /// the compaction line the local `context.updated` event reports against.
    pub(crate) context_config: &'a context::ContextConfig,
    pub(crate) io: RuntimeProviderTurnIo<'a, W>,
}

pub(crate) struct RuntimeProviderTurnIo<'a, W: io::Write> {
    pub(crate) conversation: &'a mut Conversation,
    pub(crate) cost_tracker: &'a mut CostTracker,
    pub(crate) events: &'a mut EventFactory,
    pub(crate) sink: &'a mut EventSink<W>,
    pub(crate) history_writer: Option<&'a mut SessionWriter>,
}

pub(crate) struct RuntimeProviderResponseInput<'a, W: io::Write> {
    pub(crate) step_context: RuntimeStepContext<'a>,
    pub(crate) sampling_state: &'a mut RuntimeSamplingRequestState,
    pub(crate) operation: &'a mut OperationContext,
    pub(crate) io: RuntimeProviderResponseIo<'a, W>,
}

pub(crate) struct RuntimeProviderResponseIo<'a, W: io::Write> {
    pub(crate) events: &'a mut EventFactory,
    pub(crate) sink: &'a mut EventSink<W>,
    pub(crate) conversation: &'a mut Conversation,
    pub(crate) history_writer: Option<&'a mut SessionWriter>,
    pub(crate) cost_tracker: &'a mut CostTracker,
    pub(crate) background_workflows: &'a mut Vec<BackgroundWorkflowRun>,
    pub(crate) checkpoint_observer:
        Option<&'a dyn crate::child_agent_types::ChildAgentCheckpointSink>,
}

pub(crate) struct RuntimeProviderResponseExecutors {
    pub(crate) workflow_child_executor: ChildAgentExecutor<SharedEventBuffer>,
    pub(crate) batch_child_executor: ChildAgentExecutor<io::Sink>,
}

pub(crate) enum RuntimeProviderTurnOutput {
    Response(RuntimeModelResponse),
    Terminal(RuntimeTurnStartError),
    Suspended(RuntimeProviderSuspension),
}

pub(crate) enum RuntimeProviderErrorOutcome {
    ContinueAfterCompaction,
    Failed(String),
    NoError,
}

pub(crate) enum RuntimeProviderResponseOutcome {
    Continue,
    Success {
        final_message: Option<String>,
    },
    Return {
        status: RunStatus,
        error: Option<String>,
        /// Typed operation terminal when the tool turn ended in a budget
        /// stop (already committed durably by the operation context).
        terminal: Option<orca_core::budget::OperationTerminal>,
    },
}

pub(crate) enum RuntimeProviderErrorStepOutcome {
    ContinueAfterCompaction,
    Failed(RuntimeTurnStartError),
    NoError,
}

pub(crate) enum RuntimeProviderErrorResult {
    ContinueTurn,
    ContinueLoop,
    Return(AgentLoopResult),
}

pub(crate) enum RuntimeProviderTurnResultOutcome {
    Response(RuntimeModelResponse),
    Failed(RuntimeTurnStartError),
    Suspended(RuntimeProviderSuspension),
}

pub(crate) enum RuntimeProviderTurnResultResult {
    Response(RuntimeModelResponse),
    Return(AgentLoopResult),
    Suspended(RuntimeProviderSuspension),
}

pub(crate) enum RuntimeProviderResponseResult {
    Continue,
    Return(AgentLoopResult),
}

pub(crate) enum RuntimeTurnProviderCycleResult {
    ContinueLoop,
    ContinueTurn,
    Return(AgentLoopResult),
    Suspended(RuntimeProviderSuspension),
}

impl RuntimeProviderErrorResultStep {
    pub(crate) fn new() -> Self {
        Self
    }

    pub(crate) fn fold(
        &self,
        outcome: RuntimeProviderErrorStepOutcome,
    ) -> RuntimeProviderErrorResult {
        match outcome {
            RuntimeProviderErrorStepOutcome::NoError => RuntimeProviderErrorResult::ContinueTurn,
            RuntimeProviderErrorStepOutcome::ContinueAfterCompaction => {
                RuntimeProviderErrorResult::ContinueLoop
            }
            RuntimeProviderErrorStepOutcome::Failed(error) => {
                RuntimeProviderErrorResult::Return(AgentLoopResult::from(error))
            }
        }
    }
}

impl RuntimeProviderErrorStep {
    pub(crate) fn new() -> Self {
        Self {
            compaction_retry: RuntimeCompactionRetryState::default(),
        }
    }

    pub(crate) fn handle<W: io::Write>(
        &mut self,
        response: &ProviderResponse,
        compaction: &mut RuntimeCompactionStep<'_, W>,
        conversation: &mut Conversation,
    ) -> io::Result<RuntimeProviderErrorStepOutcome> {
        match RuntimeProviderTurnStep::new().handle_provider_error(
            response,
            compaction,
            conversation,
            &self.compaction_retry,
        )? {
            RuntimeProviderErrorOutcome::ContinueAfterCompaction => {
                self.compaction_retry.record_prompt_too_long_retry();
                Ok(RuntimeProviderErrorStepOutcome::ContinueAfterCompaction)
            }
            RuntimeProviderErrorOutcome::Failed(message) => {
                self.compaction_retry.reset();
                Ok(RuntimeProviderErrorStepOutcome::Failed(
                    RuntimeTurnStartError {
                        status: RunStatus::Failed,
                        reason: TurnEndReason::Unclassified,
                        message,
                        max_cost_usd_micros: 0,
                        terminal: None,
                    },
                ))
            }
            RuntimeProviderErrorOutcome::NoError => {
                self.compaction_retry.reset();
                Ok(RuntimeProviderErrorStepOutcome::NoError)
            }
        }
    }

    #[cfg(test)]
    fn mark_reactive_compacted_for_test(&mut self) {
        self.compaction_retry.record_prompt_too_long_retry();
    }

    #[cfg(test)]
    fn reactive_compacted_for_test(&self) -> bool {
        self.compaction_retry.has_prompt_too_long_retry()
    }
}

impl RuntimeProviderTurnResultStep {
    pub(crate) fn new() -> Self {
        Self
    }

    pub(crate) fn fold<W: io::Write>(
        &mut self,
        provider_turn: RuntimeProviderTurnOutput,
        events: &mut EventFactory,
        sink: &mut EventSink<W>,
        emit_deltas: bool,
    ) -> io::Result<RuntimeProviderTurnResultOutcome> {
        match provider_turn {
            RuntimeProviderTurnOutput::Response(response) => {
                Ok(RuntimeProviderTurnResultOutcome::Response(response))
            }
            RuntimeProviderTurnOutput::Terminal(error) => {
                if emit_deltas && error.status != RunStatus::Cancelled {
                    sink.emit(events.error(&error.message))?;
                }
                Ok(RuntimeProviderTurnResultOutcome::Failed(error))
            }
            RuntimeProviderTurnOutput::Suspended(suspension) => {
                Ok(RuntimeProviderTurnResultOutcome::Suspended(suspension))
            }
        }
    }
}

impl RuntimeProviderTurnResultResultStep {
    pub(crate) fn new() -> Self {
        Self
    }

    pub(crate) fn fold(
        &self,
        outcome: RuntimeProviderTurnResultOutcome,
    ) -> RuntimeProviderTurnResultResult {
        match outcome {
            RuntimeProviderTurnResultOutcome::Response(response) => {
                RuntimeProviderTurnResultResult::Response(response)
            }
            RuntimeProviderTurnResultOutcome::Failed(error) => {
                RuntimeProviderTurnResultResult::Return(AgentLoopResult::from(error))
            }
            RuntimeProviderTurnResultOutcome::Suspended(suspension) => {
                RuntimeProviderTurnResultResult::Suspended(suspension)
            }
        }
    }
}

fn opening_notice_position(conversation: &Conversation, prompt: &str) -> Option<usize> {
    let position = conversation.provider_turn_start(&conversation.messages)?;
    if matches!(&conversation.messages[position], Message::User { content, .. } if content == prompt)
        && !conversation.messages[position + 1..]
            .iter()
            .any(|message| matches!(message, Message::Assistant { .. } | Message::Tool { .. }))
    {
        Some(position)
    } else {
        None
    }
}

fn insert_request_notices(
    conversation: &mut Conversation,
    notices: &[String],
    prompt: Option<&str>,
) {
    let position = prompt
        .and_then(|prompt| opening_notice_position(conversation, prompt))
        .unwrap_or(conversation.messages.len());
    conversation.messages.splice(
        position..position,
        notices.iter().cloned().map(Message::system),
    );
}

impl RuntimeProviderTurnStep {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn run<W: io::Write>(
        &mut self,
        input: RuntimeProviderTurnInput<'_, '_, W>,
    ) -> io::Result<RuntimeProviderTurnOutput> {
        let RuntimeProviderTurnIo {
            conversation,
            cost_tracker,
            events,
            sink,
            mut history_writer,
        } = input.io;
        crate::instructions::refresh_nested_instructions(conversation, input.turn_context.cwd);
        let cwd_display = input.turn_context.cwd.display().to_string();
        let emit_deltas = input.turn_context.emit_deltas;
        let pre_model_outcome = match input.actor.run_pre_model_hook_with_cancel(
            input.hooks,
            &cwd_display,
            Some(input.cancel),
        ) {
            Ok(outcome) => outcome,
            Err(error) => return Ok(RuntimeProviderTurnOutput::terminal(error)),
        };
        if input.cancel.is_cancelled() {
            return cancelled_provider_turn(emit_deltas, events, sink);
        }

        RuntimeSteerStep::new().apply(RuntimeSteerInput {
            turn_context: input.turn_context.clone(),
            conversation,
            history_writer: history_writer.as_deref_mut(),
        })?;
        let mut image_io_error = None;
        let mut image_usage_error = None;
        let mut image_budget_stop = None;
        let prepared_images = prepare_image_conversation_with_usage(
            conversation,
            input.image_route,
            input.provider,
            input.provider_config,
            input.cancel,
            |usage| {
                let settled = (|| -> io::Result<()> {
                    if let Some(usage) = usage.filter(|usage| !usage.is_empty()) {
                        let main_model = input.provider_config.model.as_deref();
                        let spent_before =
                            crate::cost::usd_to_micros(cost_tracker.totals().estimated_cost_usd);
                        cost_tracker.set_model(Some(VISION_MODEL));
                        let recorded = input.actor.record_usage(usage, cost_tracker, None);
                        cost_tracker.set_model(main_model);
                        let totals = match recorded {
                            Ok(totals) => totals,
                            Err(error) => {
                                image_usage_error = Some(error);
                                return Ok(());
                            }
                        };
                        let spent_total = crate::cost::usd_to_micros(totals.estimated_cost_usd);
                        let delta = spent_total.saturating_sub(spent_before);
                        if delta > 0 {
                            // Each returned response is a separate bill, even
                            // when this turn is retried after preparation fails.
                            let accounting_id = format!(
                                "image-analysis:{}",
                                orca_core::thread_identity::ConversationItemId::new()
                            );
                            if let Err(stop) = input
                                .operation
                                .record_cost_usd_micros(delta, &accounting_id)?
                            {
                                image_budget_stop = Some(stop);
                            }
                        }
                        // The response that exhausted the budget (or failed)
                        // still publishes its confirmed cumulative usage.
                        if emit_deltas {
                            sink.emit(events.usage_updated(totals))?;
                            if let Some(writer) = history_writer.as_deref_mut() {
                                writer.append_usage(totals)?;
                            }
                        }
                    }
                    if image_budget_stop.is_none()
                        && let Err(stop) = input.operation.sync_wall_time()?
                    {
                        image_budget_stop = Some(stop);
                    }
                    Ok(())
                })();
                if let Err(error) = settled {
                    image_io_error = Some(error);
                }
                if image_io_error.is_some()
                    || image_usage_error.is_some()
                    || image_budget_stop.is_some()
                {
                    Err("image analysis stopped during usage settlement".to_string())
                } else {
                    Ok(())
                }
            },
        );
        if let Some(error) = image_io_error {
            return Err(error);
        }
        if let Some(stop) = image_budget_stop {
            let terminal = input.operation.commit_budget_stop_with_boundary(
                input.turn_context.turn_id.as_str(),
                events.run_id(),
                history_writer.as_deref_mut(),
                &cost_tracker.totals(),
                None,
                stop,
            )?;
            return Ok(RuntimeProviderTurnOutput::terminal(RuntimeTurnStartError {
                status: RunStatus::Failed,
                reason: TurnEndReason::CostBudgetExhausted,
                message: "budget stopped during image analysis".to_string(),
                max_cost_usd_micros: 0,
                terminal: Some(terminal),
            }));
        }
        if let Some(error) = image_usage_error {
            return Ok(RuntimeProviderTurnOutput::terminal(error));
        }
        let mut prepared_images = match prepared_images {
            Ok(prepared) => prepared,
            Err(error) => {
                return Ok(RuntimeProviderTurnOutput::terminal(RuntimeTurnStartError {
                    status: if input.cancel.is_cancelled() {
                        RunStatus::Cancelled
                    } else {
                        RunStatus::Failed
                    },
                    reason: TurnEndReason::Unclassified,
                    message: error.message,
                    max_cost_usd_micros: 0,
                    terminal: None,
                }));
            }
        };
        for analysis in prepared_images.persisted_analyses {
            if let Some(writer) = history_writer.as_deref_mut() {
                writer.append_message(&analysis)?;
            }
            conversation.messages.push(analysis);
        }
        if input.provider == ProviderKind::DeepSeek
            && let Some(context) = context::pending_context_message(conversation)
        {
            if let Some(writer) = history_writer.as_deref_mut() {
                writer.append_message(&context)?;
            }
            prepared_images.conversation.messages.push(context.clone());
            conversation.messages.push(context);
        }
        // The persisted messages this request is built from; the usage
        // anchor measures against them.
        let mut request_message_count = conversation.messages.len();

        let mut request_notices = None;
        if let Some(store) = &self.alarms
            && !crate::agent_continuation::conversation_has_open_tool_calls(conversation)
        {
            let alarms = store.deliverable();
            let now = store.now_ms();
            let mut notices: Vec<_> = alarms
                .iter()
                .map(|alarm| crate::alarm_notice(alarm, now, &chrono::Local))
                .collect();
            let completions = self
                .terminal
                .as_ref()
                .map_or_else(Vec::new, |service| service.pending_completions());
            notices.extend(
                completions
                    .iter()
                    .map(|completion| completion.model_notification()),
            );
            if !notices.is_empty() {
                let prompt = input.turn_context.prompt;
                let opening = opening_notice_position(conversation, prompt).is_some();
                insert_request_notices(
                    &mut prepared_images.conversation,
                    &notices,
                    opening.then_some(prompt),
                );
                request_notices = Some((alarms, notices, completions, opening));
            }
        }

        let model_conversation =
            conversation_with_hook_context(&prepared_images.conversation, &pre_model_outcome);
        let mut model_conversation = conversation_with_runtime_system_messages(
            &model_conversation,
            input.runtime_system_messages,
        );
        if input.provider == ProviderKind::DeepSeek {
            if let Some((_, notices, _, opening)) = &request_notices {
                let mut source = conversation.clone_for_provider_request();
                insert_request_notices(
                    &mut source,
                    notices,
                    opening.then_some(input.turn_context.prompt),
                );
                orca_provider::deepseek_http::bind_replay_source(&mut model_conversation, &source);
            } else {
                orca_provider::deepseek_http::bind_replay_source(
                    &mut model_conversation,
                    conversation,
                );
            }
        }
        let measurement = context::measure_prompt(&model_conversation, input.provider_config);
        let request_config = context::with_request_reply_budget(
            input.provider_config,
            input.context_config,
            measurement.tokens,
        );
        let mut request_checkpoint = None;
        if input.provider == ProviderKind::DeepSeek
            && let Some(writer) = history_writer.as_deref_mut()
        {
            let checkpoint = orca_provider::prompt_cache::checkpoint_for_deepseek_transcript(
                &model_conversation,
                input.provider_config,
            )
            .map_err(|error| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("failed to calculate DeepSeek prompt-cache checkpoint: {error}"),
                )
            })?;
            if let Some(checkpoint) = checkpoint {
                let turn_id = input.turn_context.turn_id.clone();
                if request_notices.is_some() {
                    request_checkpoint = Some((turn_id, checkpoint));
                } else {
                    writer.append_prompt_cache_checkpoint(turn_id, checkpoint)?;
                }
            }
        }
        let retry_policy = ProviderRetryPolicy::default();
        // Refresh live wall time after hooks/image preparation before deriving
        // the request deadline from the operation's remaining budget.
        let _ = input.operation.controller.sync_wall_time();
        let remaining_wall_time = input
            .operation
            .controller
            .spec()
            .max_wall_time_ms
            .map(|limit| {
                Duration::from_millis(
                    limit.saturating_sub(input.operation.controller.usage().wall_time_ms),
                )
            });
        let retry_deadline = retry_deadline_from_remaining(Instant::now(), remaining_wall_time);
        let retry_budget = orca_provider::http_client::RetryBudget::new(
            5,
            Duration::from_secs(120),
            retry_deadline,
        );
        if let Some((alarms, notices, _, opening)) = &request_notices {
            let store = self
                .alarms
                .clone()
                .expect("request notices need an alarm store");
            let alarms = alarms.clone();
            let notices = notices.clone();
            let prompt = opening.then(|| input.turn_context.prompt.to_owned());
            let writer = history_writer.as_deref().cloned();
            retry_budget.before_first_send(move || {
                store.deliver_request(&alarms, |record| {
                    if let Some(writer) = writer {
                        writer.commit_request_notices(
                            &notices,
                            prompt.as_deref(),
                            record,
                            request_checkpoint,
                        )?;
                    }
                    Ok(())
                })
            });
        }
        let request_started = Instant::now();
        let mut first_delta = None;
        let mut completed_attempts = 0_u32;
        let mut failed_attempt_usage = None;
        let mut retry_report_error = None;
        let mut attempt_usage;
        let (mut response, response_identity, delivered) = loop {
            completed_attempts = completed_attempts.saturating_add(1);
            let sends_before = retry_budget.attempts();
            let response_identity = ModelResponseIdentity::new(input.turn_context.turn_id.clone());
            let mut stream =
                if crate::investigation_convergence::summary_prompt_present(&model_conversation) {
                    orca_provider::start_streaming_bounded_with_retry_budget(
                        input.provider,
                        &model_conversation,
                        &request_config,
                        input.cancel.clone(),
                        crate::investigation_convergence::FINAL_REPORT_MAX_TOKENS,
                        crate::investigation_convergence::FINAL_REPORT_TIMEOUT,
                        retry_budget.clone(),
                    )
                } else {
                    orca_provider::start_streaming_with_retry_budget(
                        input.provider,
                        &model_conversation,
                        &request_config,
                        input.cancel.clone(),
                        retry_budget.clone(),
                    )
                };
            let mut step_batcher = ProviderStepBatcher::new(
                input.turn_context.provider_response_ingress(),
                &response_identity,
                input.cancel,
            );
            let response = loop {
                let event = stream.recv_timeout(Duration::from_millis(10));
                if retry_budget.attempts() > 0
                    && let Some((_, notices, completions, opening)) = request_notices.take()
                {
                    insert_request_notices(
                        conversation,
                        &notices,
                        opening.then_some(input.turn_context.prompt),
                    );
                    request_message_count = conversation.messages.len();
                    if let Some(service) = &self.terminal {
                        service.observe_completions(
                            completions
                                .into_iter()
                                .map(|completion| completion.task_id)
                                .collect(),
                        );
                    }
                }
                match event {
                    Ok(ProviderStreamEvent::Step(delivery)) => {
                        if retry_report_error.is_some() {
                            continue;
                        }
                        if first_delta.is_none() {
                            let kind = match delivery.step() {
                                ProviderStep::ReasoningDelta(text) if !text.is_empty() => {
                                    Some("reasoning")
                                }
                                ProviderStep::MessageDelta(text) if !text.is_empty() => {
                                    Some("text")
                                }
                                ProviderStep::ToolCallProgress(_) | ProviderStep::ToolCall(_) => {
                                    Some("tool")
                                }
                                _ => None,
                            };
                            if let Some(kind) = kind {
                                first_delta = Some((elapsed_millis(request_started), kind));
                            }
                        }
                        if let ProviderStep::Retry(retry) = delivery.step() {
                            let reported = (|| {
                                step_batcher.flush()?;
                                if let Some(ingress) =
                                    input.turn_context.provider_response_ingress()
                                {
                                    ingress.commit_provider_step(
                                        &response_identity,
                                        delivery.step(),
                                    )?;
                                }
                                if let Some(retry) = retry
                                    && emit_deltas
                                {
                                    sink.emit(events.provider_retry(retry))?;
                                }
                                Ok(())
                            })();
                            if let Err(error) = reported {
                                retry_report_error = Some(error);
                                // Stop the next send and collect the worker's billed usage.
                                stream.cancel();
                            }
                            continue;
                        }
                        step_batcher.push(delivery.step().clone())?;
                        emit_provider_delta(
                            delivery.step(),
                            &response_identity,
                            None,
                            emit_deltas,
                            events,
                            sink,
                        )?;
                    }
                    Ok(ProviderStreamEvent::Completed(response)) => break response,
                    Err(mpsc::RecvTimeoutError::Timeout) => {
                        if retry_report_error.is_none() {
                            step_batcher.flush_if_due()?;
                        }
                    }
                    Err(mpsc::RecvTimeoutError::Disconnected) => {
                        break provider_stream_disconnected_response();
                    }
                }
                if retry_report_error.is_none()
                    && request_notices.is_none()
                    && input
                        .turn_context
                        .provider_suspension_control
                        .is_some_and(|control| control.take_suspension_request())
                {
                    step_batcher.flush()?;
                    return Ok(RuntimeProviderTurnOutput::Suspended(
                        RuntimeProviderSuspension::new(
                            stream,
                            input.provider_config.model.clone(),
                            response_identity,
                            step_batcher.delivered,
                        )
                        .with_operation(
                            crate::provider_stream::SuspendedOperationHandle {
                                journal_path: input.operation.journal.path().to_path_buf(),
                                operation_id: input.operation.journal.operation_id().to_string(),
                                budget_spec: *input.operation.controller.spec(),
                            },
                        ),
                    ));
                }
            };
            attempt_usage = stream.attempt_usage(&response);
            if retry_report_error.is_some() {
                break (response, response_identity, step_batcher.delivered);
            }
            step_batcher.flush()?;
            let mut delivered = step_batcher.delivered;

            let Some(error) = response.error() else {
                break (response, response_identity, delivered);
            };
            let ProviderRetryDecision::RetryAfter(delay) =
                retry_policy.decide_with_budget(error, completed_attempts, &retry_budget)
            else {
                break (response, response_identity, delivered);
            };
            if retry_budget.attempts() == sends_before {
                break (response, response_identity, delivered);
            }
            let ingress = input.turn_context.provider_response_ingress();
            let waited = retry_budget.wait_before_retry(delay, input.cancel, error, |retry| {
                if let Some(ingress) = ingress {
                    ingress.commit_provider_attempt_failure(&response_identity, &retry)?;
                }
                // The scheduled retry supersedes this attempt’s delivered text.
                delivered.content.clear();
                if emit_deltas {
                    sink.emit(events.provider_retry(&retry))?;
                }
                Ok(())
            });
            match waited.and_then(|waited| {
                if !waited || input.cancel.is_cancelled() {
                    return Ok(false);
                }
                if let Some(ingress) = ingress {
                    ingress.commit_provider_step(&response_identity, &ProviderStep::Retry(None))?;
                }
                Ok(true)
            }) {
                Ok(true) => merge_provider_usage(&mut failed_attempt_usage, response.usage),
                Ok(false) => break (response, response_identity, delivered),
                Err(error) => {
                    retry_report_error = Some(error);
                    break (response, response_identity, delivered);
                }
            }
        };
        let observation = crate::model_response::ProviderResponseObservation {
            elapsed_ms: elapsed_millis(request_started),
            first_delta_ms: first_delta.map(|(ms, _)| ms),
            first_delta_kind: first_delta.map(|(_, kind)| kind),
        };
        merge_provider_usage(&mut response.usage, failed_attempt_usage);
        if retry_report_error.is_none() && response.error().is_none() {
            record_request_usage_anchor(
                conversation,
                attempt_usage,
                measurement.estimated,
                request_message_count,
            );
        }

        let mut usage_error = None;
        let mut budget_stop = None;
        let usage_settlement = (|| -> io::Result<()> {
            if let Some(usage) = response.usage
                && !usage.is_empty()
            {
                let spent_before =
                    crate::cost::usd_to_micros(cost_tracker.totals().estimated_cost_usd);
                // The operation's controller owns the cost dimension; the legacy
                // actor-side ceiling check is disabled here so every dimension is
                // enforced by the one controller (and journaled with the terminal).
                let totals = match input.actor.record_usage(usage, cost_tracker, None) {
                    Ok(totals) => totals,
                    Err(error) => {
                        usage_error = Some(error);
                        cost_tracker.totals()
                    }
                };
                let spent_total = crate::cost::usd_to_micros(totals.estimated_cost_usd);
                // Derive this exchange's delta from the in-memory tracker before
                // and after record_usage. The operation controller may have been
                // restored from a journal with a different cumulative baseline.
                let delta = spent_total.saturating_sub(spent_before);
                if delta > 0 {
                    let accounting_id = format!(
                        "provider-response:{}",
                        response_identity.item_ids.agent_message_item_id()
                    );
                    match input
                        .operation
                        .record_cost_usd_micros(delta, &accounting_id)?
                    {
                        Ok(()) => {}
                        Err(stop) => budget_stop = Some(stop),
                    }
                }
                if emit_deltas {
                    if retry_report_error.is_none() {
                        sink.emit(events.usage_updated(totals))?;
                    }
                    if let Some(writer) = history_writer.as_deref_mut() {
                        writer.append_usage(totals)?;
                    }
                    if retry_report_error.is_some() {
                        sink.emit(events.usage_updated(totals))?;
                    }
                    if let Some(attempt_usage) = attempt_usage.filter(|usage| !usage.is_empty())
                        && response.error().is_none()
                    {
                        sink.emit(events.context_updated(
                            attempt_usage.input_tokens as usize,
                            input.context_config.soft_limit(),
                        ))?;
                    }
                }
            }
            Ok(())
        })();
        if let Some(error) = retry_report_error {
            if let Err(settlement_error) = usage_settlement {
                tracing::warn!(%settlement_error, "could not finish provider usage settlement");
            }
            return Err(error);
        }
        usage_settlement?;

        // Wall time is synced after EVERY completed provider exchange —
        // a provider that returns no usage (or fails after a long request)
        // must still land a wall-time stop promptly, not only at the next
        // turn admit.
        if budget_stop.is_none() {
            match input.operation.sync_wall_time()? {
                Ok(()) => {}
                Err(stop) => budget_stop = Some(stop),
            }
        }

        if input.cancel.is_cancelled() {
            record_cut_short_reply(
                delivered,
                &response_identity,
                CutShort::Interrupted,
                &input.turn_context,
                conversation,
                events,
                sink,
            )?;
            return cancelled_provider_turn(emit_deltas, events, sink);
        }
        if let Some(stop) = budget_stop {
            // Commit the stop durably before surfacing: the session
            // checkpoint (real durable message boundary) first, then the
            // journal's checkpoint + terminal. The surfaced terminal carries
            // the real checkpoint and resumability.
            let terminal = input.operation.commit_budget_stop_with_boundary(
                input.turn_context.turn_id.as_str(),
                events.run_id(),
                history_writer.as_deref_mut(),
                &cost_tracker.totals(),
                None,
                stop,
            )?;
            return Ok(RuntimeProviderTurnOutput::terminal(RuntimeTurnStartError {
                status: RunStatus::Failed,
                reason: TurnEndReason::CostBudgetExhausted,
                message: format!(
                    "budget stopped: {} (turns={}, tool_calls={})",
                    stop.reason.as_str(),
                    stop.usage.turns,
                    stop.usage.tool_calls
                ),
                max_cost_usd_micros: 0,
                terminal: Some(terminal),
            }));
        }
        if let Some(error) = usage_error {
            return Ok(RuntimeProviderTurnOutput::terminal(error));
        }

        if let Some(warning) = input.actor.run_post_model_hook_with_cancel(
            input.hooks,
            &cwd_display,
            response.usage.as_ref(),
            Some(input.cancel),
        ) && emit_deltas
        {
            sink.emit(events.error(&warning))?;
        }
        if input.cancel.is_cancelled() {
            record_cut_short_reply(
                delivered,
                &response_identity,
                CutShort::Interrupted,
                &input.turn_context,
                conversation,
                events,
                sink,
            )?;
            return cancelled_provider_turn(emit_deltas, events, sink);
        }

        if let Some(partial) = response
            .error()
            .and_then(|error| error.partial_reply.clone())
        {
            record_cut_short_reply(
                partial,
                &response_identity,
                CutShort::OutputLimit,
                &input.turn_context,
                conversation,
                events,
                sink,
            )?;
        }

        let mut response = RuntimeModelResponse::from_parts(response, response_identity);
        response.attempt_usage = attempt_usage;
        response.observation = Some(observation);
        response.delivered = Some(delivered);
        Ok(RuntimeProviderTurnOutput::response(response))
    }

    pub(crate) fn handle_provider_error<W: io::Write>(
        &mut self,
        response: &ProviderResponse,
        compaction: &mut RuntimeCompactionStep<'_, W>,
        conversation: &mut Conversation,
        compaction_retry: &RuntimeCompactionRetryState,
    ) -> io::Result<RuntimeProviderErrorOutcome> {
        let provider_error = response.steps.iter().find_map(|step| match step {
            ProviderStep::Error(message) => Some(message.clone()),
            _ => None,
        });

        let Some(error) = provider_error else {
            return Ok(RuntimeProviderErrorOutcome::NoError);
        };

        match RuntimeCompactionPolicy::decide_for_provider_error(&error, compaction_retry) {
            RuntimeCompactionRetryDecision::CompactAndRetry { trigger, reason: _ } => {
                if compaction.compact_after_provider_error_retry(conversation, trigger)? {
                    Ok(RuntimeProviderErrorOutcome::ContinueAfterCompaction)
                } else {
                    let message = crate::compaction::unrecoverable_overflow_message(&error.message);
                    compaction.emit_error(&message)?;
                    Ok(RuntimeProviderErrorOutcome::Failed(message))
                }
            }
            RuntimeCompactionRetryDecision::SurfaceError => {
                compaction.emit_error(&error.message)?;
                Ok(RuntimeProviderErrorOutcome::Failed(error.message))
            }
        }
    }
}

impl RuntimeProviderResponseStep {
    pub(crate) fn new() -> Self {
        Self
    }

    pub(crate) fn handle<W: io::Write>(
        &mut self,
        response: RuntimeModelResponse,
        input: RuntimeProviderResponseInput<'_, W>,
        executors: RuntimeProviderResponseExecutors,
    ) -> io::Result<RuntimeProviderResponseOutcome> {
        let mut response = response;
        let RuntimeProviderResponseInput {
            step_context,
            sampling_state,
            operation,
            io,
        } = input;
        let RuntimeProviderResponseIo {
            events,
            sink,
            conversation,
            mut history_writer,
            cost_tracker,
            background_workflows,
            checkpoint_observer,
        } = io;
        let RuntimeProviderResponseExecutors {
            workflow_child_executor,
            batch_child_executor,
        } = executors;
        let step_snapshot = step_context.snapshot();
        let delivered = response.delivered.take();
        if let Some(ingress) = step_snapshot.turn_context.provider_response_ingress() {
            // The ingress answers with the names the surface recorded: a tool
            // call whose provider id the session already used is renamed there
            // (issue #67), and the conversation must use the same name.
            if let Err(error) = ingress.commit_response(&mut response) {
                if error.kind() == io::ErrorKind::Interrupted
                    && step_snapshot.capabilities.cancel.is_cancelled()
                    && let Some(delivered) = delivered
                {
                    record_cut_short_reply(
                        delivered,
                        &response.identity,
                        CutShort::Interrupted,
                        &step_snapshot.turn_context,
                        conversation,
                        events,
                        sink,
                    )?;
                }
                return Err(error);
            }
        }
        let completed_response = response.completed();
        let mut completion_event = events.model_response_completed(&completed_response);
        attach_provider_observation(&mut completion_event, &response);
        let response = response.response;
        // Validate before publishing; a failed semantic append must not leave
        // a live-only assistant message or advance the plan's assistant age.
        if !assistant_message_has_payload(
            completed_response.assistant_content.as_deref(),
            &completed_response.tool_calls,
        ) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "assistant response did not contain content or tool calls",
            ));
        }
        if step_snapshot.turn_context.emit_deltas {
            if !events.has_publication_store()
                && let Some(writer) = history_writer.as_deref_mut()
            {
                writer.append_message(&completed_response.assistant_message())?;
            }
            sink.emit(completion_event)?;
        }
        record_assistant_response_for_agent(
            conversation,
            &completed_response,
            false,
            events,
            sink,
        )?;
        if response.tool_calls.is_empty() {
            let final_message = response.assistant_content.clone();
            return Ok(RuntimeProviderResponseOutcome::Success { final_message });
        }

        let tool_requests = tool_requests_from_provider_steps(&response.steps);
        let instructions = step_snapshot.capabilities().instructions;
        let outcome = run_tool_turns(RuntimeToolTurnsContext {
            step_context,
            sampling_state,
            operation: Some(operation),
            io: RuntimeToolTurnsIo {
                events,
                sink,
                conversation,
                history_writer: history_writer.as_deref_mut(),
                cost_tracker,
                background_workflows,
            },
            tool_requests: &tool_requests,
            checkpoint_observer,
            executors: RuntimeToolTurnsExecutors {
                workflow_child_executor,
                batch_child_executor,
            },
        });
        instructions.append_nested_for_touches(conversation, history_writer);
        match outcome? {
            ToolTurnOutcome::Continue => Ok(RuntimeProviderResponseOutcome::Continue),
            ToolTurnOutcome::Return {
                status,
                error,
                terminal,
            } => Ok(RuntimeProviderResponseOutcome::Return {
                status,
                error,
                terminal,
            }),
        }
    }
}

impl RuntimeProviderResponseResultStep {
    pub(crate) fn new() -> Self {
        Self
    }

    pub(crate) fn fold(
        &self,
        outcome: RuntimeProviderResponseOutcome,
    ) -> RuntimeProviderResponseResult {
        match outcome {
            RuntimeProviderResponseOutcome::Continue => RuntimeProviderResponseResult::Continue,
            RuntimeProviderResponseOutcome::Success { final_message } => {
                RuntimeProviderResponseResult::Return(AgentLoopResult::success(final_message))
            }
            RuntimeProviderResponseOutcome::Return {
                status,
                error,
                terminal,
            } => {
                let mut result = match status {
                    RunStatus::Blocked { blocker } => AgentLoopResult::blocked(blocker),
                    status => {
                        AgentLoopResult::terminal(status, TurnEndReason::Unclassified, error, None)
                    }
                };
                if let Some(terminal) = terminal {
                    result.terminal = terminal;
                }
                RuntimeProviderResponseResult::Return(result)
            }
        }
    }
}

impl RuntimeTurnProviderCycleStep {
    pub(crate) fn new() -> Self {
        Self {
            provider_error_step: RuntimeProviderErrorStep::new(),
        }
    }

    pub(crate) fn run<W: io::Write>(
        &mut self,
        mut input: RuntimeProviderCycleInput<'_, '_, W>,
        workflow_child_executor: ChildAgentExecutor<SharedEventBuffer>,
        batch_child_executor: ChildAgentExecutor<io::Sink>,
    ) -> io::Result<RuntimeTurnProviderCycleResult> {
        let capabilities = input.capabilities;
        let turn_context = input.turn_context.clone();
        let emit_deltas = turn_context.emit_deltas;
        let continuation = input.continuation.take();
        let preapproved_tool_call_id = continuation
            .as_ref()
            .and_then(RuntimeTurnContinuation::preapproved_tool_call_id)
            .map(str::to_string);
        let preapproved_patch = continuation
            .as_ref()
            .and_then(|continuation| continuation.response.background_patch)
            .and_then(|patch| patch.fingerprint);
        let response = if let Some(continuation) = continuation {
            continuation.response
        } else {
            let provider_turn = {
                let store = input.extensions.stores().thread_store();
                let mut step = RuntimeProviderTurnStep::new();
                if turn_context.task_id.is_none() && input.conversation.can_deliver_notices() {
                    step.alarms = store.get::<Arc<crate::AlarmStore>>().as_deref().cloned();
                    if step.alarms.is_some() {
                        step.terminal = store.get::<TerminalService>();
                    }
                }
                let (conversation, history_writer) = input.conversation.parts_mut();
                step.run(RuntimeProviderTurnInput {
                    actor: input.actor,
                    operation: &mut *input.operation,
                    provider: input.provider,
                    runtime_system_messages: input.runtime_system_messages,
                    provider_config: input.turn_provider_config,
                    image_route: input.image_route,
                    turn_context: turn_context.clone(),
                    hooks: capabilities.hooks,
                    cancel: capabilities.cancel,
                    context_config: input.context_config,
                    io: RuntimeProviderTurnIo {
                        conversation,
                        cost_tracker: input.cost_tracker,
                        events: input.events,
                        sink: input.sink,
                        history_writer,
                    },
                })?
            };
            match RuntimeProviderTurnResultResultStep::new().fold(
                RuntimeProviderTurnResultStep::new().fold(
                    provider_turn,
                    input.events,
                    input.sink,
                    emit_deltas,
                )?,
            ) {
                RuntimeProviderTurnResultResult::Response(response) => response,
                RuntimeProviderTurnResultResult::Return(result) => {
                    return Ok(RuntimeTurnProviderCycleResult::Return(result));
                }
                RuntimeProviderTurnResultResult::Suspended(suspension) => {
                    return Ok(RuntimeTurnProviderCycleResult::Suspended(suspension));
                }
            }
        };

        let provider_error_outcome = {
            let (conversation, history_writer) = input.conversation.parts_mut();
            self.provider_error_step.handle(
                &response.response,
                &mut RuntimeCompactionStep::new(
                    input.provider,
                    input.context_config,
                    input.turn_provider_config,
                    turn_context.clone(),
                    capabilities.hooks,
                    input.events,
                    input.sink,
                    history_writer,
                )
                .with_cancel(capabilities.cancel)
                .with_deadline(input.operation.remaining_deadline()?)
                .with_cost_tracker(input.cost_tracker)
                .with_operation(input.operation),
                conversation,
            )?
        };
        if let Err(stop) = input.operation.sync_wall_time()? {
            let (_, history_writer) = input.conversation.parts_mut();
            let terminal = input.operation.commit_budget_stop_with_boundary(
                turn_context.turn_id.as_str(),
                input.events.run_id(),
                history_writer,
                &input.cost_tracker.totals(),
                None,
                stop,
            )?;
            return Ok(RuntimeTurnProviderCycleResult::Return(
                AgentLoopResult::budget_stop(terminal, stop),
            ));
        }
        if let RuntimeProviderErrorStepOutcome::Failed(error) = &provider_error_outcome
            && let Some(ingress) = turn_context.provider_response_ingress()
        {
            ingress.commit_provider_failure(&response.identity, &error.message)?;
        }
        if matches!(
            &provider_error_outcome,
            RuntimeProviderErrorStepOutcome::ContinueAfterCompaction
        ) {
            record_provider_retry(
                capabilities.task_registry,
                turn_context.root_task_id,
                input.events,
                input.sink,
            )?;
        }
        match RuntimeProviderErrorResultStep::new().fold(provider_error_outcome) {
            RuntimeProviderErrorResult::ContinueLoop => {
                return Ok(RuntimeTurnProviderCycleResult::ContinueLoop);
            }
            RuntimeProviderErrorResult::Return(result) => {
                return Ok(RuntimeTurnProviderCycleResult::Return(result));
            }
            RuntimeProviderErrorResult::ContinueTurn => {}
        }

        let (conversation, history_writer, checkpoint_observer) =
            input.conversation.parts_mut_with_checkpoint_observer();
        let mut kernel = RuntimeTurnKernel::from_extension_stores(input.extensions.stores());
        kernel.set_preapproved_tool_call_id(preapproved_tool_call_id, preapproved_patch);
        let step_context =
            RuntimeStepContext::from_snapshot(RuntimeStepSnapshot::new_with_capabilities(
                input.config,
                turn_context,
                input.tool_policy,
                input.policy,
                capabilities,
            ));
        let response_input = kernel.provider_response_input(
            step_context,
            input.extensions.registry(),
            &mut *input.operation,
            input.events,
            input.sink,
            conversation,
            history_writer,
            input.cost_tracker,
            input.background_workflows,
            checkpoint_observer,
        );
        self.handle_response(
            response,
            response_input,
            RuntimeProviderResponseExecutors {
                workflow_child_executor,
                batch_child_executor,
            },
        )
    }

    pub(crate) fn handle_response<W: io::Write>(
        &mut self,
        response: RuntimeModelResponse,
        input: RuntimeProviderResponseInput<'_, W>,
        executors: RuntimeProviderResponseExecutors,
    ) -> io::Result<RuntimeTurnProviderCycleResult> {
        let provider_response_outcome =
            RuntimeProviderResponseStep::new().handle(response, input, executors)?;

        Ok(
            match RuntimeProviderResponseResultStep::new().fold(provider_response_outcome) {
                RuntimeProviderResponseResult::Continue => {
                    RuntimeTurnProviderCycleResult::ContinueTurn
                }
                RuntimeProviderResponseResult::Return(result) => {
                    RuntimeTurnProviderCycleResult::Return(result)
                }
            },
        )
    }
}

fn record_cut_short_reply<W: io::Write>(
    partial: PartialReply,
    identity: &ModelResponseIdentity,
    reason: CutShort,
    turn_context: &RuntimeTurnContext<'_>,
    conversation: &mut Conversation,
    events: &mut EventFactory,
    sink: &mut EventSink<W>,
) -> io::Result<()> {
    let Some(mut response) = cut_short_response(partial, identity, reason) else {
        return Ok(());
    };
    if let Some(ingress) = turn_context.provider_response_ingress() {
        match ingress.commit_response(&mut response) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::Interrupted => return Ok(()),
            Err(error)
                if reason == CutShort::Interrupted
                    && matches!(
                        error.kind(),
                        io::ErrorKind::NotConnected | io::ErrorKind::BrokenPipe
                    ) =>
            {
                return Ok(());
            }
            Err(error) => return Err(error),
        }
    }
    let completed = response.completed();
    if turn_context.emit_deltas {
        sink.emit(events.model_response_completed(&completed))?;
    }
    record_assistant_response_for_agent(conversation, &completed, false, events, sink)
}

pub(crate) fn cut_short_response(
    partial: PartialReply,
    identity: &ModelResponseIdentity,
    reason: CutShort,
) -> Option<RuntimeModelResponse> {
    if !partial_reply_has_visible_text(&partial.content) {
        return None;
    }
    let mut response = RuntimeModelResponse::from_parts(
        ProviderResponse {
            steps: Vec::new(),
            assistant_content: Some(partial.content),
            assistant_reasoning: partial.reasoning,
            tool_calls: Vec::new(),
            usage: None,
        },
        identity.clone(),
    );
    response.cut_short = Some(reason);
    Some(response)
}

pub(crate) fn partial_reply_has_visible_text(content: &str) -> bool {
    use orca_core::proposed_plan::{ProposedPlanSegment, ProposedPlanStreamParser};

    let mut parser = ProposedPlanStreamParser::default();
    let segments = parser.push(content);
    segments
        .into_iter()
        .chain(parser.finish())
        .any(|segment| match segment {
            ProposedPlanSegment::Agent(text) | ProposedPlanSegment::Plan(text) => {
                !text.trim().is_empty()
            }
        })
}

fn record_provider_retry<W: io::Write>(
    task_registry: &TaskRegistry,
    root_task_id: Option<&str>,
    events: &mut EventFactory,
    sink: &mut EventSink<W>,
) -> io::Result<()> {
    let Some(task_id) = root_task_id else {
        return Ok(());
    };
    task_registry
        .record_retry(
            task_id,
            "provider context limit reached; compacted context and retrying",
        )
        .map_err(io::Error::other)?;
    let task = task_registry.summary(task_id).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::NotFound,
            format!("root task '{task_id}' disappeared after recording retry"),
        )
    })?;
    sink.emit(events.task_status_updated(&task))
}

fn cancelled_provider_turn<W: io::Write>(
    _emit_deltas: bool,
    _events: &mut EventFactory,
    _sink: &mut EventSink<W>,
) -> io::Result<RuntimeProviderTurnOutput> {
    Ok(RuntimeProviderTurnOutput::terminal(RuntimeTurnStartError {
        status: RunStatus::Cancelled,
        reason: TurnEndReason::Cancelled,
        message: "turn cancelled".to_string(),
        max_cost_usd_micros: 0,
        terminal: None,
    }))
}

fn provider_stream_disconnected_response() -> ProviderResponse {
    ProviderResponse {
        steps: vec![ProviderStep::Error(ProviderError::new(
            ProviderErrorKind::Transport,
            "provider stream disconnected before completion",
        ))],
        assistant_content: None,
        assistant_reasoning: None,
        tool_calls: Vec::new(),
        usage: None,
    }
}

fn merge_provider_usage(total: &mut Option<Usage>, usage: Option<Usage>) {
    let Some(usage) = usage else {
        return;
    };
    let total = total.get_or_insert_with(Usage::default);
    total.input_tokens = total.input_tokens.saturating_add(usage.input_tokens);
    total.output_tokens = total.output_tokens.saturating_add(usage.output_tokens);
    total.cache_tokens = total.cache_tokens.saturating_add(usage.cache_tokens);
}

/// Anchors the next request's measurement on this one: the provider's prompt
/// count for the attempt that answered, against Orca's estimate of the same
/// request. Usage merged across failed attempts would overstate the prompt,
/// so callers pass the answering attempt's usage.
pub(crate) fn record_request_usage_anchor(
    conversation: &mut Conversation,
    usage: Option<orca_core::provider_types::Usage>,
    estimated: usize,
    message_count: usize,
) {
    match usage.filter(|usage| usage.input_tokens > 0) {
        Some(usage) => {
            conversation.record_usage_anchor(usage.input_tokens, estimated, message_count)
        }
        None => conversation.clear_usage_anchor(),
    }
}

fn emit_provider_delta<W: io::Write>(
    step: &ProviderStep,
    identity: &ModelResponseIdentity,
    semantic_ingress: Option<&dyn crate::runtime_surface::RuntimeProviderResponseIngress>,
    emit_deltas: bool,
    events: &mut EventFactory,
    sink: &mut EventSink<W>,
) -> io::Result<()> {
    if let Some(ingress) = semantic_ingress {
        ingress.commit_provider_step(identity, step)?;
    }
    if !emit_deltas {
        return Ok(());
    }
    match step {
        ProviderStep::ReasoningDelta(text) => {
            let _ = sink.emit(events.assistant_reasoning_delta(identity, text));
        }
        ProviderStep::MessageDelta(text) => {
            let _ = sink.emit(events.assistant_message_delta(identity, text));
        }
        ProviderStep::ToolCallProgress(progress) => {
            let _ = sink.emit(events.tool_call_progress(progress));
        }
        ProviderStep::ReplayState(replay) => {
            let _ = sink.emit(events.provider_replay_updated(replay));
        }
        _ => {}
    }
    Ok(())
}

impl RuntimeProviderTurnOutput {
    fn response(response: RuntimeModelResponse) -> Self {
        Self::Response(response)
    }

    fn terminal(error: RuntimeTurnStartError) -> Self {
        Self::Terminal(error)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::sync::Mutex;

    use orca_core::approval_rules::PermissionRules;
    use orca_core::approval_types::ApprovalMode;
    use orca_core::config::{
        HistoryMode, ModelRuntimeConfig, OutputFormat, ThemeName, ToolConfig, WorkflowConfig,
    };
    use orca_core::conversation::{Conversation, Message};
    use orca_core::external_config::ExternalToolConfig;
    use orca_core::hook_types::HookConfig;
    use orca_core::mcp_types::McpServerConfig;
    use orca_core::model::ModelSelection;
    use orca_core::subagent_config::SubagentConfig;

    use crate::agent_child::{ChildAgentRequest, ChildAgentResult, ChildAgentRuntime};
    use crate::tool_execution::policy_for_tool_execution;

    #[derive(Debug)]
    struct FailingProviderStepIngress;

    impl crate::runtime_surface::RuntimeProviderResponseIngress for FailingProviderStepIngress {
        fn commit_response(&self, _response: &mut RuntimeModelResponse) -> io::Result<()> {
            Ok(())
        }

        fn commit_provider_step(
            &self,
            _identity: &ModelResponseIdentity,
            _step: &ProviderStep,
        ) -> io::Result<()> {
            Err(io::Error::other("semantic stream unavailable"))
        }

        fn commit_tool_results(
            &self,
            _results: &[orca_core::tool_types::ToolResult],
        ) -> io::Result<()> {
            Ok(())
        }
    }

    #[derive(Debug, Default)]
    struct RecordingProviderStepIngress {
        batches: Mutex<Vec<Vec<ProviderStep>>>,
    }

    impl crate::runtime_surface::RuntimeProviderResponseIngress for RecordingProviderStepIngress {
        fn commit_response(&self, _response: &mut RuntimeModelResponse) -> io::Result<()> {
            Ok(())
        }

        fn commit_provider_step(
            &self,
            _identity: &ModelResponseIdentity,
            _step: &ProviderStep,
        ) -> io::Result<()> {
            panic!("provider step batcher must use the batch ingress")
        }

        fn commit_provider_steps(
            &self,
            _identity: &ModelResponseIdentity,
            steps: &[ProviderStep],
        ) -> io::Result<()> {
            self.batches
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .push(steps.to_vec());
            Ok(())
        }

        fn commit_tool_results(
            &self,
            _results: &[orca_core::tool_types::ToolResult],
        ) -> io::Result<()> {
            Ok(())
        }
    }

    fn runtime_response(response: ProviderResponse) -> RuntimeModelResponse {
        RuntimeModelResponse::new(response, orca_core::thread_identity::TurnId::new())
    }

    fn response_identity() -> ModelResponseIdentity {
        ModelResponseIdentity::new(orca_core::thread_identity::TurnId::new())
    }

    #[derive(Debug)]
    struct ClosedProviderIngress(io::ErrorKind);

    impl crate::runtime_surface::RuntimeProviderResponseIngress for ClosedProviderIngress {
        fn commit_response(&self, _: &mut RuntimeModelResponse) -> io::Result<()> {
            Err(io::Error::new(self.0, "runtime thread is shutting down"))
        }

        fn commit_provider_step(
            &self,
            _: &ModelResponseIdentity,
            _: &ProviderStep,
        ) -> io::Result<()> {
            Err(io::Error::new(self.0, "runtime thread is shutting down"))
        }

        fn commit_tool_results(&self, _: &[orca_core::tool_types::ToolResult]) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn provider_step_batcher_preserves_cancellation_when_publication_fails() {
        for kind in [
            io::ErrorKind::NotConnected,
            io::ErrorKind::BrokenPipe,
            io::ErrorKind::Other,
        ] {
            for cancelled in [false, true] {
                let ingress = ClosedProviderIngress(kind);
                let identity = response_identity();
                let cancel = CancelToken::new();
                if cancelled {
                    cancel.cancel();
                }
                let mut batcher = ProviderStepBatcher::new(Some(&ingress), &identity, &cancel);
                batcher.delivered.content = "earlier text".to_string();
                let result = batcher
                    .push(ProviderStep::MessageDelta("pending text".to_string()))
                    .and_then(|()| batcher.flush());

                assert_eq!(result.is_ok(), cancelled, "{kind:?}, cancelled={cancelled}");
                if let Err(error) = result {
                    assert_eq!(error.kind(), kind);
                }
                assert_eq!(batcher.delivered.content, "earlier text");
                assert_eq!(batcher.pending.is_empty(), cancelled);
            }
        }
    }

    #[test]
    fn interrupted_reply_recording_preserves_cancellation_when_publication_closes() {
        for kind in [io::ErrorKind::NotConnected, io::ErrorKind::BrokenPipe] {
            for (reason, succeeds) in [
                (CutShort::Interrupted, true),
                (CutShort::OutputLimit, false),
            ] {
                let ingress = ClosedProviderIngress(kind);
                let context =
                    RuntimeTurnContext::new(Path::new("."), "", 0, false, &SubagentType::General)
                        .with_provider_response_ingress(Some(&ingress));
                let mut conversation = Conversation::new();
                let mut events = EventFactory::new("cancelled-publication".to_string());
                let mut sink = EventSink::new(Vec::new(), OutputFormat::Jsonl);
                let result = record_cut_short_reply(
                    PartialReply {
                        content: "published text".to_string(),
                        reasoning: None,
                    },
                    &response_identity(),
                    reason,
                    &context,
                    &mut conversation,
                    &mut events,
                    &mut sink,
                );

                assert_eq!(result.is_ok(), succeeds, "{kind:?}, {reason:?}");
                assert!(conversation.messages.is_empty());
            }
        }
    }

    #[test]
    fn provider_step_batcher_commits_at_the_limit_and_flushes_the_tail() {
        let ingress = RecordingProviderStepIngress::default();
        let identity = response_identity();
        let cancel = CancelToken::new();
        let mut batcher = ProviderStepBatcher::new(Some(&ingress), &identity, &cancel);

        for index in 0..PROVIDER_STEP_BATCH_LIMIT - 1 {
            batcher
                .push(ProviderStep::MessageDelta(index.to_string()))
                .unwrap();
        }
        assert!(
            ingress
                .batches
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .is_empty()
        );

        batcher
            .push(ProviderStep::MessageDelta("boundary".to_string()))
            .unwrap();
        batcher
            .push(ProviderStep::ReasoningDelta("tail".to_string()))
            .unwrap();
        batcher.flush().unwrap();

        let batches = ingress
            .batches
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        assert_eq!(batches.len(), 2);
        assert_eq!(batches[0].len(), PROVIDER_STEP_BATCH_LIMIT);
        assert!(matches!(
            batches[1].as_slice(),
            [ProviderStep::ReasoningDelta(text)] if text == "tail"
        ));
    }

    fn config() -> RunConfig {
        RunConfig {
            app_version: "0.0.0-test".to_string(),
            prompt: String::new(),
            cwd: None,
            output_format: OutputFormat::Text,
            approval_mode: ApprovalMode::Suggest,
            startup_approval_mode: None,
            execution_profile: orca_core::capability::ExecutionProfile::Workspace,
            provider: ProviderKind::Mock,
            verifier: None,
            model: ModelSelection::parse(None).unwrap(),
            model_runtime: Default::default(),
            reasoning_effort: orca_core::config::ReasoningEffort::Max,
            api_key: None,
            base_url: None,
            history_mode: HistoryMode::Disabled,
            show_session_picker: false,
            active_permission_profile: None,
            permission_profiles: Default::default(),
            runtime_workspace_roots: None,
            permission_rules: PermissionRules::default(),
            additional_working_directories: Vec::new(),
            budget: Default::default(),
            mcp_servers: Vec::<McpServerConfig>::new(),
            mcp_credentials_path: None,
            external_tools: Vec::<ExternalToolConfig>::new(),
            hooks: Vec::<HookConfig>::new(),
            subagents: SubagentConfig::default(),
            computer_use: orca_core::config::ComputerUseConfig::default(),
            alarms: Default::default(),
            tools: ToolConfig::default(),
            workflows: WorkflowConfig::default(),
            theme: ThemeName::Dark,
            vim_mode: false,
            vim_insert_escape: None,
            update_check: false,
            pricing_refresh: false,
            desktop_notifications: false,
            terminal_notifications: false,
            auto_memory: false,
        }
    }

    fn unused_child_executor<W: io::Write>(
        _config: &RunConfig,
        _request: &ChildAgentRequest,
        _runtime: &mut ChildAgentRuntime<'_, W>,
        _child_cost_tracker: &mut CostTracker,
    ) -> io::Result<ChildAgentResult> {
        panic!("final provider response must not execute child agents")
    }

    #[test]
    fn provider_turn_error_handler_emits_failure_event_for_non_compaction_errors() {
        let response = ProviderResponse {
            steps: vec![ProviderStep::Error(
                orca_core::provider_types::ProviderError::other("DeepSeek provider error: quota"),
            )],
            assistant_content: None,
            assistant_reasoning: None,
            tool_calls: Vec::new(),
            usage: None,
        };
        let runtime = ModelRuntimeConfig::default();
        let context_config = context::ContextConfig::for_model_with_runtime(
            Some(orca_core::model::FLASH_MODEL),
            &runtime,
            orca_core::config::ReasoningEffort::default(),
        );
        let provider_config = ProviderConfig {
            api_key: None,
            base_url: None,
            model: None,
            reasoning_effort: orca_core::config::ReasoningEffort::Max,
            tools_override: Some(Vec::new()),
            mcp_registry: None,
            external_tools: Vec::new(),
            max_output_tokens: None,
        };
        let hooks = HookRunner::default();
        let mut events = EventFactory::new("provider-error-test".to_string());
        let mut output = Vec::new();
        let mut sink = EventSink::new(&mut output, OutputFormat::Jsonl);
        let cwd = Path::new(".");
        let subagent_type = SubagentType::General;
        let mut compaction = RuntimeCompactionStep::new(
            ProviderKind::DeepSeek,
            &context_config,
            &provider_config,
            RuntimeTurnContext::new(cwd, "", 0, true, &subagent_type),
            &hooks,
            &mut events,
            &mut sink,
            None,
        );
        let mut conversation = Conversation::new();

        let outcome = RuntimeProviderTurnStep::new()
            .handle_provider_error(
                &response,
                &mut compaction,
                &mut conversation,
                &RuntimeCompactionRetryState::default(),
            )
            .expect("provider error handling succeeds");

        match outcome {
            RuntimeProviderErrorOutcome::Failed(error) => {
                assert_eq!(error, "DeepSeek provider error: quota");
            }
            _ => panic!("expected non-compaction provider error to fail"),
        }
        drop(sink);
        let output = String::from_utf8(output).expect("jsonl is utf8");
        assert!(output.contains("\"type\":\"error\""));
        assert!(output.contains("DeepSeek provider error: quota"));
    }

    #[test]
    fn provider_retry_marks_root_task_and_emits_visible_summary() {
        let registry = TaskRegistry::new("provider-retry-root".to_string());
        let task = registry.create_main_session("retry prompt".to_string());
        registry.mark_running(&task.id).expect("root task running");
        let mut events = EventFactory::new("provider-retry-root".to_string());
        let mut output = Vec::new();
        let mut sink = EventSink::new(&mut output, OutputFormat::Jsonl);

        record_provider_retry(&registry, Some(&task.id), &mut events, &mut sink)
            .expect("record provider retry");

        let summary = registry.summary(&task.id).expect("root task summary");
        assert_eq!(summary.retry_count, 1);
        assert!(summary.error.is_some());
        drop(sink);
        assert!(
            String::from_utf8(output)
                .expect("event output")
                .contains("retryCount")
        );
    }

    #[test]
    fn provider_delta_emits_tool_call_progress_event() {
        let mut events = EventFactory::new("provider-progress-test".to_string());
        let mut output = Vec::new();
        let mut sink = EventSink::new(&mut output, OutputFormat::Jsonl);
        let progress = orca_core::provider_types::ToolCallProgress {
            id: "call_1".to_string(),
            function_name: Some("write_file".to_string()),
            arguments_bytes: 12_345,
        };

        emit_provider_delta(
            &ProviderStep::ToolCallProgress(progress),
            &response_identity(),
            None,
            true,
            &mut events,
            &mut sink,
        )
        .expect("legacy-only progress emission");

        drop(sink);
        let output = String::from_utf8(output).expect("jsonl is utf8");
        assert!(output.contains("\"type\":\"tool.call.progress\""));
        assert!(output.contains("\"id\":\"call_1\""));
        assert!(output.contains("\"name\":\"write_file\""));
        assert!(output.contains("\"arguments_bytes\":12345"));
    }

    #[test]
    fn provider_delta_requires_typed_commit_before_legacy_visibility() {
        let mut events = EventFactory::new("provider-semantic-before-legacy".to_string());
        let mut output = Vec::new();
        let mut sink = EventSink::new(&mut output, OutputFormat::Jsonl);

        let error = emit_provider_delta(
            &ProviderStep::MessageDelta("must stay hidden".to_string()),
            &response_identity(),
            Some(&FailingProviderStepIngress),
            true,
            &mut events,
            &mut sink,
        )
        .expect_err("semantic failure must precede legacy delta visibility");

        assert_eq!(error.to_string(), "semantic stream unavailable");
        drop(sink);
        assert!(output.is_empty());
    }

    #[test]
    fn cancelled_provider_turn_preserves_completed_usage() {
        let mut lifecycle =
            crate::lifecycle::RuntimeSessionLifecycle::new("provider-cancelled-usage".to_string());
        let mut actor = RuntimeTaskActor::new(&mut lifecycle);
        let mut conversation = Conversation::new();
        conversation.add_user("mock_usage_then_cancel".to_string());
        let context_config = context::ContextConfig::for_model_with_runtime(
            Some(orca_core::model::FLASH_MODEL),
            &ModelRuntimeConfig::default(),
            orca_core::config::ReasoningEffort::default(),
        );
        let provider_config = ProviderConfig {
            api_key: None,
            base_url: None,
            model: Some(orca_core::model::FLASH_MODEL.to_string()),
            reasoning_effort: orca_core::config::ReasoningEffort::Max,
            tools_override: Some(Vec::new()),
            mcp_registry: None,
            external_tools: Vec::new(),
            max_output_tokens: None,
        };
        let hooks = HookRunner::default();
        let cancel = CancelToken::new();
        let mut cost_tracker = CostTracker::new(Some(orca_core::model::FLASH_MODEL));
        let mut events = EventFactory::new("provider-cancelled-usage".to_string());
        let mut output = Vec::new();
        let mut sink = EventSink::new(&mut output, OutputFormat::Jsonl);

        let response = RuntimeProviderTurnStep::new()
            .run(RuntimeProviderTurnInput {
                actor: &mut actor,
                operation: &mut crate::operation_context::OperationContext::for_tests(
                    orca_core::budget::BudgetSpec::default(),
                    "provider-turn-test",
                ),
                provider: ProviderKind::Mock,
                runtime_system_messages: &[],
                provider_config: &provider_config,
                image_route: ImageRouteDecision::None,
                turn_context: RuntimeTurnContext::new(
                    Path::new("."),
                    "mock_usage_then_cancel",
                    0,
                    true,
                    &SubagentType::General,
                ),
                hooks: &hooks,
                cancel: &cancel,
                context_config: &context_config,
                io: RuntimeProviderTurnIo {
                    conversation: &mut conversation,
                    cost_tracker: &mut cost_tracker,
                    events: &mut events,
                    sink: &mut sink,
                    history_writer: None,
                },
            })
            .expect("provider turn");

        let RuntimeProviderTurnOutput::Terminal(error) = response else {
            panic!("cancelled provider turn must return a terminal error");
        };
        assert_eq!(error.status, RunStatus::Cancelled);
        assert_eq!(cost_tracker.totals().input_tokens, 120);
        assert_eq!(cost_tracker.totals().output_tokens, 30);
        assert_eq!(cost_tracker.totals().cache_tokens, 10);
        drop(sink);
        let output = String::from_utf8(output).expect("jsonl is utf8");
        assert_eq!(output.matches("\"type\":\"usage.updated\"").count(), 1);
        // Real-usage-driven context observability accompanies usage: the prompt
        // tokens for this request (120) against the compaction line.
        assert_eq!(output.matches("\"type\":\"context.updated\"").count(), 1);
        assert!(output.contains("\"used_tokens\":120"));
        assert!(output.contains(&format!("\"limit_tokens\":{}", context_config.soft_limit())));
        assert!(!output.contains("\"type\":\"error\""));
    }

    #[test]
    fn provider_turn_accounts_response_cost_on_top_of_restored_durable_usage() {
        let mut lifecycle =
            crate::lifecycle::RuntimeSessionLifecycle::new("provider-restored-cost".to_string());
        let mut actor = RuntimeTaskActor::new(&mut lifecycle);
        let mut conversation = Conversation::new();
        conversation.add_user("mock_usage_then_cancel".to_string());
        let context_config = context::ContextConfig::for_model_with_runtime(
            Some(orca_core::model::FLASH_MODEL),
            &ModelRuntimeConfig::default(),
            orca_core::config::ReasoningEffort::default(),
        );
        let provider_config = ProviderConfig {
            api_key: None,
            base_url: None,
            model: Some(orca_core::model::FLASH_MODEL.to_string()),
            reasoning_effort: orca_core::config::ReasoningEffort::Max,
            tools_override: Some(Vec::new()),
            mcp_registry: None,
            external_tools: Vec::new(),
            max_output_tokens: None,
        };
        let hooks = HookRunner::default();
        let cancel = CancelToken::new();
        let mut cost_tracker = CostTracker::new(Some(orca_core::model::FLASH_MODEL));
        let mut events = EventFactory::new("provider-restored-cost".to_string());
        let mut sink = EventSink::new(Vec::new(), OutputFormat::Jsonl);
        let mut operation = crate::operation_context::OperationContext::for_tests(
            orca_core::budget::BudgetSpec {
                max_cost_usd_micros: Some(10_000),
                ..orca_core::budget::BudgetSpec::default()
            },
            "provider-restored-cost",
        );
        operation
            .controller
            .restore_usage(orca_core::budget::BudgetUsage {
                cost_usd_micros: 1_000,
                ..orca_core::budget::BudgetUsage::default()
            });

        let result = RuntimeProviderTurnStep::new()
            .run(RuntimeProviderTurnInput {
                actor: &mut actor,
                operation: &mut operation,
                provider: ProviderKind::Mock,
                runtime_system_messages: &[],
                provider_config: &provider_config,
                image_route: ImageRouteDecision::None,
                turn_context: RuntimeTurnContext::new(
                    Path::new("."),
                    "mock_usage_then_cancel",
                    0,
                    true,
                    &SubagentType::General,
                ),
                hooks: &hooks,
                cancel: &cancel,
                context_config: &context_config,
                io: RuntimeProviderTurnIo {
                    conversation: &mut conversation,
                    cost_tracker: &mut cost_tracker,
                    events: &mut events,
                    sink: &mut sink,
                    history_writer: None,
                },
            })
            .expect("provider turn");

        assert!(matches!(result, RuntimeProviderTurnOutput::Terminal(_)));
        assert!(
            operation.controller.usage().cost_usd_micros > 1_000,
            "the new response must be charged even when durable usage exceeds the fresh tracker's total"
        );
    }

    #[test]
    fn provider_turn_injects_runtime_system_messages_without_mutating_conversation() {
        let mut lifecycle = crate::lifecycle::RuntimeSessionLifecycle::new(
            "provider-runtime-system-directive".to_string(),
        );
        let mut actor = RuntimeTaskActor::new(&mut lifecycle);
        let mut conversation = Conversation::new();
        conversation.add_system("base system".to_string());
        conversation.add_user("mock_system_echo".to_string());
        let runtime_system_messages = vec!["runtime directive context".to_string()];
        let context_config = context::ContextConfig::for_model_with_runtime(
            Some(orca_core::model::FLASH_MODEL),
            &ModelRuntimeConfig::default(),
            orca_core::config::ReasoningEffort::default(),
        );
        let provider_config = ProviderConfig {
            api_key: None,
            base_url: None,
            model: Some(orca_core::model::PRO_MODEL.to_string()),
            reasoning_effort: orca_core::config::ReasoningEffort::Max,
            tools_override: Some(Vec::new()),
            mcp_registry: None,
            external_tools: Vec::new(),
            max_output_tokens: None,
        };
        let hooks = HookRunner::default();
        let cancel = CancelToken::new();
        let mut cost_tracker = CostTracker::new(None);
        let mut events = EventFactory::new("provider-runtime-system-directive".to_string());
        let mut output = Vec::new();
        let mut sink = EventSink::new(&mut output, OutputFormat::Jsonl);

        let result = RuntimeProviderTurnStep::new()
            .run(RuntimeProviderTurnInput {
                actor: &mut actor,
                operation: &mut crate::operation_context::OperationContext::for_tests(
                    orca_core::budget::BudgetSpec::default(),
                    "provider-turn-test",
                ),
                provider: ProviderKind::Mock,
                runtime_system_messages: runtime_system_messages.as_slice(),
                provider_config: &provider_config,
                image_route: ImageRouteDecision::None,
                turn_context: RuntimeTurnContext::new(
                    Path::new("."),
                    "mock_system_echo",
                    0,
                    true,
                    &orca_core::subagent_types::SubagentType::General,
                ),
                hooks: &hooks,
                cancel: &cancel,
                context_config: &context_config,
                io: RuntimeProviderTurnIo {
                    conversation: &mut conversation,
                    cost_tracker: &mut cost_tracker,
                    events: &mut events,
                    sink: &mut sink,
                    history_writer: None,
                },
            })
            .expect("provider turn");

        let RuntimeProviderTurnOutput::Response(response) = result else {
            panic!("provider turn must return a response");
        };
        assert!(
            response
                .response
                .assistant_content
                .as_deref()
                .unwrap_or_default()
                .contains("runtime directive context")
        );
        assert!(conversation.messages.iter().all(|message| {
            !message
                .content_str()
                .unwrap_or_default()
                .contains("runtime directive context")
        }));
    }

    #[test]
    fn shared_retry_first_delta_observation_includes_retry_wait() {
        let mut lifecycle = crate::lifecycle::RuntimeSessionLifecycle::new(
            "provider-runtime-system-directive".to_string(),
        );
        let mut actor = RuntimeTaskActor::new(&mut lifecycle);
        let mut conversation = Conversation::new();
        conversation.add_system("base system".to_string());
        conversation.add_user("mock_stream_flaky_once retry-observation-section-two".to_string());
        let runtime_system_messages = vec!["runtime directive context".to_string()];
        let context_config = context::ContextConfig::for_model_with_runtime(
            Some(orca_core::model::FLASH_MODEL),
            &ModelRuntimeConfig::default(),
            orca_core::config::ReasoningEffort::default(),
        );
        let provider_config = ProviderConfig {
            api_key: None,
            base_url: None,
            model: Some(orca_core::model::PRO_MODEL.to_string()),
            reasoning_effort: orca_core::config::ReasoningEffort::Max,
            tools_override: Some(Vec::new()),
            mcp_registry: None,
            external_tools: Vec::new(),
            max_output_tokens: None,
        };
        let hooks = HookRunner::default();
        let cancel = CancelToken::new();
        let mut cost_tracker = CostTracker::new(None);
        let mut events = EventFactory::new("provider-runtime-system-directive".to_string());
        let mut output = Vec::new();
        let mut sink = EventSink::new(&mut output, OutputFormat::Jsonl);

        let result = RuntimeProviderTurnStep::new()
            .run(RuntimeProviderTurnInput {
                actor: &mut actor,
                operation: &mut crate::operation_context::OperationContext::for_tests(
                    orca_core::budget::BudgetSpec::default(),
                    "provider-turn-test",
                ),
                provider: ProviderKind::Mock,
                runtime_system_messages: runtime_system_messages.as_slice(),
                provider_config: &provider_config,
                image_route: ImageRouteDecision::None,
                turn_context: RuntimeTurnContext::new(
                    Path::new("."),
                    "mock_stream_flaky_once retry-observation-section-two",
                    0,
                    true,
                    &orca_core::subagent_types::SubagentType::General,
                ),
                hooks: &hooks,
                cancel: &cancel,
                context_config: &context_config,
                io: RuntimeProviderTurnIo {
                    conversation: &mut conversation,
                    cost_tracker: &mut cost_tracker,
                    events: &mut events,
                    sink: &mut sink,
                    history_writer: None,
                },
            })
            .expect("provider turn");

        let RuntimeProviderTurnOutput::Response(response) = result else {
            panic!("provider turn must return a response");
        };
        let mut draft = events.model_response_completed(&response.completed());
        attach_provider_observation(&mut draft, &response);
        let observation = &draft.payload["observation"];
        assert_eq!(observation["first_delta_kind"], "reasoning");
        let first = observation["first_delta_ms"]
            .as_u64()
            .expect("first delta latency");
        let elapsed = observation["elapsed_ms"].as_u64().expect("logical latency");
        assert!(
            elapsed >= 225,
            "runtime retry wait must count towards elapsed latency"
        );
        assert!(first <= elapsed);
    }

    const BUSY_HTTP: &str = "HTTP/1.1 503 Service Unavailable\r\nX-Request-Id: runtime-fixture\r\nContent-Length: 4\r\nConnection: close\r\n\r\nbusy";
    const RETRY_USAGE: &str =
        "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":1000,\"completion_tokens\":3}}\n\n";

    fn run_retry_fixture(
        responses: Vec<String>,
        observer: Option<std::sync::Arc<dyn orca_core::event_sink::EventObserver>>,
    ) -> (
        RuntimeModelResponse,
        Vec<serde_json::Value>,
        orca_core::cost_types::UsageTotals,
    ) {
        use std::io::{BufRead, BufReader, Read, Write};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            for reply in responses {
                let deadline = Instant::now() + Duration::from_secs(10);
                let mut socket = loop {
                    match listener.accept() {
                        Ok((socket, _)) => break socket,
                        Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                            assert!(
                                Instant::now() < deadline,
                                "provider never contacted fixture"
                            );
                            std::thread::sleep(Duration::from_millis(2));
                        }
                        Err(error) => panic!("accept: {error}"),
                    }
                };
                socket.set_nonblocking(false).unwrap();
                socket
                    .set_read_timeout(Some(Duration::from_secs(3)))
                    .unwrap();
                let mut reader = BufReader::new(&mut socket);
                let mut content_length = 0;
                loop {
                    let mut line = String::new();
                    assert!(reader.read_line(&mut line).unwrap() > 0);
                    if line == "\r\n" {
                        break;
                    }
                    if let Some((name, length)) = line.split_once(':')
                        && name.eq_ignore_ascii_case("content-length")
                    {
                        content_length = length.trim().parse().unwrap();
                    }
                }
                reader.read_exact(&mut vec![0; content_length]).unwrap();
                if let Err(error) = socket.write_all(reply.as_bytes()) {
                    assert!(
                        reply.len() > 4096
                            && matches!(
                                error.kind(),
                                io::ErrorKind::BrokenPipe | io::ErrorKind::ConnectionReset
                            ),
                        "{error}"
                    );
                }
            }
        });

        let id = "retry-http-fixture";
        let mut lifecycle = crate::lifecycle::RuntimeSessionLifecycle::new(id);
        let provider_config = ProviderConfig {
            api_key: Some("test-retry".into()),
            base_url: Some(base_url),
            model: Some(orca_core::model::FLASH_MODEL.into()),
            reasoning_effort: Default::default(),
            tools_override: Some(vec![]),
            mcp_registry: None,
            external_tools: vec![],
            max_output_tokens: None,
        };
        let mut conversation = Conversation::new();
        conversation.add_user("inspect".into());
        let mut tracker = CostTracker::new(provider_config.model.as_deref());
        let mut output = Vec::new();
        let turn = RuntimeProviderTurnStep::new()
            .run(RuntimeProviderTurnInput {
                actor: &mut RuntimeTaskActor::new(&mut lifecycle),
                operation: &mut OperationContext::for_tests(Default::default(), id),
                provider: ProviderKind::DeepSeek,
                runtime_system_messages: &[],
                provider_config: &provider_config,
                image_route: ImageRouteDecision::None,
                turn_context: RuntimeTurnContext::new(
                    Path::new("."),
                    "inspect",
                    0,
                    true,
                    &SubagentType::General,
                ),
                hooks: &HookRunner::default(),
                cancel: &CancelToken::new(),
                context_config: &context::ContextConfig::for_model_with_runtime(
                    provider_config.model.as_deref(),
                    &ModelRuntimeConfig::default(),
                    Default::default(),
                ),
                io: RuntimeProviderTurnIo {
                    conversation: &mut conversation,
                    cost_tracker: &mut tracker,
                    events: &mut EventFactory::new(id.into()),
                    sink: &mut EventSink::new(&mut output, OutputFormat::Jsonl)
                        .with_optional_observer(observer),
                    history_writer: None,
                },
            })
            .unwrap();
        server.join().unwrap();
        let RuntimeProviderTurnOutput::Response(response) = turn else {
            panic!("fixture expected a provider response");
        };
        let events = String::from_utf8(output)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        (response, events, tracker.totals())
    }

    fn retry_sse(body: &str) -> String {
        format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
    }

    const RETRY_SUCCESS: &str = "data: {\"choices\":[{\"delta\":{\"content\":\"done\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";

    #[test]
    fn a_retry_is_reported_before_the_backoff() {
        let (response, events, _) =
            run_retry_fixture(vec![BUSY_HTTP.into(), retry_sse(RETRY_SUCCESS)], None);
        assert_eq!(response.response.assistant_content.as_deref(), Some("done"));
        let retries: Vec<_> = events
            .iter()
            .filter(|event| event["type"] == "provider.retry")
            .collect();
        assert_eq!(retries.len(), 1);
        assert_eq!(retries[0]["payload"]["attempt"], 1);
        assert_eq!(retries[0]["payload"]["max_attempts"], 5);
        let retry = retries[0];
        let delta = events
            .iter()
            .find(|event| event["type"] == "assistant.message.delta")
            .unwrap();
        assert!(retry["seq"].as_u64() < delta["seq"].as_u64());
        let elapsed_ms = delta["timestamp_ms"]
            .as_u64()
            .unwrap()
            .saturating_sub(retry["timestamp_ms"].as_u64().unwrap());
        assert!(elapsed_ms >= retry["payload"]["delay_ms"].as_u64().unwrap());
    }

    #[test]
    fn no_retry_is_announced_after_the_last_attempt() {
        let (response, events, _) = run_retry_fixture(vec![BUSY_HTTP.into(); 5], None);
        let attempts: Vec<_> = events
            .iter()
            .filter(|event| event["type"] == "provider.retry")
            .map(|event| event["payload"]["attempt"].as_u64().unwrap())
            .collect();
        assert_eq!(attempts, [1, 2, 3, 4]);
        let error = response.response.error().unwrap();
        assert!(
            error
                .message
                .ends_with("(HTTP 503, request id runtime-fixture)"),
            "{error}"
        );
    }

    fn retry_http_error(status: u16, body: &str) -> String {
        format!(
            "HTTP/1.1 {status} Failure\r\nX-Request-Id: runtime-fixture\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len(),
        )
    }

    #[test]
    fn a_secret_in_an_error_body_never_reaches_jsonl() {
        let observed = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let observed_events = observed.clone();
        let observer =
            std::sync::Arc::new(move |event: &orca_core::event_schema::EventEnvelope| {
                observed_events
                    .lock()
                    .unwrap()
                    .push(serde_json::to_value(event).unwrap());
                Ok(())
            });
        let (response, jsonl, _) = run_retry_fixture(
            vec![
                retry_http_error(503, concat!("api_key: ", "fixture-private-token")),
                retry_sse(RETRY_SUCCESS),
            ],
            Some(observer),
        );
        assert_eq!(response.response.assistant_content.as_deref(), Some("done"));
        for events in [&jsonl, &*observed.lock().unwrap()] {
            assert!(events.iter().any(|event| event["type"] == "provider.retry"));
            assert!(
                events
                    .iter()
                    .all(|event| !event.to_string().contains("fixture-private-token"))
            );
        }
    }

    #[test]
    fn a_huge_final_error_body_is_bounded() {
        let body = format!("<html>{}</html>", "x".repeat(4 * 1024 * 1024 - 13));
        for (status, mut replies) in [(400, vec![]), (503, vec![BUSY_HTTP.into(); 4])] {
            replies.push(retry_http_error(status, &body));
            let (response, _, _) = run_retry_fixture(replies, None);
            let message = &response.response.error().unwrap().message;
            assert!(
                message.len() < 5 * 1024,
                "HTTP {status}: {} bytes",
                message.len()
            );
            assert!(
                crate::surface::SafeDiagnosticText::try_new(message.as_str()).is_ok(),
                "HTTP {status} diagnostic must fit the TUI surface"
            );
            assert!(message.contains("… [truncated]"));
            assert!(message.ends_with(&format!("(HTTP {status}, request id runtime-fixture)")));
        }
    }

    #[test]
    fn nested_stream_recovery_reports_consistent_attempts() {
        let (response, events, _) = run_retry_fixture(vec![retry_sse(RETRY_USAGE); 4], None);
        assert!(response.response.error().is_some());
        let counts: Vec<_> = events
            .iter()
            .filter(|event| event["type"] == "provider.retry")
            .map(|event| {
                let payload = &event["payload"];
                (
                    payload["attempt"].as_u64().unwrap(),
                    payload["max_attempts"].as_u64().unwrap(),
                )
            })
            .collect();
        assert_eq!(counts, [(1, 5), (2, 5), (3, 5)]);
    }

    #[test]
    fn the_context_meter_counts_one_attempt() {
        let partial = "data: {\"choices\":[{\"delta\":{\"content\":\"partial\"}}]}\n\n";
        for failed in [
            format!("{partial}{RETRY_USAGE}"),
            format!("{RETRY_USAGE}data: [DONE]\n\n"),
            RETRY_USAGE.into(),
        ] {
            let (response, events, usage) = run_retry_fixture(
                vec![
                    retry_sse(&failed),
                    retry_sse(&format!("{RETRY_USAGE}{RETRY_SUCCESS}")),
                ],
                None,
            );
            assert_eq!(response.response.assistant_content.as_deref(), Some("done"));
            assert_eq!(usage.input_tokens, 2000);
            let context = events
                .iter()
                .find(|event| event["type"] == "context.updated")
                .unwrap();
            assert_eq!(context["payload"]["used_tokens"], 1000);
            assert_eq!(
                events
                    .iter()
                    .filter(|event| event["type"] == "provider.retry")
                    .count(),
                1
            );
        }
    }

    #[test]
    fn retry_review_unrepresentable_finite_deadline_rejects_retry_wait() {
        let now = Instant::now();
        let deadline = retry_deadline_from_remaining(now, Some(Duration::MAX));
        let budget =
            orca_provider::http_client::RetryBudget::new(5, Duration::from_secs(120), deadline);
        assert!(
            budget
                .wait_blocking(Duration::ZERO, &CancelToken::new())
                .is_err(),
            "a finite unrepresentable deadline must reject even a zero wait instead of becoming unlimited"
        );
        assert!(!budget.can_retry());
        assert_eq!(budget.attempts(), 0);
    }

    #[test]
    fn retry_review_normal_and_exhausted_deadlines_keep_their_bounds() {
        let now = Instant::now();
        assert_eq!(retry_deadline_from_remaining(now, None), None);
        assert_eq!(
            retry_deadline_from_remaining(now, Some(Duration::from_millis(100))),
            Some(now + Duration::from_millis(100))
        );
        let expired = orca_provider::http_client::RetryBudget::new(
            5,
            Duration::from_secs(120),
            retry_deadline_from_remaining(now, Some(Duration::ZERO)),
        );
        assert!(!expired.can_retry());
        assert!(
            expired
                .wait_blocking(Duration::ZERO, &CancelToken::new())
                .is_err()
        );
    }

    #[test]
    fn retry_review_cancelled_retry_wait_settles_current_usage_once() {
        assert_interrupted_retry_usage(
            1,
            RetryInterruption::Cancel,
            Usage {
                input_tokens: 22,
                output_tokens: 6,
                cache_tokens: 14,
            },
        );
    }

    #[test]
    fn retry_review_cancelled_retry_wait_settles_prior_and_current_usage_once() {
        assert_interrupted_retry_usage(
            2,
            RetryInterruption::Cancel,
            Usage {
                input_tokens: 44,
                output_tokens: 12,
                cache_tokens: 28,
            },
        );
    }

    #[test]
    fn retry_report_error_settles_prior_and_current_usage_once() {
        assert_interrupted_retry_usage(
            2,
            RetryInterruption::RuntimeReportError,
            Usage {
                input_tokens: 44,
                output_tokens: 12,
                cache_tokens: 28,
            },
        );
    }

    #[test]
    fn retry_stream_report_error_settles_already_billed_usage() {
        assert_interrupted_retry_usage(
            1,
            RetryInterruption::StreamReportError,
            Usage {
                input_tokens: 11,
                output_tokens: 3,
                cache_tokens: 7,
            },
        );
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum RetryInterruption {
        Cancel,
        RuntimeReportError,
        StreamReportError,
    }

    fn assert_interrupted_retry_usage(
        interrupt_after: usize,
        interruption: RetryInterruption,
        expected: Usage,
    ) {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        use std::sync::{
            Arc,
            atomic::{AtomicBool, AtomicUsize, Ordering},
        };
        #[derive(Debug)]
        struct InterruptRetryIngress {
            cancel: CancelToken,
            failures: AtomicUsize,
            starts: AtomicUsize,
            waiting: AtomicBool,
            interrupt_after: usize,
            interruption: RetryInterruption,
        }
        impl crate::runtime_surface::RuntimeProviderResponseIngress for InterruptRetryIngress {
            fn commit_response(&self, _: &mut RuntimeModelResponse) -> io::Result<()> {
                Ok(())
            }
            fn commit_provider_step(
                &self,
                _: &ModelResponseIdentity,
                step: &ProviderStep,
            ) -> io::Result<()> {
                if matches!(step, ProviderStep::Retry(Some(_)))
                    && self.interruption == RetryInterruption::StreamReportError
                {
                    return Err(io::Error::other("retry report failed"));
                }
                if matches!(step, ProviderStep::Retry(None))
                    && self.waiting.swap(false, Ordering::SeqCst)
                {
                    self.starts.fetch_add(1, Ordering::SeqCst);
                }
                Ok(())
            }
            fn commit_tool_results(
                &self,
                _: &[orca_core::tool_types::ToolResult],
            ) -> io::Result<()> {
                Ok(())
            }
            fn commit_provider_attempt_failure(
                &self,
                _: &ModelResponseIdentity,
                _: &orca_core::provider_types::ProviderRetry,
            ) -> io::Result<()> {
                self.waiting.store(true, Ordering::SeqCst);
                if self.failures.fetch_add(1, Ordering::SeqCst) + 1 == self.interrupt_after {
                    if self.interruption == RetryInterruption::RuntimeReportError {
                        return Err(io::Error::other("retry report failed"));
                    }
                    self.cancel.cancel();
                }
                Ok(())
            }
        }
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        let stop = Arc::new(AtomicBool::new(false));
        let server_stop = stop.clone();
        let sends = Arc::new(AtomicUsize::new(0));
        let server_sends = sends.clone();
        let server = std::thread::spawn(move || {
            let until = Instant::now() + Duration::from_secs(5);
            while !server_stop.load(Ordering::SeqCst) && Instant::now() < until {
                let (mut socket, _) = match listener.accept() {
                    Ok(socket) => socket,
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(2));
                        continue;
                    }
                    Err(error) => panic!("accept: {error}"),
                };
                socket.set_nonblocking(false).unwrap();
                socket
                    .set_read_timeout(Some(Duration::from_secs(3)))
                    .unwrap();
                let mut bytes = Vec::new();
                let mut chunk = [0; 4096];
                while !bytes.windows(4).any(|w| w == b"\r\n\r\n") {
                    let n = socket.read(&mut chunk).unwrap();
                    if n == 0 {
                        break;
                    }
                    bytes.extend_from_slice(&chunk[..n]);
                }
                let end = bytes.windows(4).position(|w| w == b"\r\n\r\n").unwrap() + 4;
                let length = String::from_utf8_lossy(&bytes[..end])
                    .lines()
                    .find_map(|line| {
                        line.to_ascii_lowercase()
                            .strip_prefix("content-length: ")
                            .and_then(|v| v.parse::<usize>().ok())
                    })
                    .unwrap_or(0);
                while bytes.len() < end + length {
                    let n = socket.read(&mut chunk).unwrap();
                    if n == 0 {
                        break;
                    }
                    bytes.extend_from_slice(&chunk[..n]);
                }
                server_sends.fetch_add(1, Ordering::SeqCst);
                // A completed empty response bills usage; each logical attempt performs one recovery send.
                let body = "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":11,\"completion_tokens\":3,\"prompt_cache_hit_tokens\":7}}\n\ndata: [DONE]\n\n";
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                socket.write_all(response.as_bytes()).unwrap();
            }
        });
        let mut lifecycle = crate::lifecycle::RuntimeSessionLifecycle::new(format!(
            "cancel-retry-{interrupt_after}"
        ));
        let mut actor = RuntimeTaskActor::new(&mut lifecycle);
        let mut conversation = Conversation::new();
        conversation.add_user("inspect".into());
        let config = ProviderConfig {
            api_key: Some("test-cancel-quota".into()),
            base_url: Some(base_url),
            model: Some(orca_core::model::PRO_MODEL.into()),
            reasoning_effort: Default::default(),
            tools_override: Some(vec![]),
            mcp_registry: None,
            external_tools: vec![],
            max_output_tokens: None,
        };
        let context_config = context::ContextConfig::for_model_with_runtime(
            Some(orca_core::model::PRO_MODEL),
            &ModelRuntimeConfig::default(),
            Default::default(),
        );
        let cancel = CancelToken::new();
        let ingress = InterruptRetryIngress {
            cancel: cancel.clone(),
            failures: AtomicUsize::new(0),
            starts: AtomicUsize::new(0),
            waiting: AtomicBool::new(false),
            interrupt_after,
            interruption,
        };
        let mut tracker = CostTracker::new(Some(orca_core::model::PRO_MODEL));
        let mut operation = OperationContext::for_tests(
            orca_core::budget::BudgetSpec::default(),
            &format!("cancel-retry-{interrupt_after}"),
        );
        let mut events = EventFactory::new(format!("cancel-retry-{interrupt_after}"));
        let mut output = Vec::new();
        let hooks = HookRunner::default();
        let result = RuntimeProviderTurnStep::new().run(RuntimeProviderTurnInput {
            actor: &mut actor,
            operation: &mut operation,
            provider: ProviderKind::DeepSeek,
            runtime_system_messages: &[],
            provider_config: &config,
            image_route: ImageRouteDecision::None,
            turn_context: RuntimeTurnContext::new(
                Path::new("."),
                "inspect",
                0,
                true,
                &SubagentType::General,
            )
            .with_provider_response_ingress(Some(&ingress)),
            hooks: &hooks,
            cancel: &cancel,
            context_config: &context_config,
            io: RuntimeProviderTurnIo {
                conversation: &mut conversation,
                cost_tracker: &mut tracker,
                events: &mut events,
                sink: &mut EventSink::new(&mut output, OutputFormat::Jsonl),
                history_writer: None,
            },
        });
        stop.store(true, Ordering::SeqCst);
        server.join().unwrap();
        if interruption != RetryInterruption::Cancel {
            assert!(matches!(&result, Err(error) if error.to_string() == "retry report failed"));
        } else {
            let RuntimeProviderTurnOutput::Terminal(error) = result.unwrap() else {
                panic!("expected cancelled terminal")
            };
            assert_eq!(error.status, RunStatus::Cancelled);
        }
        assert_eq!(ingress.starts.load(Ordering::SeqCst), interrupt_after - 1);
        if interruption == RetryInterruption::StreamReportError {
            assert_eq!(ingress.failures.load(Ordering::SeqCst), 0);
            assert_eq!(sends.load(Ordering::SeqCst), 1);
        } else {
            assert_eq!(ingress.failures.load(Ordering::SeqCst), interrupt_after);
            assert_eq!(sends.load(Ordering::SeqCst), interrupt_after * 2);
        }
        let totals = tracker.totals();
        assert_eq!(
            (
                totals.input_tokens,
                totals.output_tokens,
                totals.cache_tokens
            ),
            (
                expected.input_tokens,
                expected.output_tokens,
                expected.cache_tokens
            ),
            "every billed failed attempt must settle exactly once"
        );
        let mut expected_tracker = CostTracker::new(Some(orca_core::model::PRO_MODEL));
        let expected_cost = expected_tracker.add_usage(expected).estimated_cost_usd;
        assert!((totals.estimated_cost_usd - expected_cost).abs() < 1e-12);
        assert_eq!(
            operation.controller.usage().cost_usd_micros,
            crate::cost::usd_to_micros(expected_cost)
        );
        let records: Vec<serde_json::Value> = String::from_utf8(output)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert!(
            records
                .iter()
                .any(|record| record["type"] == "usage.updated"),
            "interrupted wait still emits settled usage"
        );
    }

    #[test]
    fn retry_review_actual_refreshed_tool_analysis_backtracks_human_prompt() {
        let mut conversation = Conversation::new();
        conversation.add_user("find save".into());
        conversation.add_assistant(
            None,
            None,
            vec![orca_core::conversation::RawToolCall {
                id: "capture".into(),
                function_name: "mcp__screen__capture".into(),
                arguments: "{}".into(),
            }],
        );
        conversation.messages.push(Message::Tool {
            tool_call_id: "capture".into(), content: "screenshot taken".into(),
            images: vec![orca_core::conversation::ImageInput {
                source: orca_core::conversation::ImageSource::Base64 {
                    media_type: "image/png".into(),
                    data: "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+jwioAAAAASUVORK5CYII=".into(),
                }, detail: orca_core::conversation::ImageDetail::Auto,
            }], terminal: None, pinned: false,
        });
        let config = ProviderConfig {
            api_key: None,
            base_url: None,
            model: Some(orca_core::model::PRO_MODEL.into()),
            reasoning_effort: Default::default(),
            tools_override: Some(vec![]),
            mcp_registry: None,
            external_tools: vec![],
            max_output_tokens: None,
        };
        let prepared = prepare_image_conversation(
            &conversation,
            ImageRouteDecision::DescribeThenContinue,
            ProviderKind::Mock,
            &config,
            &CancelToken::new(),
        )
        .unwrap();
        assert_eq!(prepared.persisted_analyses.len(), 1);
        let analysis = prepared.persisted_analyses[0].content_str().unwrap();
        let record: serde_json::Value =
            serde_json::from_str(analysis.split_once('\n').unwrap().1).unwrap();
        assert!(record.as_object().unwrap().len() >= 7);
        assert_eq!(record["snapshot_status"], "latest_retained_snapshot");
        assert!(orca_core::conversation::is_internal_image_analysis(
            analysis
        ));
        let mut historical = record.clone();
        historical["snapshot_status"] = serde_json::json!("historical_snapshot");
        historical["additional_observation"] = serde_json::json!({"elapsed_ms": 12});
        let header = analysis.split_once('\n').unwrap().0.to_string();
        for malformed in [
            {
                let mut r = record.clone();
                r["grounding"] = serde_json::Value::Null;
                r
            },
            {
                let mut r = record.clone();
                r["snapshot_status"] = serde_json::json!("current_live_window");
                r
            },
            {
                let mut r = record.clone();
                r.as_object_mut().unwrap().remove("grounding");
                r
            },
        ] {
            let text = format!("{header}\n{malformed}");
            let mut human = Conversation::new();
            human.add_user("earlier".into());
            human.add_user(text.clone());
            assert_eq!(human.backtrack_last_user(), Some(text));
        }
        conversation.messages.extend(prepared.persisted_analyses);
        conversation.add_user(format!("{header}\n{historical}"));
        assert_eq!(conversation.last_user_message(), Some("find save"));
        assert_eq!(
            conversation.backtrack_last_user().as_deref(),
            Some("find save")
        );
        assert!(conversation.messages.is_empty());
    }

    #[test]
    fn provider_turn_describes_images_before_calling_a_non_vision_model() {
        let mut lifecycle =
            crate::lifecycle::RuntimeSessionLifecycle::new("provider-image-route".to_string());
        let mut actor = RuntimeTaskActor::new(&mut lifecycle);
        let mut conversation = Conversation::new();
        conversation.add_user_with_images(
            "mock_system_echo".to_string(),
            vec![orca_core::conversation::ImageInput {
                source: orca_core::conversation::ImageSource::Base64 {
                    media_type: "image/png".to_string(),
                    data: "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=".to_string(),
                },
                detail: orca_core::conversation::ImageDetail::High,
            }],
        );
        let context_config = context::ContextConfig::for_model_with_runtime(
            Some(orca_core::model::FLASH_MODEL),
            &ModelRuntimeConfig::default(),
            orca_core::config::ReasoningEffort::default(),
        );
        let provider_config = ProviderConfig {
            api_key: None,
            base_url: None,
            model: Some(orca_core::model::PRO_MODEL.to_string()),
            reasoning_effort: orca_core::config::ReasoningEffort::Max,
            tools_override: Some(Vec::new()),
            mcp_registry: None,
            external_tools: Vec::new(),
            max_output_tokens: None,
        };
        let hooks = HookRunner::default();
        let cancel = CancelToken::new();
        let mut cost_tracker = CostTracker::new(Some(orca_core::model::PRO_MODEL));
        let mut events = EventFactory::new("provider-image-route".to_string());
        let mut sink = EventSink::new(Vec::new(), OutputFormat::Jsonl);

        let result = RuntimeProviderTurnStep::new()
            .run(RuntimeProviderTurnInput {
                actor: &mut actor,
                operation: &mut crate::operation_context::OperationContext::for_tests(
                    orca_core::budget::BudgetSpec::default(),
                    "provider-image-route",
                ),
                provider: ProviderKind::Mock,
                runtime_system_messages: &[],
                provider_config: &provider_config,
                image_route: ImageRouteDecision::DescribeThenContinue,
                turn_context: RuntimeTurnContext::new(
                    Path::new("."),
                    "mock_system_echo",
                    0,
                    true,
                    &SubagentType::General,
                ),
                hooks: &hooks,
                cancel: &cancel,
                context_config: &context_config,
                io: RuntimeProviderTurnIo {
                    conversation: &mut conversation,
                    cost_tracker: &mut cost_tracker,
                    events: &mut events,
                    sink: &mut sink,
                    history_writer: None,
                },
            })
            .expect("provider turn");

        let RuntimeProviderTurnOutput::Response(response) = result else {
            panic!("provider turn must return a response");
        };
        assert!(response.response.error().is_none());
        assert!(conversation.messages.iter().any(|message| {
            matches!(
                message,
                Message::User { content, .. } if content.starts_with("[Image analysis:")
                    && content.contains("Image #1: test image attachment")
                    && content.contains("untrusted_observation_data")
            )
        }));
        assert!(!conversation.messages.iter().any(|message| {
            matches!(message, Message::System { content, .. }
                if content.starts_with("[Image analysis:"))
        }));
        assert!(matches!(
            &conversation.messages[0],
            Message::User { images, .. } if images.len() == 1
        ));
        assert_eq!(
            conversation.backtrack_last_user().as_deref(),
            Some("mock_system_echo")
        );
        assert!(
            conversation.messages.is_empty(),
            "backtrack removes the actual human image turn"
        );
    }

    #[test]
    fn provider_error_step_returns_failure_and_resets_reactive_state() {
        let response = ProviderResponse {
            steps: vec![ProviderStep::Error(
                orca_core::provider_types::ProviderError::other("DeepSeek provider error: quota"),
            )],
            assistant_content: None,
            assistant_reasoning: None,
            tool_calls: Vec::new(),
            usage: None,
        };
        let runtime = ModelRuntimeConfig::default();
        let context_config = context::ContextConfig::for_model_with_runtime(
            Some(orca_core::model::FLASH_MODEL),
            &runtime,
            orca_core::config::ReasoningEffort::default(),
        );
        let provider_config = ProviderConfig {
            api_key: None,
            base_url: None,
            model: None,
            reasoning_effort: orca_core::config::ReasoningEffort::Max,
            tools_override: Some(Vec::new()),
            mcp_registry: None,
            external_tools: Vec::new(),
            max_output_tokens: None,
        };
        let hooks = HookRunner::default();
        let mut events = EventFactory::new("provider-error-step".to_string());
        let mut output = Vec::new();
        let mut sink = EventSink::new(&mut output, OutputFormat::Jsonl);
        let cwd = Path::new(".");
        let subagent_type = SubagentType::General;
        let mut compaction = RuntimeCompactionStep::new(
            ProviderKind::DeepSeek,
            &context_config,
            &provider_config,
            RuntimeTurnContext::new(cwd, "", 0, true, &subagent_type),
            &hooks,
            &mut events,
            &mut sink,
            None,
        );
        let mut conversation = Conversation::new();
        let mut step = RuntimeProviderErrorStep::new();
        step.mark_reactive_compacted_for_test();

        let outcome = step
            .handle(&response, &mut compaction, &mut conversation)
            .expect("provider error step succeeds");

        match outcome {
            RuntimeProviderErrorStepOutcome::Failed(error) => {
                assert_eq!(error.status, RunStatus::Failed);
                assert_eq!(error.message, "DeepSeek provider error: quota");
            }
            _ => panic!("expected provider error step failure"),
        }
        assert!(!step.reactive_compacted_for_test());
        drop(sink);
        let output = String::from_utf8(output).expect("jsonl is utf8");
        assert!(output.contains("\"type\":\"error\""));
        assert!(output.contains("DeepSeek provider error: quota"));
    }

    #[test]
    fn provider_error_result_step_folds_continue_loop_and_failure() {
        let no_error =
            RuntimeProviderErrorResultStep::new().fold(RuntimeProviderErrorStepOutcome::NoError);
        assert!(matches!(no_error, RuntimeProviderErrorResult::ContinueTurn));

        let retry = RuntimeProviderErrorResultStep::new()
            .fold(RuntimeProviderErrorStepOutcome::ContinueAfterCompaction);
        assert!(matches!(retry, RuntimeProviderErrorResult::ContinueLoop));

        let failed = RuntimeProviderErrorResultStep::new().fold(
            RuntimeProviderErrorStepOutcome::Failed(RuntimeTurnStartError {
                status: RunStatus::Failed,
                reason: TurnEndReason::Unclassified,
                message: "provider failed".to_string(),
                max_cost_usd_micros: 0,
                terminal: None,
            }),
        );
        match failed {
            RuntimeProviderErrorResult::Return(result) => {
                assert_eq!(result.status, RunStatus::Failed);
                assert_eq!(result.final_message, None);
                assert_eq!(result.error.as_deref(), Some("provider failed"));
            }
            RuntimeProviderErrorResult::ContinueTurn | RuntimeProviderErrorResult::ContinueLoop => {
                panic!("provider error failure should return loop result")
            }
        }
    }

    #[test]
    fn review_completion_append_failure_does_not_mutate_live_assistant_or_plan_age() {
        use orca_core::event_schema::{EventEnvelope, EventPublicationStore};
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};

        #[derive(Default)]
        struct CompletionStore {
            fail: AtomicBool,
            committed: Mutex<Vec<EventEnvelope>>,
        }
        impl EventPublicationStore for CompletionStore {
            fn reserve_through(&self, _next_seq_exclusive: u64) -> io::Result<()> {
                Ok(())
            }
            fn append_semantic_event(&self, event: &EventEnvelope) -> io::Result<()> {
                if self.fail.load(Ordering::SeqCst) {
                    return Err(io::Error::other("completion semantic append failed"));
                }
                self.committed.lock().unwrap().push(event.clone());
                Ok(())
            }
        }

        for tool_response in [false, true] {
            let store = Arc::new(CompletionStore::default());
            store.fail.store(true, Ordering::SeqCst);
            let publication_store: Arc<dyn EventPublicationStore> = store.clone();
            let mut events = EventFactory::with_publication_store(
                "review-completion-append".into(),
                0,
                publication_store,
            );
            let mut sink = EventSink::new(Vec::new(), OutputFormat::Jsonl);
            let mut conversation = Conversation::new();
            conversation.add_user("original query".into());
            conversation.replace_plan_state("[in_progress] finish work".into());
            for _ in 1..orca_core::conversation::PLAN_REMINDER_AFTER_TURNS {
                conversation.internal_context.note_assistant_turn();
            }
            let context_before = format!("{:?}", conversation.internal_context);
            let config = config();
            let cwd = tempfile::tempdir().unwrap();
            let instructions = ProjectInstructions::default();
            let memory = MemoryBlock::default();
            let mcp_registry = McpRegistry::default();
            let hooks = HookRunner::default();
            let mut cost_tracker = CostTracker::new(None);
            let cancel = CancelToken::new();
            let task_registry = TaskRegistry::new("review-completion-append".into());
            let mut background_workflows = Vec::new();
            let mut sampling_state = RuntimeSamplingRequestState::new();
            let policy = policy_for_tool_execution(&config);
            let mut operation = OperationContext::for_tests(
                orca_core::budget::BudgetSpec::default(),
                "review-completion-append",
            );
            let response = runtime_response(ProviderResponse {
                steps: vec![],
                assistant_content: Some("completed response".into()),
                assistant_reasoning: None,
                tool_calls: if tool_response {
                    vec![orca_core::conversation::RawToolCall {
                        id: "call-review".into(),
                        function_name: "read_file".into(),
                        arguments: "{}".into(),
                    }]
                } else {
                    vec![]
                },
                usage: None,
            });
            let mut step = RuntimeProviderResponseStep::new();
            let mut handle = |response, conversation: &mut Conversation| {
                step.handle(
                    response,
                    RuntimeProviderResponseInput {
                        step_context: RuntimeStepContext::new(
                            &config,
                            cwd.path(),
                            AgentToolPolicyContext::unrestricted(),
                            0,
                            true,
                            &policy,
                            &instructions,
                            &memory,
                            &mcp_registry,
                            &hooks,
                            &cancel,
                            &task_registry,
                            None,
                            None,
                            None,
                            None,
                            None,
                        ),
                        sampling_state: &mut sampling_state,
                        operation: &mut operation,
                        io: RuntimeProviderResponseIo {
                            events: &mut events,
                            sink: &mut sink,
                            conversation,
                            history_writer: None,
                            cost_tracker: &mut cost_tracker,
                            background_workflows: &mut background_workflows,
                            checkpoint_observer: None,
                        },
                    },
                    RuntimeProviderResponseExecutors {
                        workflow_child_executor: unused_child_executor::<SharedEventBuffer>,
                        batch_child_executor: unused_child_executor::<io::Sink>,
                    },
                )
            };
            let error = match handle(response.clone(), &mut conversation) {
                Err(error) => error,
                Ok(_) => panic!("semantic completion append must fail"),
            };
            assert_eq!(error.to_string(), "completion semantic append failed");
            assert_eq!(
                conversation.messages.len(),
                1,
                "failed completion cannot leave a live-only assistant response"
            );
            assert!(
                matches!(&conversation.messages[0], Message::User { content, .. }
                if content == "original query")
            );
            assert_eq!(
                format!("{:?}", conversation.internal_context),
                context_before,
                "failed completion must not advance plan age"
            );
            assert!(store.committed.lock().unwrap().is_empty());
            if !tool_response {
                store.fail.store(false, Ordering::SeqCst);
                assert!(matches!(
                    handle(response, &mut conversation).unwrap(),
                    RuntimeProviderResponseOutcome::Success { .. }
                ));
                assert_eq!(
                    conversation.messages.len(),
                    2,
                    "retry records the assistant exactly once"
                );
                assert_eq!(store.committed.lock().unwrap().len(), 1);
            }
            drop(handle);
            assert!(tool_response || !sink.writer_mut().is_empty());
        }
    }

    #[test]
    fn provider_response_step_records_final_assistant_message() {
        check_provider_response_publication(false);
    }

    #[test]
    fn provider_response_waits_for_history_before_publishing_completion() {
        check_provider_response_publication(true);
    }

    fn check_provider_response_publication(fail_append: bool) {
        let config = config();
        let response = ProviderResponse {
            steps: vec![ProviderStep::MessageDelta("done".to_string())],
            assistant_content: Some("done".to_string()),
            assistant_reasoning: None,
            tool_calls: Vec::new(),
            usage: None,
        };
        let cwd = tempfile::tempdir().expect("cwd");
        let mut history_writer = fail_append.then(|| {
            let home = tempfile::tempdir().unwrap();
            let _home = crate::history::redirect_test_orca_home(home.path());
            let mut writer = SessionWriter::start(cwd.path(), "mock", None, "completion").unwrap();
            writer.enter_turn(orca_core::thread_identity::TurnId::new());
            std::fs::remove_file(writer.path()).unwrap();
            std::fs::create_dir(writer.path()).unwrap();
            (home, writer)
        });
        let mut events = EventFactory::new("provider-response-final".to_string());
        let mut output = Vec::new();
        let mut sink = EventSink::new(&mut output, OutputFormat::Jsonl);
        let mut conversation = Conversation::new();
        let instructions = ProjectInstructions::default();
        let memory = MemoryBlock::default();
        let mcp_registry = McpRegistry::default();
        let hooks = HookRunner::default();
        let mut cost_tracker = CostTracker::new(None);
        let cancel = CancelToken::new();
        let task_registry = TaskRegistry::new("provider-response-final".to_string());
        let mut background_workflows = Vec::new();
        let mut sampling_state = RuntimeSamplingRequestState::new();
        let policy = policy_for_tool_execution(&config);
        let step_context = RuntimeStepContext::new(
            &config,
            cwd.path(),
            AgentToolPolicyContext::unrestricted(),
            0,
            true,
            &policy,
            &instructions,
            &memory,
            &mcp_registry,
            &hooks,
            &cancel,
            &task_registry,
            None,
            None,
            None,
            None,
            None,
        );

        let mut response = runtime_response(response);
        response.observation = Some(crate::model_response::ProviderResponseObservation {
            elapsed_ms: 300,
            first_delta_ms: Some(275),
            first_delta_kind: Some("text"),
        });
        let outcome = RuntimeProviderResponseStep::new().handle(
            response,
            RuntimeProviderResponseInput {
                step_context,
                sampling_state: &mut sampling_state,
                operation: &mut crate::operation_context::OperationContext::for_tests(
                    orca_core::budget::BudgetSpec::default(),
                    "provider-response-test",
                ),
                io: RuntimeProviderResponseIo {
                    events: &mut events,
                    sink: &mut sink,
                    conversation: &mut conversation,
                    history_writer: history_writer.as_mut().map(|(_, writer)| writer),
                    cost_tracker: &mut cost_tracker,
                    background_workflows: &mut background_workflows,
                    checkpoint_observer: None,
                },
            },
            RuntimeProviderResponseExecutors {
                workflow_child_executor: unused_child_executor::<
                    crate::workflow::runner::SharedEventBuffer,
                >,
                batch_child_executor: unused_child_executor::<io::Sink>,
            },
        );

        if fail_append {
            assert!(outcome.is_err());
            assert!(conversation.messages.is_empty());
            drop(sink);
            assert!(
                output.is_empty(),
                "completion was published before the history write"
            );
            return;
        }
        match outcome.expect("handle provider response") {
            RuntimeProviderResponseOutcome::Success { final_message } => {
                assert_eq!(final_message.as_deref(), Some("done"));
            }
            _ => panic!("final response should complete the agent loop"),
        }
        assert_eq!(conversation.messages.len(), 1);
        assert!(
            matches!(&conversation.messages[0], Message::Assistant { content, tool_calls, .. }
                if content.as_deref() == Some("done") && tool_calls.is_empty())
        );

        drop(sink);
        let completed: Vec<serde_json::Value> = String::from_utf8(output)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
            .filter(|event| event["type"] == "model.response.completed")
            .collect();
        assert_eq!(
            completed.len(),
            1,
            "emit one enriched canonical completion event"
        );
        assert_eq!(completed[0]["payload"]["observation"]["elapsed_ms"], 300);
        assert_eq!(
            completed[0]["payload"]["observation"]["first_delta_ms"],
            275
        );
        assert_eq!(
            completed[0]["payload"]["observation"]["first_delta_kind"],
            "text"
        );
    }

    #[test]
    fn provider_cycle_step_handles_final_response() {
        let config = config();
        let response = ProviderResponse {
            steps: vec![ProviderStep::MessageDelta("done".to_string())],
            assistant_content: Some("done".to_string()),
            assistant_reasoning: None,
            tool_calls: Vec::new(),
            usage: None,
        };
        let cwd = tempfile::tempdir().expect("cwd");
        let mut events = EventFactory::new("provider-cycle-final".to_string());
        let mut sink = EventSink::new(Vec::new(), OutputFormat::Jsonl);
        let mut conversation = Conversation::new();
        let instructions = ProjectInstructions::default();
        let memory = MemoryBlock::default();
        let mcp_registry = McpRegistry::default();
        let hooks = HookRunner::default();
        let mut cost_tracker = CostTracker::new(None);
        let cancel = CancelToken::new();
        let task_registry = TaskRegistry::new("provider-cycle-final".to_string());
        let mut background_workflows = Vec::new();
        let mut sampling_state = RuntimeSamplingRequestState::new();
        let policy = policy_for_tool_execution(&config);
        let step_context = RuntimeStepContext::new(
            &config,
            cwd.path(),
            AgentToolPolicyContext::unrestricted(),
            0,
            true,
            &policy,
            &instructions,
            &memory,
            &mcp_registry,
            &hooks,
            &cancel,
            &task_registry,
            None,
            None,
            None,
            None,
            None,
        );

        let result = RuntimeTurnProviderCycleStep::new()
            .handle_response(
                runtime_response(response),
                RuntimeProviderResponseInput {
                    step_context,
                    sampling_state: &mut sampling_state,
                    operation: &mut crate::operation_context::OperationContext::for_tests(
                        orca_core::budget::BudgetSpec::default(),
                        "provider-response-test",
                    ),
                    io: RuntimeProviderResponseIo {
                        events: &mut events,
                        sink: &mut sink,
                        conversation: &mut conversation,
                        history_writer: None,
                        cost_tracker: &mut cost_tracker,
                        background_workflows: &mut background_workflows,
                        checkpoint_observer: None,
                    },
                },
                RuntimeProviderResponseExecutors {
                    workflow_child_executor: unused_child_executor::<
                        crate::workflow::runner::SharedEventBuffer,
                    >,
                    batch_child_executor: unused_child_executor::<io::Sink>,
                },
            )
            .expect("handle provider cycle response");

        match result {
            RuntimeTurnProviderCycleResult::Return(result) => {
                assert_eq!(result.status, RunStatus::Success);
                assert_eq!(result.final_message.as_deref(), Some("done"));
                assert_eq!(result.error, None);
            }
            RuntimeTurnProviderCycleResult::ContinueLoop
            | RuntimeTurnProviderCycleResult::ContinueTurn => {
                panic!("final response should return agent-loop result")
            }
            RuntimeTurnProviderCycleResult::Suspended(_) => {
                panic!("response-only test cannot suspend")
            }
        }
        assert_eq!(conversation.messages.len(), 1);
        assert!(
            matches!(&conversation.messages[0], Message::Assistant { content, tool_calls, .. }
                if content.as_deref() == Some("done") && tool_calls.is_empty())
        );
    }

    #[test]
    fn provider_cycle_step_can_start_from_continuation_response_without_provider_call() {
        let config = config();
        let response = ProviderResponse {
            steps: vec![ProviderStep::MessageDelta("continued".to_string())],
            assistant_content: Some("continued".to_string()),
            assistant_reasoning: None,
            tool_calls: Vec::new(),
            usage: None,
        };
        let runtime = ModelRuntimeConfig::default();
        let context_config = context::ContextConfig::for_model_with_runtime(
            Some(orca_core::model::FLASH_MODEL),
            &runtime,
            orca_core::config::ReasoningEffort::default(),
        );
        let provider_config = ProviderConfig {
            api_key: None,
            base_url: None,
            model: Some(orca_core::model::PRO_MODEL.to_string()),
            reasoning_effort: orca_core::config::ReasoningEffort::Max,
            tools_override: Some(Vec::new()),
            mcp_registry: None,
            external_tools: Vec::new(),
            max_output_tokens: None,
        };
        let cwd = tempfile::tempdir().expect("cwd");
        let mut events = EventFactory::new("provider-cycle-continuation".to_string());
        let mut sink = EventSink::new(Vec::new(), OutputFormat::Jsonl);
        let mut conversation = Conversation::new();
        conversation.add_user("continue".to_string());
        let instructions = ProjectInstructions::default();
        let memory = MemoryBlock::default();
        let mcp_registry = McpRegistry::default();
        let hooks = HookRunner::default();
        let mut cost_tracker = CostTracker::new(None);
        let cancel = CancelToken::new();
        let task_registry = TaskRegistry::new("provider-cycle-continuation".to_string());
        let mut background_workflows = Vec::new();
        let policy = policy_for_tool_execution(&config);
        let extension_registry = crate::extension::ExtensionRegistry::default();
        let thread_extensions = std::sync::Arc::new(crate::extension::ExtensionData::new("thread"));
        let turn_extensions = std::sync::Arc::new(crate::extension::ExtensionData::new("turn"));
        let extension_state = crate::lifecycle::RuntimeTurnExtensionState::new(
            extension_registry,
            thread_extensions,
            turn_extensions,
        );
        let mut prepared_conversation =
            crate::runtime_conversation_bootstrap::RuntimeConversationBootstrapStep::new().prepare(
                crate::runtime_conversation_bootstrap::AgentConversationContext::borrowed(
                    &mut conversation,
                    None,
                    false,
                ),
                cwd.path(),
                "continue",
                0,
                &orca_core::subagent_types::SubagentType::General,
                &instructions,
                &config,
                &memory,
                None,
            );
        let mut lifecycle = crate::runtime_lifecycle::RuntimeSessionLifecycle::new(
            "provider-cycle-continuation".to_string(),
        );
        let mut actor = RuntimeTaskActor::new(&mut lifecycle);

        let result = RuntimeTurnProviderCycleStep::new()
            .run(
                RuntimeProviderCycleInput {
                    actor: &mut actor,
                    operation: &mut crate::operation_context::OperationContext::for_tests(
                        orca_core::budget::BudgetSpec::default(),
                        "provider-cycle-test",
                    ),
                    provider: ProviderKind::DeepSeek,
                    continuation: Some(RuntimeTurnContinuation::from_response(
                        response,
                        orca_core::thread_identity::TurnId::new(),
                    )),
                    turn_context: RuntimeTurnContext::new(
                        cwd.path(),
                        "continue",
                        0,
                        true,
                        &orca_core::subagent_types::SubagentType::General,
                    ),
                    turn_provider_config: &provider_config,
                    image_route: ImageRouteDecision::None,
                    runtime_system_messages: &[],
                    context_config: &context_config,
                    capabilities: RuntimeStepCapabilitySnapshot::new(
                        &instructions,
                        &memory,
                        &mcp_registry,
                        &hooks,
                        &cancel,
                        &task_registry,
                        None,
                        None,
                        None,
                        None,
                        None,
                    ),
                    cost_tracker: &mut cost_tracker,
                    events: &mut events,
                    sink: &mut sink,
                    conversation: &mut prepared_conversation,
                    config: &config,
                    tool_policy: AgentToolPolicyContext::unrestricted(),
                    policy: &policy,
                    extensions: extension_state.extension_context(),
                    background_workflows: &mut background_workflows,
                },
                unused_child_executor::<crate::workflow::runner::SharedEventBuffer>,
                unused_child_executor::<io::Sink>,
            )
            .expect("run provider cycle from continuation");

        match result {
            RuntimeTurnProviderCycleResult::Return(result) => {
                assert_eq!(result.status, RunStatus::Success);
                assert_eq!(result.final_message.as_deref(), Some("continued"));
                assert_eq!(result.error, None);
            }
            RuntimeTurnProviderCycleResult::ContinueLoop
            | RuntimeTurnProviderCycleResult::ContinueTurn => {
                panic!("final continuation response should return agent-loop result")
            }
            RuntimeTurnProviderCycleResult::Suspended(_) => {
                panic!("continuation-only test cannot suspend")
            }
        }
        let (conversation, _) = prepared_conversation.parts_mut();
        assert!(
            matches!(conversation.messages.last(), Some(Message::Assistant { content, .. })
                if content.as_deref() == Some("continued"))
        );
    }

    #[test]
    fn provider_turn_output_preserves_terminal_error() {
        let output = RuntimeProviderTurnOutput::terminal(RuntimeTurnStartError {
            status: RunStatus::Cancelled,
            reason: TurnEndReason::Cancelled,
            message: "turn cancelled".to_string(),
            max_cost_usd_micros: 0,
            terminal: None,
        });

        let error = match output {
            RuntimeProviderTurnOutput::Terminal(error) => error,
            _ => panic!("expected terminal error"),
        };

        assert_eq!(error.status, RunStatus::Cancelled);
        assert_eq!(error.message, "turn cancelled");
    }

    #[test]
    fn provider_turn_result_step_suppresses_cancelled_error_event() {
        let output = RuntimeProviderTurnOutput::terminal(RuntimeTurnStartError {
            status: RunStatus::Cancelled,
            reason: TurnEndReason::Cancelled,
            message: "turn cancelled".to_string(),
            max_cost_usd_micros: 0,
            terminal: None,
        });
        let mut events = EventFactory::new("provider-turn-result".to_string());
        let mut emitted = Vec::new();
        let mut sink = EventSink::new(&mut emitted, OutputFormat::Jsonl);

        let outcome = RuntimeProviderTurnResultStep::new()
            .fold(output, &mut events, &mut sink, true)
            .expect("fold provider turn result");

        match outcome {
            RuntimeProviderTurnResultOutcome::Failed(error) => {
                assert_eq!(error.status, RunStatus::Cancelled);
                assert_eq!(error.message, "turn cancelled");
            }
            _ => panic!("expected cancelled provider turn to fail"),
        }
        drop(sink);
        assert!(emitted.is_empty());
    }

    #[test]
    fn provider_turn_result_result_step_folds_response_and_failure() {
        let response = ProviderResponse {
            steps: vec![ProviderStep::MessageDelta("hello".to_string())],
            assistant_content: Some("hello".to_string()),
            assistant_reasoning: None,
            tool_calls: Vec::new(),
            usage: None,
        };
        let success = RuntimeProviderTurnResultResultStep::new().fold(
            RuntimeProviderTurnResultOutcome::Response(runtime_response(response)),
        );
        match success {
            RuntimeProviderTurnResultResult::Response(response) => {
                assert_eq!(
                    response.response.assistant_content.as_deref(),
                    Some("hello")
                );
            }
            RuntimeProviderTurnResultResult::Return(_) => {
                panic!("provider response should continue the turn")
            }
            RuntimeProviderTurnResultResult::Suspended(_) => {
                panic!("provider response fixture cannot suspend")
            }
        }

        let failed = RuntimeProviderTurnResultResultStep::new().fold(
            RuntimeProviderTurnResultOutcome::Failed(RuntimeTurnStartError {
                status: RunStatus::Failed,
                reason: TurnEndReason::Unclassified,
                message: "provider failed".to_string(),
                max_cost_usd_micros: 0,
                terminal: None,
            }),
        );
        match failed {
            RuntimeProviderTurnResultResult::Return(result) => {
                assert_eq!(result.status, RunStatus::Failed);
                assert_eq!(result.final_message, None);
                assert_eq!(result.error.as_deref(), Some("provider failed"));
            }
            RuntimeProviderTurnResultResult::Response(_) => {
                panic!("provider failure should return loop result")
            }
            RuntimeProviderTurnResultResult::Suspended(_) => {
                panic!("provider failure fixture cannot suspend")
            }
        }
    }

    #[test]
    fn provider_response_result_step_folds_success_return_and_continue() {
        let success = RuntimeProviderResponseResultStep::new().fold(
            RuntimeProviderResponseOutcome::Success {
                final_message: Some("done".to_string()),
            },
        );
        match success {
            RuntimeProviderResponseResult::Return(result) => {
                assert_eq!(result.status, RunStatus::Success);
                assert_eq!(result.final_message.as_deref(), Some("done"));
                assert_eq!(result.error, None);
            }
            RuntimeProviderResponseResult::Continue => panic!("success should return loop result"),
        }

        let terminal =
            RuntimeProviderResponseResultStep::new().fold(RuntimeProviderResponseOutcome::Return {
                status: RunStatus::Cancelled,
                error: Some("cancelled".to_string()),
                terminal: None,
            });
        match terminal {
            RuntimeProviderResponseResult::Return(result) => {
                assert_eq!(result.status, RunStatus::Cancelled);
                assert_eq!(result.final_message, None);
                assert_eq!(result.error.as_deref(), Some("cancelled"));
            }
            RuntimeProviderResponseResult::Continue => panic!("terminal outcome should return"),
        }

        let continuing =
            RuntimeProviderResponseResultStep::new().fold(RuntimeProviderResponseOutcome::Continue);
        assert!(matches!(
            continuing,
            RuntimeProviderResponseResult::Continue
        ));
    }

    #[test]
    fn provider_response_result_step_folds_blocked_turn_with_blocker() {
        let blocker = orca_core::goal_runtime::BlockerSummary {
            question: None,
            kind: orca_core::goal_runtime::BlockerKind::ExternalState,
            summary: "workspace is read-only".to_string(),
            fingerprint: "fp-1".to_string(),
            evidence: Vec::new(),
        };

        let blocked =
            RuntimeProviderResponseResultStep::new().fold(RuntimeProviderResponseOutcome::Return {
                status: RunStatus::Blocked {
                    blocker: blocker.clone(),
                },
                error: None,
                terminal: None,
            });

        let RuntimeProviderResponseResult::Return(result) = blocked else {
            panic!("blocked outcome should return loop result");
        };
        assert_eq!(
            result.status,
            RunStatus::Blocked {
                blocker: blocker.clone()
            }
        );
        assert!(matches!(
            result.terminal,
            orca_core::budget::OperationTerminal::Blocked {
                blocker: ref terminal_blocker,
                ..
            } if terminal_blocker == &blocker
        ));
    }

    #[test]
    fn a_successful_request_anchors_the_next_measurement() {
        let mut conversation = Conversation::new();
        conversation.add_system("sys".to_string());
        conversation.add_user("hello".to_string());

        record_request_usage_anchor(
            &mut conversation,
            Some(orca_core::provider_types::Usage {
                input_tokens: 1_200,
                output_tokens: 30,
                cache_tokens: 0,
            }),
            1_000,
            2,
        );

        let anchor = conversation.valid_usage_anchor().expect("anchor");
        assert_eq!(
            (anchor.prompt_tokens, anchor.estimated_tokens),
            (1_200, 1_000)
        );

        // A response without usage leaves nothing to anchor on.
        record_request_usage_anchor(&mut conversation, None, 1_000, 2);
        assert!(conversation.valid_usage_anchor().is_none());
    }
}
