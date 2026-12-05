//! Event reduction for the TUI state machine.

use std::time::Instant;

use orca_core::approval_types::ApprovalMode;
use orca_core::conversation::ConversationTarget;
use orca_core::proposed_plan::{ProposedPlanSegment, ProposedPlanStreamParser};
use orca_runtime::runtime_host::RuntimeWake;
use orca_runtime::schedules::delivery::PresentedDelivery;

use crate::diagnostics::{DiagnosticContext, TuiDiagnostic};
use crate::display_text::truncate_to_display_width;
use crate::protocol::{
    PendingTuiInput, PendingWorkflowNotification, TaskTranscriptRequest, TaskTranscriptResult,
    TuiEvent, TuiMcpElicitationMode, UserAction,
};
use crate::script_run::{SCRIPT_TOOL, ScriptEnd, ScriptRun};
use crate::streaming_markdown::{StreamingMarkdownAction, StreamingMarkdownAssembler};
use crate::surface_projection::{
    SurfaceGoalProjectionEffect, SurfaceOperationProjectionApply, SurfaceOperationProjectionEffect,
    SurfaceOperationProjectionState, SurfaceProjectionState, SurfaceSessionProjectionApply,
    SurfaceSessionProjectionEffect, SurfaceSessionProjectionState,
};
use crate::transcript_state::ChatMessage;
use crate::types::{
    AppState, AppStatus, ApprovalDialog, ApprovalOption, PanelMode, PlanApprovalDialog, RecapState,
    SideConversationUiState, SideParentStatus, TaskTranscriptViewState,
};
use crate::user_input_dialog::UserInputDialog;

const GOAL_NOTICE_OBJECTIVE_WIDTH: usize = 80;

fn format_goal_notice(goal: &orca_core::goal_types::ThreadGoal) -> String {
    use orca_core::goal_types::{
        format_goal_elapsed_seconds, format_tokens_compact, goal_status_label,
    };

    let objective = goal
        .objective
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let mut parts = vec![
        format!("Goal {}", goal_status_label(goal.status)),
        truncate_to_display_width(&objective, GOAL_NOTICE_OBJECTIVE_WIDTH),
    ];
    if goal.time_used_seconds > 0 {
        parts.push(format_goal_elapsed_seconds(goal.time_used_seconds));
    }
    if let Some(token_budget) = goal.token_budget {
        parts.push(format!(
            "{}/{} tok",
            format_tokens_compact(goal.tokens_used),
            format_tokens_compact(token_budget)
        ));
    }
    parts.join(" · ")
}

/// What the conversation shows in place of a prompt when the thread started
/// a turn on its own because background agents finished.
pub(crate) const CHILD_RESULTS_WAKE_NOTE: &str =
    "Background agents finished; continuing with their results.";
pub(crate) const ALARM_WAKE_NOTE: &str = "Alarm due";
pub(crate) const ALARM_LIMIT_NOTIFICATION: &str = "Alarms are held after 20 wakes without you.";

pub(crate) fn runtime_wake_message(wake: RuntimeWake) -> ChatMessage {
    ChatMessage::System {
        text: match wake {
            RuntimeWake::ChildResults => CHILD_RESULTS_WAKE_NOTE,
            RuntimeWake::Alarm => ALARM_WAKE_NOTE,
        }
        .to_owned(),
        expanded: false,
    }
}

/// Puts `chunk` at `offset` of `text`, in place of what was there, or at
/// its end when no offset is given.
fn put_output(text: &mut String, offset: Option<usize>, chunk: &str) {
    if let Some(offset) = offset {
        let mut end = offset.min(text.len());
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        text.truncate(end);
    }
    text.push_str(chunk);
}

impl AppState {
    pub(crate) fn accept_surface_delivery(&mut self, event: TuiEvent) -> Option<TuiEvent> {
        let TuiEvent::SurfaceDelivery(delivery) = event else {
            return Some(event);
        };
        let (cursor, event, owner) = *delivery;
        if let Some(owner) = owner {
            let accepted = event.accepts_lifecycle(
                self.lifecycle_cursor.as_ref(),
                &owner,
                &cursor,
                matches!(
                    self.status,
                    AppStatus::WaitingApproval | AppStatus::WaitingUserInput
                ),
            );
            if matches!(event, TuiEvent::OperationUsageFinalized(_)) {
                return self
                    .lifecycle_cursor
                    .as_ref()
                    .is_some_and(|delivery| {
                        delivery.live
                            && delivery.owner == owner
                            && delivery.cursor.next_seq <= cursor.next_seq
                    })
                    .then_some(event);
            }
            if let TuiEvent::Diagnostic(diagnostic) = event {
                if accepted {
                    return Some(TuiEvent::Diagnostic(diagnostic));
                }
                let current_turn_seen = self.turn_diagnostic_seen;
                self.push_message(ChatMessage::Diagnostic(diagnostic));
                self.turn_diagnostic_seen = current_turn_seen;
                return None;
            }
            if let TuiEvent::Compacted {
                before_messages,
                after_messages,
                ref reason,
                ref strategy,
                collapsed_messages,
                ref status_text,
            } = event
            {
                if accepted {
                    return Some(event);
                }
                self.push_action_receipt(&format_compaction_notice(
                    reason,
                    strategy,
                    before_messages,
                    after_messages,
                    collapsed_messages,
                    status_text,
                ));
                return None;
            }
            if !accepted
                || matches!(event, TuiEvent::TerminalRecoveryNeeded(_))
                    && self.status == AppStatus::Idle
                    && self.lifecycle_cursor.as_ref().is_some_and(|previous| {
                        !previous.live && previous.owner == owner && previous.cursor == cursor
                    })
            {
                return None;
            }
            self.lifecycle_cursor =
                Some(event.lifecycle_delivery(owner, cursor, self.lifecycle_cursor.as_ref()));
            if matches!(event, TuiEvent::OperationReleased) {
                return None;
            }
        }
        Some(event)
    }

    fn clear_terminal_interactions(&mut self) {
        self.approval_dialog = None;
        self.interaction.pending_input = None;
        self.interaction.pending_mcp_elicitation_mode = None;
        self.interaction.pending_submission = None;
        self.user_input_dialog = None;
    }

    /// Adds output a tool wrote to its row: to a script's calls, or to any
    /// other tool's output.
    fn take_tool_output(&mut self, id: String, offset: Option<usize>, chunk: &str) {
        if self.suppress_background_main_session_output {
            return;
        }
        let script_row_status =
            self.transcript
                .messages
                .iter()
                .rev()
                .find_map(|message| match message {
                    ChatMessage::ToolCall {
                        id: existing_id,
                        name,
                        status,
                        ..
                    } if existing_id == &id && name == SCRIPT_TOOL => Some(status.as_str()),
                    _ => None,
                });
        if let Some(status) = script_row_status {
            // A row rebuilt from the conversation's record has no run of its
            // own and already shows what the record holds.
            if offset.is_some()
                && !matches!(status, "running" | "receiving")
                && !self.transcript.script_runs.contains_key(&id)
            {
                return;
            }
            let run = self
                .transcript
                .script_runs
                .entry(id.clone())
                .or_insert_with(ScriptRun::live);
            put_output(&mut run.calls, offset, chunk);
            self.refresh_script_row(&id);
            return;
        }
        if let Some(index) = self.transcript.messages.iter().rposition(|message| {
            matches!(message, ChatMessage::ToolCall { id: existing_id, .. } if existing_id == &id)
        }) {
            self.mutate_message(index, |message| {
                let ChatMessage::ToolCall { output, .. } = message else {
                    unreachable!();
                };
                put_output(output.get_or_insert_with(String::new), offset, chunk);
            });
        } else if offset == Some(0) {
            // Kept for the result that follows it and makes the row.
            self.transcript.recorded_output_without_row = Some((id, chunk.to_string()));
        }
    }

    /// Rewrites a `run_script` row from its run's parts.
    fn refresh_script_row(&mut self, id: &str) {
        let Some(run) = self.transcript.script_runs.get(id) else {
            return;
        };
        let body = run.body();
        let summary = run.summary().map(str::to_string);
        if let Some(index) = self.transcript.messages.iter().rposition(|message| {
            matches!(message, ChatMessage::ToolCall { id: existing_id, .. } if existing_id == id)
        }) {
            self.mutate_message(index, |message| {
                let ChatMessage::ToolCall { target, output, .. } = message else {
                    unreachable!();
                };
                *output = (!body.is_empty()).then_some(body);
                *target = summary;
            });
        }
    }

    pub fn update(&mut self, event: TuiEvent) {
        self.reconcile_message_tracking();
        match event {
            TuiEvent::ThreadsCatalogLoaded(completion) => {
                crate::console::catalog_loading::apply(self, *completion);
            }
            TuiEvent::SavedCatalogLoaded(completion) => {
                crate::surfaces::sessions::apply_catalog(self, *completion);
            }
            TuiEvent::ConversationPreviewLoaded {
                session_id,
                token,
                result,
            } => {
                crate::console::preview::apply_loaded(self, &session_id, token, result);
            }
            TuiEvent::ReviewLoaded { token, result } => {
                crate::console::review::apply_snapshot(self, token, result);
            }
            TuiEvent::ReviewDiffLoaded {
                token,
                path,
                result,
            } => {
                crate::console::review::apply_diff(self, token, &path, result);
            }
            TuiEvent::ReviewPrepared { token, result } => {
                crate::console::review::apply_preparation(self, token, result);
            }
            TuiEvent::ReviewWriteFinished { token, result } => {
                crate::console::review::apply_write(self, token, result);
            }
            TuiEvent::ToolImagesLoaded { call_id, result } => {
                if self.pending_tool_image_call_id.as_deref() != Some(call_id.as_str()) {
                    return;
                }
                self.pending_tool_image_call_id = None;
                match result {
                    Ok(images) => match images.into_iter().next() {
                        Some(image) => match crate::image_preview::open_tool_image(image) {
                            Ok(viewer) => self.image_viewer = Some(viewer),
                            Err(error) => self.push_message(ChatMessage::Error(error)),
                        },
                        None => self.push_message(ChatMessage::Error(
                            "That screenshot is no longer available.".to_string(),
                        )),
                    },
                    Err(error) => self.push_message(ChatMessage::Error(error)),
                }
            }
            event @ TuiEvent::SurfaceDelivery(_) => {
                if let Some(event) = self.accept_surface_delivery(event) {
                    self.update(event);
                }
            }
            TuiEvent::TerminalRecoveryNeeded(message) => {
                self.clear_command_surface();
                self.clear_terminal_interactions();
                self.update(TuiEvent::Error(message));
                self.set_status(AppStatus::Idle);
            }
            TuiEvent::Attached(_) => {
                eprintln!("orca: ignored an attached TUI event that bypassed attachment fencing");
            }
            TuiEvent::SessionAttachmentActivated
            | TuiEvent::SurfaceRequestSettled(_)
            | TuiEvent::OperationReleased => {}
            TuiEvent::SideConversationChanged {
                active,
                available,
                parent_thread_id,
                parent_title,
                parent_status,
            } => {
                if active != self.side_conversation_visible {
                    crate::console::review::conversation_changed(self);
                    crate::console::overview::close_shell_output(self);
                    self.invalidate_recap();
                }
                if available {
                    self.side_conversation = Some(SideConversationUiState {
                        parent_thread_id,
                        parent_title,
                        parent_status,
                    });
                } else {
                    self.side_conversation = None;
                }
                if active {
                    self.surface_metrics.discard_turn();
                    self.alarms = None;
                    self.schedules = None;
                    self.refresh_agent_display_tasks();
                }
                self.side_conversation_visible = active;
            }
            TuiEvent::SideParentStatusChanged(status) => {
                if let Some(side) = self.side_conversation.as_mut() {
                    side.parent_status = status;
                }
                if self.conversation_target.task_id().is_some() {
                    self.main_behind_child = Some(status);
                }
            }
            TuiEvent::ChildFocusChanged { task_id } => {
                if task_id.is_none() {
                    self.main_behind_child = None;
                    // The parent projection can already be on screen when this
                    // arrives. Keep any panel the user opened in that frame.
                    if self.conversation_target.task_id().is_none() {
                        return;
                    }
                }
                self.pending_tool_image_call_id = None;
                self.invalidate_recap();
                // Only snapshot the current workflow task list when transitioning
                // from Main into a child. For sibling switches (Child -> Child)
                // reuse the existing background_workflow_tasks so the parent dock
                // state is never overwritten with a previous child's projection.
                if task_id.is_some() && self.conversation_target.task_id().is_none() {
                    self.background_workflow_tasks = self.workflow_panel.task_list();
                    self.main_session_behind_child
                        .clone_from(&self.surface_session);
                }
                self.focused_workflow_tasks.clear();
                self.agent_dock_selected_task_id.clone_from(&task_id);
                self.set_conversation_target(match task_id {
                    Some(task_id) => ConversationTarget::subagent(task_id),
                    None => ConversationTarget::Main,
                });
                if self.selected_agent_dock_task().is_none() {
                    self.agent_dock_selected_task_id = None;
                }
                self.task_transcript = None;
                self.panel_mode = PanelMode::Conversation;
                self.scroll_to_bottom();
            }
            TuiEvent::SurfaceProjectionSynced(projection) => {
                if self.apply_surface_projection_state(*projection) {
                    self.announce_visible_agent_lines();
                }
            }
            TuiEvent::NewSessionStarted => {
                self.clear_command_surface();
                self.mention_bindings.clear();
                self.atomic_skill_tokens.clear();
                self.pending_pastes.clear();
                self.composer_images.reset_for_new_session();
                self.returned_queue_entries.clear();
                self.returned_queue_notices.clear();
                self.main_behind_child = None;
                self.pending_tool_image_call_id = None;
                self.invalidate_recap();
                self.task_transcript = None;
                self.agent_dock_selected_task_id = None;
                self.command_ends.clear();
                self.set_conversation_target(ConversationTarget::Main);
                self.turn_diagnostic_seen = false;
                self.announced_subagent_batches.clear();
                self.announced_subagent_terminals.clear();
                self.push_action_receipt("Started a new conversation.");
                crate::console::catalog_loading::refresh(self);
            }
            TuiEvent::SessionProjectionReset(projection) => {
                let seed = projection.foreground_operation_id.clone().map(|owner| {
                    crate::protocol::LifecycleDelivery {
                        owner,
                        cursor: projection.cursor.clone(),
                        delivered: None,
                        live: true,
                    }
                });
                self.reset_main_projection(*projection, seed, true);
                crate::console::catalog_loading::refresh(self);
            }
            TuiEvent::ReturnedMainProjection(projection, seed) => {
                self.reset_main_projection(*projection, seed, false);
            }
            TuiEvent::ChildProjectionReset {
                task_id,
                main_status,
                projection,
                input_context,
            } => {
                if !SurfaceSessionProjectionState::accepts_reset(&projection)
                    || !SurfaceOperationProjectionState::accepts_reset(&projection)
                {
                    return;
                }
                // A gap rebuild keeps the attachment and its queue revision
                // fence, including an edit that still awaits its receipt.
                let (context, queue) = if input_context.is_none()
                    && self.conversation_target().task_id() == Some(&task_id)
                {
                    (
                        self.child_input.take(),
                        std::mem::take(&mut self.child_queue),
                    )
                } else {
                    (input_context, Default::default())
                };
                self.reset_child_view(task_id, main_status, false);
                self.child_input = context;
                self.child_queue = queue;
                self.apply_surface_projection_state(*projection);
            }
            TuiEvent::FinishedChildProjection {
                task_id,
                main_status,
                projection,
                closed_queue,
            } => {
                self.reset_child_view(task_id, Some(main_status), true);
                if let Some(snapshot) = closed_queue {
                    self.child_queue.replace_runtime_projection(snapshot, None);
                }
                if let Some(projection) = projection {
                    self.apply_surface_projection_state(*projection);
                } else {
                    self.update_workflow_panel(self.background_workflow_tasks.clone());
                }
            }
            TuiEvent::SavedSessionsUpdated {
                sessions,
                next_offset,
                backfill_complete,
                notice,
            } => {
                crate::surfaces::sessions::refresh(
                    self,
                    sessions,
                    next_offset,
                    backfill_complete,
                    notice,
                );
                crate::console::catalog_loading::refresh(self);
            }
            TuiEvent::SavedSessionActionFailed(message) => {
                crate::surfaces::sessions::report(self, message);
            }
            TuiEvent::AcpTranscriptSynced { messages } => {
                self.replace_messages(messages);
                self.transcript.finalized_count = self.transcript.messages.len();
            }
            TuiEvent::AcpMetricsUpdated(metrics) => {
                self.surface_metrics.apply_acp_metrics(metrics);
            }
            TuiEvent::HistoryLoaded {
                agent_lines,
                messages,
                plan,
                label,
            } => {
                self.clear_command_surface();
                self.announced_subagent_batches = agent_lines.batches;
                self.announced_subagent_terminals = agent_lines.terminals;
                self.replace_messages(messages);
                self.settle_restored_command_rows();
                if let Some(plan) = plan {
                    self.restore_plan(Some(plan));
                }
                self.push_message(ChatMessage::System {
                    text: label,
                    expanded: false,
                });
                self.transcript.finalized_count = self.transcript.messages.len();
                self.set_status(AppStatus::Idle);
            }
            TuiEvent::ConversationReprojected {
                agent_lines,
                messages,
                plan,
            } => {
                self.announced_subagent_batches = agent_lines.batches;
                self.announced_subagent_terminals = agent_lines.terminals;
                self.replace_messages(messages);
                for text in self.returned_queue_notices.clone() {
                    self.push_message(ChatMessage::System {
                        text,
                        expanded: false,
                    });
                }
                self.settle_restored_command_rows();
                self.restore_plan(plan);
                self.transcript.finalized_count = self.transcript.messages.len();
            }
            TuiEvent::TurnStarted { started_at_ms, .. } => {
                self.begin_main_turn_usage(started_at_ms);
                self.invalidate_recap();
                self.suppress_background_main_session_output = false;
                self.enter_running_at(started_at_ms);
            }
            TuiEvent::RuntimeTurnRestored(turn_id) => {
                self.runtime_turn_id = Some(turn_id.to_string());
            }
            TuiEvent::RuntimeTurnStarted { turn_id, wake } => {
                self.begin_main_turn_usage(None);
                self.invalidate_recap();
                self.suppress_background_main_session_output = false;
                self.enter_running();
                if self.runtime_turn_id.as_deref() != Some(turn_id.as_str()) {
                    // Nobody typed this turn here: it answers the next queued
                    // message or wakes on its own. Mark the start of the turn.
                    self.finish_assistant_stream();
                    match self.queued_message_for_turn(&turn_id) {
                        Some((text, images)) => self.push_user_message_with_images(text, &images),
                        None => {
                            let row =
                                runtime_wake_message(wake.unwrap_or(RuntimeWake::ChildResults));
                            if !row.is_alarm_wake_note()
                                || !self
                                    .transcript
                                    .messages
                                    .last()
                                    .is_some_and(ChatMessage::is_alarm_delivery)
                            {
                                self.push_message(row);
                            }
                        }
                    }
                    self.scroll_to_bottom();
                    self.runtime_turn_id = Some(turn_id);
                }
            }
            TuiEvent::QueuedSubmissionStarted { id } => {
                let _ = id;
                self.enter_running();
            }
            TuiEvent::PromptQueueUpdated(snapshot) => {
                // Queue watches and command replies are separate delivery
                // domains. Neither may roll the queue back, or reactivate a
                // turn whose ordered RuntimeTurnStarted/SessionCompleted
                // events we have already consumed.
                if snapshot.revision < self.runtime_queue_revision() {
                    return;
                }
                if snapshot.running_item().is_some_and(|item| {
                    self.runtime_turn_id.as_deref()
                        != Some(item.client_user_message_id.turn_id().as_str())
                }) {
                    self.enter_running();
                }
                self.replace_runtime_queue_projection(snapshot);
            }
            TuiEvent::Delivery(delivery) => {
                if self.conversation_target == ConversationTarget::Main
                    && !self.delivery_already_visible(&delivery.id)
                {
                    if self.transcript.assistant_reply_open {
                        self.transcript.pending_deliveries.push(delivery);
                    } else {
                        self.flush_proposed_plan_parser();
                        self.finish_assistant_stream();
                        self.append_delivery_row(delivery);
                    }
                    self.scroll_to_bottom();
                }
            }
            TuiEvent::AlarmsUpdated(view) => {
                let previous = self.alarms.take();
                self.alarms = if self.tracks_main_turn_usage() {
                    view
                } else {
                    None
                };
                crate::surfaces::schedule::update_selection(self, Some(previous.as_ref()), None);
            }
            TuiEvent::SchedulesUpdated(view) => {
                let previous = self.schedules.take();
                self.schedules = if self.tracks_main_turn_usage() {
                    view
                } else {
                    None
                };
                self.refresh_agent_display_tasks();
                crate::surfaces::schedule::update_selection(self, None, Some(previous.as_ref()));
            }
            TuiEvent::AlarmLimitReached => {}
            TuiEvent::ChildQueueUpdated {
                thread_id,
                attachment,
                snapshot,
                edit,
            } => {
                if self.active_session_attachment == Some(attachment)
                    && self
                        .child_input
                        .as_ref()
                        .is_some_and(|context| context.thread_id == thread_id)
                    && let Some(message) = self.child_queue.apply_child_update(snapshot, edit)
                {
                    self.push_message(ChatMessage::Diagnostic(TuiDiagnostic::from_message(
                        DiagnosticContext::Input,
                        message,
                    )));
                }
            }
            TuiEvent::CommittedChildUserMessage(message) => {
                self.finish_assistant_stream();
                self.push_message(message);
                self.scroll_to_bottom();
            }
            TuiEvent::PromptSteered { prompt } => {
                // The reply streamed so far stays above the follow-up; what the
                // model writes after reading it lands below.
                self.finish_assistant_stream();
                self.push_message(ChatMessage::User(prompt));
                self.scroll_to_bottom();
            }
            TuiEvent::PromptQueueControlUpdated {
                deleted_id,
                snapshot,
            } => {
                if snapshot.revision >= self.runtime_queue_revision()
                    && snapshot.running_item().is_some_and(|item| {
                        self.runtime_turn_id.as_deref()
                            != Some(item.client_user_message_id.turn_id().as_str())
                    })
                {
                    self.enter_running();
                }
                self.replace_runtime_queue_control_projection(snapshot, deleted_id.as_ref());
            }
            TuiEvent::BackgroundTaskOutputAttached { .. } => {
                self.suppress_background_main_session_output = false;
                self.panel_mode = PanelMode::Conversation;
            }
            TuiEvent::TaskTranscriptResult { request, result } => {
                let Some(current) = self.task_transcript.as_mut() else {
                    return;
                };
                if current.request != request {
                    return;
                }
                // A running agent's own progress moves its task revision, so a
                // read can lose that race. Ask again at the revision the runtime
                // reported and keep showing what is on screen meanwhile.
                if let TaskTranscriptResult::Stale(error) = &result
                    && let Some(current_revision) = error.current_revision
                    && current_revision > request.expected_revision
                {
                    let retry = TaskTranscriptRequest {
                        task_id: request.task_id,
                        expected_revision: current_revision,
                    };
                    current.request = retry.clone();
                    let _ = self.event_tx.send(UserAction::ReadTaskTranscript(retry));
                    return;
                }
                // A refresh of the transcript being read keeps its place.
                let scroll = if current.result.is_some() {
                    current.scroll
                } else {
                    0
                };
                self.task_transcript = Some(TaskTranscriptViewState {
                    request,
                    result: Some(result),
                    scroll,
                });
            }
            TuiEvent::ReasoningDelta(text) => {
                if self.suppress_background_main_session_output {
                    return;
                }
                self.finish_assistant_markdown();
                self.transcript.assistant_reply_open |= !text.is_empty();
                let last = self.transcript.messages.len().saturating_sub(1);
                if last >= self.transcript.call_start
                    && matches!(
                        self.transcript.messages.last(),
                        Some(ChatMessage::Reasoning { .. })
                    )
                {
                    self.mutate_message(last, |message| {
                        let ChatMessage::Reasoning { text: existing, .. } = message else {
                            unreachable!();
                        };
                        existing.push_str(&text);
                    });
                } else {
                    self.push_message(ChatMessage::Reasoning {
                        text,
                        expanded: false,
                    });
                }
            }
            TuiEvent::MessageDelta(text) => {
                if self.suppress_background_main_session_output {
                    return;
                }
                self.handle_message_delta(&text);
            }
            TuiEvent::OpenMessageRestored(text) => {
                self.transcript.assistant_stream.restore_open_reply();
                self.transcript.assistant_reply_open = true;
                self.handle_message_delta(&text);
            }
            TuiEvent::ProposedPlanDelta(text) => {
                if self.suppress_background_main_session_output {
                    return;
                }
                self.push_proposed_plan_segment(ProposedPlanSegment::Plan(text));
            }
            TuiEvent::AssistantAttemptDiscarded => {
                if self.suppress_background_main_session_output {
                    return;
                }
                self.discard_current_assistant_attempt();
            }
            TuiEvent::ProviderRetry(retry) => self.provider_retry = retry,
            TuiEvent::WorkflowProviderRetry {
                operation_id,
                retry,
            } => {
                if let Some(retry) = retry {
                    self.workflow_provider_retries.insert(operation_id, retry);
                } else {
                    self.workflow_provider_retries.remove(&operation_id);
                }
            }
            TuiEvent::AssistantResponseCompleted(message, reasoning) => {
                if self.suppress_background_main_session_output {
                    return;
                }
                self.reconcile_assistant_response(message.as_deref(), reasoning.as_deref());
            }
            TuiEvent::AssistantStreamClosed => {
                if !self.suppress_background_main_session_output {
                    if !self.transcript.pending_deliveries.is_empty() {
                        self.flush_proposed_plan_parser();
                        self.finish_assistant_stream();
                    }
                    self.transcript.assistant_reply_open = false;
                }
            }
            TuiEvent::AssistantReplyKept(reason) => {
                if self.suppress_background_main_session_output {
                    return;
                }
                self.take_trailing_receiving_tool_calls();
                self.flush_proposed_plan_parser();
                self.finish_assistant_markdown();
                self.push_message(ChatMessage::AssistantCutShort(reason));
                self.flush_pending_deliveries();
                self.transcript.call_start = self.transcript.messages.len();
            }
            TuiEvent::ToolRequested { id, name, target } => {
                if self.suppress_background_main_session_output {
                    return;
                }
                // A tool call ends the model call that made it; what streams
                // next comes from the following call.
                if is_panel_owned_tool_progress_name(&name) {
                    self.transcript.call_start = self.transcript.messages.len();
                    return;
                }
                // A request starts its run: a call id used again must not
                // show the earlier run's calls and result. The script and
                // the calls follow the request.
                if name == SCRIPT_TOOL {
                    self.transcript.script_runs.remove(&id);
                }
                if let Some(index) = self.receiving_tool_call_message_index(&id) {
                    self.mutate_message(index, |message| {
                        let ChatMessage::ToolCall {
                            name: existing_name,
                            target: existing_target,
                            status,
                            ..
                        } = message
                        else {
                            unreachable!();
                        };
                        *existing_name = name;
                        *existing_target = target;
                        *status = "running".to_string();
                    });
                    return;
                }
                self.finish_assistant_stream();
                self.push_message(ChatMessage::ToolCall {
                    id,
                    name,
                    target,
                    status: "running".to_string(),
                    output: None,
                    diff: None,
                    kind: None,
                    expanded: false,
                });
            }
            TuiEvent::ToolScript { id, script } => {
                if self.suppress_background_main_session_output {
                    return;
                }
                self.transcript
                    .script_runs
                    .entry(id.clone())
                    .or_insert_with(ScriptRun::live)
                    .source = Some(script);
                self.refresh_script_row(&id);
            }
            TuiEvent::ToolCallProgress {
                id,
                name,
                arguments_bytes,
            } => {
                if self.suppress_background_main_session_output {
                    return;
                }
                if name
                    .as_deref()
                    .is_some_and(is_panel_owned_tool_progress_name)
                {
                    return;
                }
                let progress_output = Some(format!(
                    "receiving arguments... {}",
                    format_argument_bytes(arguments_bytes)
                ));
                if let Some(index) = self.receiving_tool_call_message_index(&id) {
                    self.mutate_message(index, |message| {
                        let ChatMessage::ToolCall {
                            name: existing_name,
                            status,
                            output,
                            ..
                        } = message
                        else {
                            unreachable!();
                        };
                        if let Some(name) = name {
                            *existing_name = name;
                        }
                        *status = "receiving".to_string();
                        *output = progress_output;
                    });
                } else {
                    self.finish_assistant_markdown();
                    self.push_message(ChatMessage::ToolCall {
                        id,
                        name: name.unwrap_or_else(|| "tool".to_string()),
                        target: None,
                        status: "receiving".to_string(),
                        output: progress_output,
                        diff: None,
                        kind: None,
                        expanded: false,
                    });
                }
            }
            TuiEvent::ToolOutputDelta { id, chunk } => self.take_tool_output(id, None, &chunk),
            TuiEvent::ToolOutputAt { id, offset, chunk } => {
                self.take_tool_output(id, Some(offset), &chunk)
            }
            TuiEvent::ToolCompleted {
                id,
                name,
                status,
                output,
                diff,
                kind,
            } => {
                if self.suppress_background_main_session_output {
                    // Nothing of a backgrounded session is shown, but how its
                    // commands ended is still learned: a reattach settles the
                    // rows of the conversation from it.
                    self.learn_command_ends_from_result(&name, &output);
                    return;
                }
                if name == "update_plan" {
                    // update_plan renders through the pinned plan panel, not
                    // the scrollback; a failed call means that panel is now
                    // showing outdated statuses.
                    if status != "completed" {
                        self.mark_plan_update_failed();
                    }
                    return;
                }
                if is_panel_owned_tool_progress_name(&name) {
                    // Not shown, but a read of a command's output, or a wait on it,
                    // can say how a command that outlived its call ended.
                    self.learn_command_ends_from_result(&name, &output);
                    return;
                }
                let message_index = if let Some(index) =
                    self.transcript.messages.iter().rposition(|message| {
                        matches!(
                            message,
                            ChatMessage::ToolCall {
                                id: existing_id,
                                status,
                                ..
                            } if existing_id == &id
                                && matches!(status.as_str(), "running" | "receiving")
                        )
                    }) {
                    self.mutate_message(index, |message| {
                        let ChatMessage::ToolCall {
                            id: existing_id,
                            name: existing_name,
                            status: existing_status,
                            output: existing_output,
                            diff: existing_diff,
                            kind: existing_kind,
                            ..
                        } = message
                        else {
                            unreachable!();
                        };
                        *existing_id = id.clone();
                        *existing_name = name.clone();
                        *existing_status = status.clone();
                        *existing_output = if output.is_empty() {
                            None
                        } else {
                            Some(output.clone())
                        };
                        *existing_diff = diff.clone();
                        *existing_kind = kind.clone();
                    });
                    index
                } else {
                    self.finish_assistant_stream();
                    let index = self.transcript.messages.len();
                    self.push_message(ChatMessage::ToolCall {
                        id: id.clone(),
                        name: name.clone(),
                        target: None,
                        status: status.clone(),
                        output: if output.is_empty() {
                            None
                        } else {
                            Some(output.clone())
                        },
                        diff: diff.clone(),
                        kind: kind.clone(),
                        expanded: false,
                    });
                    index
                };
                let recorded = self
                    .transcript
                    .recorded_output_without_row
                    .take_if(|(recorded_id, _)| recorded_id == &id);
                if name == SCRIPT_TOOL {
                    let run = self
                        .transcript
                        .script_runs
                        .entry(id.clone())
                        .or_insert_with(ScriptRun::live);
                    if let Some((_, calls)) = recorded {
                        run.calls = calls;
                    }
                    run.end = Some(ScriptEnd::from_status(&status, output.clone()));
                    self.refresh_script_row(&id);
                }
                self.learn_command_ends_from_result(&name, &output);
                self.show_known_command_end(message_index);
                if status == "completed" {
                    self.submit_edit_highlight_for_message(message_index);
                }
            }
            TuiEvent::PlanUpdated { explanation, plan } => {
                if self.suppress_background_main_session_output {
                    return;
                }
                // The live plan is shown in the bottom panel during the turn. It is archived
                // inline (and the panel cleared) when the turn completes, so we avoid pushing a
                // message on every update to keep the scrollback clean.
                self.apply_plan_update(explanation, plan);
            }
            TuiEvent::WorkflowTasksUpdated(tasks) => {
                if !self.suppress_background_main_session_output {
                    self.apply_workflow_tasks_update(tasks);
                }
            }
            TuiEvent::BackgroundTasksUpdated(tasks) => {
                self.apply_background_tasks_update(tasks);
            }
            TuiEvent::TaskStatusUpdated(task) => {
                if self.suppress_background_main_session_output {
                    return;
                }
                let mut tasks = self.workflow_panel.task_list();
                if let Some(existing) = tasks.iter_mut().find(|existing| existing.id == task.id) {
                    *existing = task;
                } else {
                    tasks.push(task);
                }
                self.apply_workflow_tasks_update(tasks);
            }
            TuiEvent::WorkflowNotification {
                id,
                prompt,
                status,
                summary,
            } => {
                if self
                    .push_pending_workflow_notification(PendingWorkflowNotification { id, prompt })
                {
                    self.finish_assistant_stream();
                    self.push_message(ChatMessage::System {
                        text: format!("Workflow {status}. {summary}"),
                        expanded: false,
                    });
                }
            }
            TuiEvent::ApprovalNeeded {
                key,
                tool,
                target,
                preview,
            } => {
                self.clear_command_surface();
                self.user_input_dialog = None;
                self.slash_menu = None;
                self.mention.clear_projection();
                self.interaction.pending_submission = None;
                self.close_transcript_search();
                self.set_status(AppStatus::WaitingApproval);
                let options = if ApprovalDialog::is_schedule_preview(&tool, preview.as_deref()) {
                    vec![ApprovalOption::Once, ApprovalOption::Deny]
                } else {
                    ApprovalDialog::options_for(&tool, target.as_deref())
                };
                self.approval_dialog = Some(ApprovalDialog {
                    id: key.request_id.clone(),
                    interaction: Some(key),
                    tool,
                    target,
                    permission_kind: None,
                    background_task_id: None,
                    selected: 0,
                    options,
                    diff: preview,
                    diff_scroll: 0,
                });
            }
            TuiEvent::PermissionApprovalNeeded {
                key,
                tool,
                target,
                preview,
                permission_kind,
            } => {
                self.clear_command_surface();
                self.user_input_dialog = None;
                self.slash_menu = None;
                self.mention.clear_projection();
                self.interaction.pending_submission = None;
                self.close_transcript_search();
                self.set_status(AppStatus::WaitingApproval);
                let options = ApprovalDialog::options_for(&tool, target.as_deref());
                self.approval_dialog = Some(ApprovalDialog {
                    id: key.request_id.clone(),
                    interaction: Some(key),
                    tool,
                    target,
                    permission_kind: Some(permission_kind),
                    background_task_id: None,
                    selected: 0,
                    options,
                    diff: preview,
                    diff_scroll: 0,
                });
            }
            TuiEvent::UserInputRequested { key, questionnaire } => {
                self.clear_command_surface();
                self.set_status(AppStatus::WaitingUserInput);
                self.interaction.pending_input = Some(PendingTuiInput::UserInput(key));
                self.interaction.pending_mcp_elicitation_mode = None;
                self.interaction.pending_submission = None;
                self.finish_assistant_stream();
                self.slash_menu = None;
                self.mention.clear_projection();
                let question_count = questionnaire.questions.len();
                let transcript_message = if question_count == 1 {
                    questionnaire.questions[0].question.clone()
                } else {
                    format!("Waiting on answers for {question_count} questions.")
                };
                self.user_input_dialog = (question_count > 1
                    || questionnaire
                        .questions
                        .iter()
                        .any(|question| !question.options.is_empty()))
                .then(|| UserInputDialog::new(questionnaire));
                self.push_message(ChatMessage::System {
                    text: transcript_message,
                    expanded: false,
                });
            }
            TuiEvent::McpElicitationRequested {
                key,
                server_name,
                mode,
                message,
                url,
                requested_schema_json,
            } => {
                self.clear_command_surface();
                self.user_input_dialog = None;
                self.set_status(AppStatus::WaitingUserInput);
                self.interaction.pending_input = Some(PendingTuiInput::McpElicitation(key));
                self.interaction.pending_mcp_elicitation_mode = Some(mode.clone());
                self.interaction.pending_submission = None;
                self.finish_assistant_stream();
                let (lines, expanded) = match mode {
                    TuiMcpElicitationMode::Form => {
                        let mut lines =
                            vec![format!("MCP {server_name} requests input: {message}")];
                        if let Some(schema) = requested_schema_json {
                            lines.push(format!("Schema: {schema}"));
                        }
                        (lines, false)
                    }
                    // The link is what the user acts on: the notice shows in
                    // full, where collapsed it hid the link.
                    TuiMcpElicitationMode::Url => {
                        let mut lines = vec![format!(
                            "MCP {server_name} asks you to open a link: {message}"
                        )];
                        lines.extend(url);
                        lines.push("Press Enter when you are done.".to_string());
                        (lines, true)
                    }
                };
                self.push_message(ChatMessage::System {
                    text: lines.join("\n"),
                    expanded,
                });
            }
            TuiEvent::SubmissionRejected {
                reset_turn,
                routing_refusal,
                token,
                queued_id,
                prompt,
                images,
                message,
                ..
            } => {
                let rejected_row = reset_turn.then(|| {
                    let last_user = self.transcript.messages.iter()
                        .rposition(|row| matches!(row, ChatMessage::User(_)))?;
                    let matches = if let Some(token) = token {
                        self.waits_for_turn_of(Some(token))
                            && self.transcript.message_revisions.get(last_user)
                                .is_some_and(|&revision| self.optimistic_submit == Some((token, revision)))
                    } else {
                        self.awaited_turn.is_none() && queued_id.is_none()
                            && matches!(&self.transcript.messages[last_user], ChatMessage::User(text)
                                if text == &crate::composer_images::ComposerImageState::visible_text_with_attachments(&prompt, &images))
                    };
                    matches.then_some(last_user)
                }).flatten();
                if let Some(row) = rejected_row {
                    self.optimistic_submit = None;
                    self.truncate_messages(row);
                    self.clear_receiving_tool_progress();
                    self.set_status(AppStatus::Idle);
                }
                if routing_refusal {
                    self.push_message(ChatMessage::System {
                        text: message,
                        expanded: false,
                    });
                } else {
                    self.push_message(ChatMessage::Diagnostic(TuiDiagnostic::from_message(
                        DiagnosticContext::Input,
                        message,
                    )));
                }
            }
            // The renderer owns the composer and consumes this delivery.
            TuiEvent::QueuedMessagesReturned { .. } => {}
            TuiEvent::CommandAccepted(action) => {
                if self
                    .pending_console_command
                    .is_some_and(|(pending, _)| pending == action)
                {
                    self.pending_console_command = None;
                }
            }
            TuiEvent::CommandRefused { text, action } => {
                if let Some((pending, previous)) = self.pending_console_command
                    && action == Some(pending)
                {
                    self.set_status(previous);
                }
                if let Some(console) = self.console.as_mut() {
                    console.threads.notice = Some(text.clone());
                }
                self.push_message(ChatMessage::System {
                    text,
                    expanded: false,
                });
            }
            TuiEvent::ScheduleCommandDone(message) => {
                if let Some(surface) = self
                    .command_surface
                    .as_mut()
                    .filter(|surface| surface.kind == crate::command_surface::SurfaceKind::Schedule)
                {
                    surface.notice = Some(message);
                }
            }
            TuiEvent::AlarmControlRejected(message)
            | TuiEvent::ScheduleCommandRejected(message) => {
                if let Some(surface) = self
                    .command_surface
                    .as_mut()
                    .filter(|surface| surface.kind == crate::command_surface::SurfaceKind::Schedule)
                {
                    surface.notice = Some(message.clone());
                }
                self.push_message(ChatMessage::Diagnostic(TuiDiagnostic::from_message(
                    DiagnosticContext::Operation,
                    message,
                )));
            }
            TuiEvent::OperationRejected(message)
            | TuiEvent::SideConversationToggleRejected {
                message,
                ends_operation: true,
            } => {
                self.surface_metrics.discard_turn();
                self.cancel_latest_queued_edit();
                self.user_input_dialog = None;
                self.reset_assistant_stream();
                self.flush_pending_deliveries();
                self.clear_receiving_tool_progress();
                self.push_message(ChatMessage::Diagnostic(TuiDiagnostic::from_message(
                    DiagnosticContext::Operation,
                    message,
                )));
                self.set_status(AppStatus::Idle);
            }
            TuiEvent::RefusedElsewhere {
                prompt, message, ..
            } => {
                // A queue edit that was refused is not in flight any more;
                // the conversation in view goes on as it was.
                if prompt.is_none() {
                    self.cancel_latest_queued_edit();
                }
                if prompt.is_some() {
                    self.push_message(ChatMessage::System {
                        text: message,
                        expanded: false,
                    });
                } else {
                    self.push_message(ChatMessage::Diagnostic(TuiDiagnostic::from_message(
                        DiagnosticContext::Input,
                        message,
                    )));
                }
            }
            TuiEvent::Diagnostic(diagnostic) => {
                self.finish_assistant_stream();
                self.clear_receiving_tool_progress();
                // The runtime ends a turn whose approval was denied the same
                // way as one nobody could approve; after the user's own "no"
                // that is their answer, not an error. The notice explains the
                // end, so the turn's failed status after it adds nothing.
                if self.denied_approval_stops_turn
                    && diagnostic.code() == "permission.approval_unavailable"
                {
                    self.denied_approval_stops_turn = false;
                    self.turn_diagnostic_seen = true;
                    self.push_message(ChatMessage::System {
                        text: crate::approval_actions::DENIED_APPROVAL_NOTICE.to_string(),
                        expanded: false,
                    });
                    return;
                }
                self.push_message(ChatMessage::Diagnostic(diagnostic));
            }
            // The renderer exits on it before it gets here.
            TuiEvent::BackendExited(reason) => {
                self.exit_message = Some(reason);
            }
            // The renderer quits on it before it gets here.
            TuiEvent::TerminationSignal { signal } => {
                if signal == orca_runtime::termination_signals::TerminationSignal::Hangup {
                    self.terminal_lost = true;
                }
            }
            TuiEvent::Error(msg)
            | TuiEvent::SideConversationToggleRejected {
                message: msg,
                ends_operation: false,
            } => {
                self.finish_assistant_stream();
                self.clear_receiving_tool_progress();
                self.push_message(ChatMessage::Diagnostic(TuiDiagnostic::from_message(
                    DiagnosticContext::Runtime,
                    msg,
                )));
            }
            TuiEvent::StartupWarning(msg) => {
                self.finish_assistant_stream();
                if self.announced_startup_warnings.insert(msg.clone()) {
                    self.push_message(ChatMessage::System {
                        text: msg,
                        expanded: false,
                    });
                }
            }
            TuiEvent::Notice(msg) => {
                self.finish_assistant_stream();
                self.push_message(ChatMessage::System {
                    text: msg,
                    expanded: false,
                });
            }
            TuiEvent::TurnKeptInForeground(msg) => {
                self.finish_assistant_stream();
                self.push_message(ChatMessage::System {
                    text: msg,
                    expanded: false,
                });
                // The background key showed the turn idle before the runtime
                // answered; it is still running here. Only the status comes
                // back: what else the key started stays started. A refusal
                // that comes later, when an agent reports or main streams
                // again after a request made while main ran a tool, lands on
                // the view on screen then, which may no longer be the one
                // the key was pressed in. Stage 2's work on returning to
                // main is to revisit this.
                if self.status == AppStatus::Idle {
                    self.enter_running();
                }
            }
            TuiEvent::McpActionFinished { server } => {
                self.mcp_actions_in_flight.remove(&server);
            }
            TuiEvent::McpPromptExpanded {
                server,
                prompt,
                attachment,
                token,
                message,
            } => self.submit_mcp_prompt_expansion(&server, &prompt, attachment, token, message),
            // Once a thread's catalog is in view the servers are its: a
            // prestart catalog sent before it took them is out of date.
            TuiEvent::McpCatalogPrestart(catalog) => {
                if self.mcp_servers_before_start() {
                    self.mcp_catalog = catalog;
                }
            }
            TuiEvent::MainMcpCatalogWhileVisiting(catalog) => {
                if self.conversation_target().task_id().is_some() {
                    self.mcp_catalog = catalog;
                    self.surface_mcp_catalog_applied = true;
                }
            }
            TuiEvent::McpLoginUrl { server, url } => {
                if let Some(crate::types::McpActionInFlight::LoggingIn {
                    authorization_url, ..
                }) = self.mcp_actions_in_flight.get_mut(&server)
                {
                    *authorization_url = Some(url);
                }
            }
            TuiEvent::BackgroundApprovalNeeded { call_id, tool } => {
                // Already continued under the session's policy, and said so:
                // announcing it as waiting now would contradict that.
                if call_id
                    .as_ref()
                    .is_some_and(|id| self.continued_background_approvals.contains(id))
                {
                    return;
                }
                let text = match tool {
                    Some(tool) => {
                        format!(
                            "Background session needs approval for {tool} before it can continue."
                        )
                    }
                    None => "Background session needs approval before it can continue.".to_string(),
                };
                self.finish_assistant_stream();
                self.push_message(ChatMessage::System {
                    text,
                    expanded: false,
                });
            }
            TuiEvent::RecapPending {
                request_id,
                attachment,
                source,
                trigger,
            } => {
                self.begin_recap(request_id, attachment, source, trigger);
            }
            TuiEvent::RecapReady {
                request_id,
                attachment,
                source,
                text,
                usage,
            } => {
                let matching_trigger = match &self.recap {
                    RecapState::Pending {
                        request_id: expected_id,
                        attachment: expected_attachment,
                        source: expected_source,
                        trigger,
                    } if *expected_id == request_id
                        && *expected_attachment == attachment
                        && *expected_source == source
                        && self.active_session_attachment == Some(attachment) =>
                    {
                        Some(*trigger)
                    }
                    _ => None,
                };
                if let Some(trigger) = matching_trigger {
                    self.recap = RecapState::Ready {
                        attachment,
                        source,
                        text,
                        usage,
                        transcript_index: None,
                    };
                    if trigger == orca_runtime::recap::RecapTrigger::Manual {
                        self.show_recap_in_transcript();
                    }
                }
            }
            TuiEvent::RecapFailed {
                request_id,
                attachment,
                source,
                message,
            } => {
                let matching_trigger = match &self.recap {
                    RecapState::Pending {
                        request_id: expected_id,
                        attachment: expected_attachment,
                        source: expected_source,
                        trigger,
                    } if *expected_id == request_id
                        && *expected_attachment == attachment
                        && *expected_source == source
                        && self.active_session_attachment == Some(attachment) =>
                    {
                        Some(*trigger)
                    }
                    _ => None,
                };
                if matching_trigger == Some(orca_runtime::recap::RecapTrigger::Manual) {
                    self.recap = RecapState::Failed {
                        attachment,
                        source,
                        message,
                    };
                } else if matching_trigger == Some(orca_runtime::recap::RecapTrigger::Automatic) {
                    self.recap = RecapState::Hidden;
                }
            }
            TuiEvent::RecapSkipped {
                request_id,
                attachment,
                reason,
            } => {
                let manual = match &self.recap {
                    RecapState::Requested => true,
                    RecapState::Pending {
                        request_id: expected_id,
                        attachment: expected_attachment,
                        trigger,
                        ..
                    } if *expected_id == request_id && *expected_attachment == attachment => {
                        *trigger == orca_runtime::recap::RecapTrigger::Manual
                    }
                    _ => return,
                };
                // Only an explicit `/recap` says why nothing came back; a
                // cancelled or superseded request just goes away.
                self.recap = match reason {
                    orca_runtime::recap::RecapSkipReason::EmptyEvidence if manual => {
                        RecapState::Notice("nothing to recap yet".to_string())
                    }
                    orca_runtime::recap::RecapSkipReason::Ineligible if manual => {
                        RecapState::Notice("unavailable for this conversation".to_string())
                    }
                    _ => RecapState::Hidden,
                };
            }
            TuiEvent::MentionSearchDirty { .. }
            | TuiEvent::MentionCatalogDirty { .. }
            | TuiEvent::MentionRuntimeReady(_)
            | TuiEvent::ClipboardImagePasteCompleted { .. } => {}
            // The renderer's runtime owner acts on these before they get here.
            TuiEvent::OperationActive { .. } | TuiEvent::TurnNotStarted { .. } => {}
            TuiEvent::CompactionStarted => {
                self.invalidate_recap();
                self.set_status(AppStatus::Compacting);
            }
            TuiEvent::SettingsReply { id, result } => {
                crate::full_access_confirmation_actions::settings_reply(self, id, result);
            }
            TuiEvent::SettingsUpdated {
                model,
                reasoning_effort,
                approval_mode,
            } => {
                let previous_mode = self.approval_mode;
                if approval_mode == ApprovalMode::Plan && previous_mode != ApprovalMode::Plan {
                    self.pre_plan_approval_mode = Some(previous_mode);
                } else if approval_mode != ApprovalMode::Plan && previous_mode == ApprovalMode::Plan
                {
                    self.pre_plan_approval_mode = None;
                    self.plan_approval_dialog = None;
                }
                self.model_name = model;
                self.reasoning_effort = reasoning_effort;
                self.approval_mode = approval_mode;
                if approval_mode == ApprovalMode::FullAuto {
                    self.full_access_confirmation = None;
                }
            }
            TuiEvent::PlanImplementationStarted { prompt } => {
                self.record_prompt(prompt.clone());
                self.push_message(ChatMessage::User(prompt));
                self.enter_running();
                self.scroll_to_bottom();
            }
            TuiEvent::OperationUsageFinalized(usage) => {
                if self.tracks_main_turn_usage() {
                    self.surface_metrics.set_terminal_usage(usage);
                }
            }
            TuiEvent::SessionCompleted { status } => {
                if self.tracks_main_turn_usage() {
                    self.surface_metrics.finish_turn();
                } else {
                    self.surface_metrics.discard_turn();
                }
                crate::console::review::refresh(self);
                self.provider_retry = None;
                self.denied_approval_stops_turn = false;
                self.invalidate_recap();
                let was_backgrounded = self.suppress_background_main_session_output;
                // What the turn showed explains its end, but never a lost
                // connection, which comes from outside the turn.
                let fallback_diagnostic =
                    if status != "disconnected" && self.current_turn_has_diagnostic() {
                        None
                    } else {
                        TuiDiagnostic::from_completion_status(&status)
                    };
                self.suppress_background_main_session_output = false;
                self.clear_terminal_interactions();
                self.surface_geometry = None;
                self.clear_receiving_tool_progress();
                self.flush_proposed_plan_parser();
                self.finish_assistant_stream();
                self.promote_trailing_reasoning();
                self.archive_current_plan();
                let proposed_plan = (status == "success"
                    && self.approval_mode == ApprovalMode::Plan
                    && !was_backgrounded)
                    .then(|| self.current_turn_proposed_plan())
                    .flatten();
                if was_backgrounded {
                    self.push_message(ChatMessage::System {
                        text: format!("Background session completed: {status}"),
                        expanded: false,
                    });
                }
                if let Some(diagnostic) = fallback_diagnostic {
                    self.push_message(ChatMessage::Diagnostic(diagnostic));
                }
                self.finalize_turn();
                self.set_status(AppStatus::Idle);
                if let Some(plan) = proposed_plan {
                    self.clear_command_surface();
                    self.plan_approval_dialog = Some(PlanApprovalDialog { plan, selected: 0 });
                    self.request_runtime_queue_pause();
                    self.suspend_queued_follow_up_autosend();
                }
                self.last_completed_at = Some(Instant::now());
                self.scroll_to_bottom();
            }
            TuiEvent::Compacted {
                before_messages,
                after_messages,
                reason,
                strategy,
                collapsed_messages,
                status_text,
            } => {
                self.finish_assistant_stream();
                self.push_action_receipt(&format_compaction_notice(
                    &reason,
                    &strategy,
                    before_messages,
                    after_messages,
                    collapsed_messages,
                    &status_text,
                ));
                self.set_status(AppStatus::Idle);
            }
            TuiEvent::GoalStatus(goal) => {
                let mut should_keep_running = false;
                match goal {
                    Some(goal) => {
                        should_keep_running =
                            self.status == AppStatus::Running && goal.status.should_continue();
                        let notice = format_goal_notice(&goal);
                        self.push_goal_notice(notice);
                    }
                    None => {
                        self.finish_assistant_stream();
                        self.push_message(ChatMessage::System {
                            text: "No goal is currently set.".to_string(),
                            expanded: false,
                        });
                    }
                }
                if !should_keep_running {
                    self.set_status(AppStatus::Idle);
                }
            }
            TuiEvent::Backtracked { prompt } => {
                self.invalidate_recap();
                self.remove_after_last_user();
                self.push_message(ChatMessage::System {
                    text: format!("Backtracked to previous prompt: {}", prompt.trim()),
                    expanded: false,
                });
                self.set_status(AppStatus::Idle);
            }
            TuiEvent::NothingToBacktrack => {}
            TuiEvent::RewindCheckpoints(checkpoints) => {
                use crate::surfaces::rewind::{CheckpointList, receive_list};
                receive_list(self, CheckpointList::Loaded(checkpoints));
            }
            TuiEvent::RewindDisabled => {
                use crate::surfaces::rewind::{CheckpointList, receive_list};
                receive_list(self, CheckpointList::Disabled);
            }
            TuiEvent::RewindPreviewed(outcome) => {
                let report = outcome.report;
                if let Some(mode) = orca_core::rewind::RewindMode::parse(&report.mode) {
                    crate::surfaces::rewind::receive_preview(
                        self,
                        report.target_message_id.clone(),
                        mode,
                        Ok(report),
                    );
                }
            }
            TuiEvent::RewindPreviewFailed {
                target,
                mode,
                message,
            } => {
                crate::surfaces::rewind::receive_preview(self, target, mode, Err(message));
            }
            TuiEvent::RewindCompleted(outcome) => {
                self.apply_rewind_completed(outcome);
            }
            TuiEvent::RewindFailed(message) => {
                if let Some(rewind) = self.rewind.as_mut() {
                    rewind.pending = false;
                    rewind.error = Some(message);
                    return;
                }
                if self.status == AppStatus::Compacting {
                    // A summarize that failed leaves the conversation as it
                    // was; its compacting status must not outlive the dialog.
                    self.set_status(AppStatus::Idle);
                }
                self.push_message(ChatMessage::Error(message));
            }
        }
    }

    /// Applies an applied rewind to the view: the conversation is cut before
    /// the `user_ordinal`-th user message (the message the rewind targeted),
    /// with a rule marking where, and the files report becomes a notice. The
    /// prompt of the target message goes back to the composer in
    /// `runtime_event_actions`.
    fn apply_rewind_completed(&mut self, outcome: orca_core::rewind::RewindOutcome) {
        self.rewind = None;
        if self
            .command_surface
            .as_ref()
            .is_some_and(|surface| surface.kind == crate::command_surface::SurfaceKind::Rewind)
        {
            self.clear_command_surface();
        }
        self.invalidate_recap();
        let mode = orca_core::rewind::RewindMode::parse(&outcome.report.mode);
        let conversation_kind = outcome
            .report
            .conversation
            .as_ref()
            .map(|conversation| conversation.kind.as_str());
        let touches_conversation = mode.is_some_and(|mode| mode.includes_conversation())
            || conversation_kind == Some("truncate");
        let summarized = mode.is_some_and(|mode| mode.is_summarize())
            || matches!(
                conversation_kind,
                Some("summarize_from" | "summarize_up_to")
            );
        if summarized {
            // The visible history is not cut by a summarize: the summary
            // replaces earlier context only.
            self.push_message(ChatMessage::System {
                text: "Conversation summarized (Ctrl+O for history)".to_string(),
                expanded: false,
            });
        } else if touches_conversation {
            let ordinal = outcome.user_ordinal as usize;
            let target = self
                .transcript
                .messages
                .iter()
                .enumerate()
                .filter(|(_, message)| matches!(message, ChatMessage::User(_)))
                .map(|(index, _)| index)
                .nth(ordinal);
            match target {
                Some(index) => {
                    self.truncate_messages(index);
                    self.push_message(ChatMessage::System {
                        text: format!("── Rewound to message #{} ──", ordinal + 1),
                        expanded: false,
                    });
                }
                None => {
                    self.truncate_messages(0);
                    self.push_message(ChatMessage::Error(format!(
                        "the conversation has no message #{}, so the view was cleared",
                        ordinal + 1
                    )));
                }
            }
        }
        let files = &outcome.report.files;
        let skipped = files.skipped.len();
        if files.changed > 0 || files.deleted > 0 || files.unchanged > 0 || skipped > 0 {
            let mut text = format!(
                "Restored {} files (+{} −{}), deleted {}",
                files.changed,
                outcome.report.stats.insertions,
                outcome.report.stats.deletions,
                files.deleted
            );
            if skipped > 0 {
                text.push_str(&format!(", skipped {skipped}"));
            }
            self.push_message(ChatMessage::System {
                text,
                expanded: false,
            });
        }
        self.set_status(AppStatus::Idle);
    }

    pub(crate) fn push_goal_notice(&mut self, notice: String) {
        // The live Goal banner is the source of truth for current status, so the
        // transcript only needs a notice when the rendered line actually changes.
        // Collapsing consecutive identical notices keeps the periodic refreshes
        // emitted between auto-continuation turns (which land while the app is
        // Idle) from stacking duplicate lines.
        let duplicate = self
            .transcript
            .messages
            .iter()
            .rev()
            .find_map(|message| match message {
                ChatMessage::System { text, .. } if text.starts_with("Goal ") => Some(text),
                _ => None,
            })
            == Some(&notice);
        if !duplicate {
            self.finish_assistant_stream();
            self.push_message(ChatMessage::System {
                text: notice,
                expanded: false,
            });
        }
    }

    pub(crate) fn receiving_tool_call_message_index(&self, id: &str) -> Option<usize> {
        let is_receiving = |message: &ChatMessage| {
            matches!(
                message,
                ChatMessage::ToolCall {
                    id: existing_id,
                    status,
                    ..
                } if existing_id == id && status == "receiving"
            )
        };
        let first = self.tool_call_message_index(id)?;
        let first_message = self.transcript.messages.get(first)?;
        if is_receiving(first_message) {
            return Some(first);
        }
        self.transcript
            .messages
            .get(first + 1..)?
            .iter()
            .rposition(is_receiving)
            .map(|offset| first + 1 + offset)
    }

    pub(crate) fn sync_subagent_transcript_messages(&mut self) {
        let tasks = self
            .visible_conversation_tasks()
            .iter()
            .filter(|task| task.task_type == orca_core::task_types::TaskType::Subagent)
            .cloned()
            .collect::<Vec<_>>();
        for task in &tasks {
            let batch_key = crate::subagent_lines::batch_key(task).to_owned();
            if self.announced_subagent_batches.insert(batch_key) {
                self.finish_assistant_stream();
                self.push_message(ChatMessage::System {
                    text: crate::subagent_lines::delegating_line(
                        task.subagent_batch_size.unwrap_or(1) as usize,
                    ),
                    expanded: false,
                });
            }
        }
    }

    fn begin_main_turn_usage(&mut self, started_at_ms: Option<u64>) {
        if self.tracks_main_turn_usage() {
            let at = started_at_ms
                .and_then(|ms| i64::try_from(ms).ok())
                .and_then(chrono::DateTime::from_timestamp_millis)
                .unwrap_or_else(chrono::Utc::now);
            self.surface_metrics
                .begin_turn(orca_runtime::pricing::rates::is_peak(at));
        }
    }

    fn reset_child_view(
        &mut self,
        task_id: String,
        main_status: Option<SideParentStatus>,
        finished: bool,
    ) {
        let selected = if self.conversation_target().task_id() == Some(&task_id) {
            self.agent_dock_selected_task_id.take()
        } else {
            self.returned_queue_notices.clear();
            Some(task_id.clone())
        };
        if self.conversation_target().task_id().is_none() {
            self.main_session_behind_child
                .clone_from(&self.surface_session);
        }
        let background_tasks = std::mem::take(&mut self.background_workflow_tasks);
        self.clear_command_surface();
        self.reset_view_projection();
        if let Some(status) = main_status {
            self.main_behind_child = Some(status);
        }
        self.invalidate_recap();
        self.background_workflow_tasks = background_tasks;
        self.set_conversation_target(ConversationTarget::subagent(task_id));
        self.agent_dock_selected_task_id = selected;
        self.finished_child = finished;
        self.task_transcript = None;
        self.panel_mode = PanelMode::Conversation;
    }

    fn reset_main_projection(
        &mut self,
        projection: SurfaceProjectionState,
        lifecycle: Option<crate::protocol::LifecycleDelivery>,
        replace_session: bool,
    ) {
        if !SurfaceSessionProjectionState::accepts_reset(&projection)
            || !SurfaceOperationProjectionState::accepts_reset(&projection)
        {
            return;
        }
        if self.conversation_target().task_id().is_some()
            || self.surface_session.thread_id().is_some_and(|id| {
                id != uuid::Uuid::from_bytes(*projection.cursor.thread_id.as_bytes()).to_string()
            })
        {
            self.returned_queue_notices.clear();
        }
        if replace_session {
            self.reset_session_projection();
        } else {
            self.reset_view_projection();
        }
        self.invalidate_recap();
        self.task_transcript = None;
        self.lifecycle_cursor = lifecycle;
        self.apply_surface_projection_state(projection);
    }

    fn apply_surface_projection_state(&mut self, projection: SurfaceProjectionState) -> bool {
        let mut projection = projection;
        let mut surface_session = self.surface_session.clone();
        let session_apply = surface_session.apply_projection(&projection);
        let mut surface_operation = self.surface_operation.clone();
        let operation_apply = surface_operation.apply_projection(&projection);
        let mut surface_workflow_tasks = self.surface_workflow_tasks.clone();
        let workflow_tasks_accepted = surface_workflow_tasks.apply_projection(&projection);
        if matches!(session_apply, SurfaceSessionProjectionApply::Rejected)
            || matches!(operation_apply, SurfaceOperationProjectionApply::Rejected)
            || !workflow_tasks_accepted
            || self
                .surface_metrics
                .rejects_usage_revision(projection.usage_revision)
        {
            return false;
        }
        if self.conversation_target().task_id().is_some() {
            self.child_mcp_catalog.clone_from(&projection.mcp_catalog);
            self.focused_workflow_tasks
                .clone_from(&projection.workflow_tasks);
            projection.workflow_tasks = merge_background_task_snapshots(
                &self.background_workflow_tasks,
                &self.focused_workflow_tasks,
            );
        } else {
            self.focused_workflow_tasks.clear();
            if let Some(configs) = projection.mcp_catalog.attachment_configs.take() {
                self.mcp_server_configs = configs.0;
            }
            self.mcp_catalog.clone_from(&projection.mcp_catalog);
            self.surface_mcp_catalog_applied = true;
        }
        self.surface_session = surface_session;
        self.surface_operation = surface_operation;
        self.surface_workflow_tasks = surface_workflow_tasks;
        self.surface_metrics.apply_projection(&projection);
        let goal_effect = self.surface_goal.apply_projection(&projection);
        self.update_workflow_panel(projection.workflow_tasks.clone());
        match operation_apply {
            SurfaceOperationProjectionApply::Rejected => unreachable!("projection was rejected"),
            SurfaceOperationProjectionApply::Accepted(operation_effect) => match operation_effect {
                Some(SurfaceOperationProjectionEffect::RecoveryPromptShown) => {
                    self.clear_command_surface();
                    self.recovery_prompt_visible = true;
                    self.recovery_prompt_selected = 0;
                    self.push_message(ChatMessage::System {
                        text: "A recoverable operation is suspended. Use the recovery controls to continue it or /cancel-operation to close it."
                            .to_string(),
                        expanded: false,
                    });
                }
                Some(SurfaceOperationProjectionEffect::RecoveryPromptCleared) => {
                    self.recovery_prompt_visible = false;
                    self.recovery_prompt_selected = 0;
                }
                None => {}
            },
        }
        match goal_effect {
            Some(SurfaceGoalProjectionEffect::Updated(goal)) => {
                let should_keep_running =
                    self.status == AppStatus::Running && goal.status.should_continue();
                let notice = format_goal_notice(&goal);
                self.push_goal_notice(notice);
                if !should_keep_running {
                    self.set_status(AppStatus::Idle);
                }
            }
            Some(SurfaceGoalProjectionEffect::Cleared) => {
                self.finish_assistant_stream();
                self.push_message(ChatMessage::System {
                    text: "Goal cleared.".to_string(),
                    expanded: false,
                });
                self.set_status(AppStatus::Idle);
            }
            None => {}
        }
        match session_apply {
            SurfaceSessionProjectionApply::Accepted(Some(
                SurfaceSessionProjectionEffect::Renamed { title },
            )) => {
                crate::console::catalog_loading::refresh(self);
                self.push_action_receipt(&format!("Renamed conversation to {title}."));
                self.set_status(AppStatus::Idle);
            }
            SurfaceSessionProjectionApply::Accepted(Some(
                SurfaceSessionProjectionEffect::Forked { title },
            )) => {
                self.push_action_receipt(&format!("Forked conversation as {title}."));
                self.set_status(AppStatus::Idle);
            }
            SurfaceSessionProjectionApply::Accepted(None)
            | SurfaceSessionProjectionApply::Rejected => {}
        }
        true
    }

    pub(crate) fn promote_trailing_reasoning(&mut self) {
        let index = self.transcript.messages.len().saturating_sub(1);
        if let Some(ChatMessage::Reasoning { text, .. }) = self.transcript.messages.get(index) {
            let text = text.clone();
            self.replace_message(index, ChatMessage::Assistant(text));
        }
    }

    pub(crate) fn reconcile_assistant_response(
        &mut self,
        message: Option<&str>,
        reasoning: Option<&str>,
    ) {
        // Rows of the tool calls this response was still sending follow its
        // streamed text. Set them aside, so that text is what trails the
        // transcript and is replaced, and put them back after the completed
        // text; left in place they would keep the streamed reasoning above
        // them and gain a second copy below.
        let restored = self.transcript.assistant_stream.is_restored_reply();
        let receiving = self.take_trailing_receiving_tool_calls();
        // The response's own streamed text is what trails the transcript:
        // the text before the last tool row, notice, or message belongs to
        // an earlier round or reply and stays.
        let boundary = self.current_call_boundary();
        let mut index = 0;
        self.retain_messages(|_| {
            let keep = boundary.is_some_and(|boundary| index <= boundary);
            index += 1;
            keep
        });
        self.transcript.proposed_plan_parser = ProposedPlanStreamParser::default();
        // Streaming markdown may still hold an unfinished partial line from the
        // content being replaced; drop it so the completed response renders alone.
        self.reset_assistant_stream();
        if restored {
            self.transcript.assistant_stream.restore_open_reply();
        }
        if let Some(reasoning) = reasoning.filter(|text| !text.is_empty()) {
            self.push_message(ChatMessage::Reasoning {
                text: reasoning.to_string(),
                expanded: false,
            });
        }
        if let Some(message) = message.filter(|text| !text.is_empty()) {
            self.handle_message_delta(message);
        }
        if !receiving.is_empty() {
            self.finish_assistant_markdown();
            for row in receiving {
                self.push_message(row);
            }
        }
    }

    /// Removes and returns the rows at the end of the transcript that are
    /// tool calls whose arguments are still arriving.
    fn take_trailing_receiving_tool_calls(&mut self) -> Vec<ChatMessage> {
        let receiving = self
            .transcript
            .messages
            .iter()
            .rev()
            .take_while(|message| {
                matches!(message, ChatMessage::ToolCall { status, .. } if status == "receiving")
            })
            .count();
        if receiving == 0 {
            return Vec::new();
        }
        let kept = self.transcript.messages.len() - receiving;
        let rows = self.transcript.messages[kept..].to_vec();
        let mut index = 0;
        self.retain_messages(|_| {
            let keep = index < kept;
            index += 1;
            keep
        });
        rows
    }

    /// The last message before the current model call's streamed output:
    /// the last row that is not reasoning or a reply, or the end of an
    /// earlier call that left no row.
    fn current_call_boundary(&self) -> Option<usize> {
        let last_row = self.transcript.messages.iter().rposition(|message| {
            !matches!(
                message,
                ChatMessage::Reasoning { .. }
                    | ChatMessage::Assistant(_)
                    | ChatMessage::AssistantChunk { .. }
                    | ChatMessage::ProposedPlan(_)
            )
        });
        let earlier_call = self
            .transcript
            .call_start
            .min(self.transcript.messages.len())
            .checked_sub(1);
        last_row.max(earlier_call)
    }

    pub(crate) fn discard_current_assistant_attempt(&mut self) {
        let boundary = self.current_call_boundary();
        let mut index = 0_usize;
        self.retain_messages(|message| {
            let keep = boundary.is_some_and(|boundary| index <= boundary)
                || !matches!(
                    message,
                    ChatMessage::Reasoning { .. }
                        | ChatMessage::Assistant(_)
                        | ChatMessage::AssistantChunk { .. }
                        | ChatMessage::ProposedPlan(_)
                );
            index += 1;
            keep
        });
        self.transcript.proposed_plan_parser = ProposedPlanStreamParser::default();
        self.reset_assistant_stream();
        self.flush_pending_deliveries();
    }

    pub(crate) fn handle_message_delta(&mut self, text: &str) {
        self.transcript.assistant_reply_open |= !text.is_empty();
        for segment in self.transcript.proposed_plan_parser.push(text) {
            self.push_proposed_plan_segment(segment);
        }
    }

    pub(crate) fn flush_proposed_plan_parser(&mut self) {
        for segment in self.transcript.proposed_plan_parser.finish() {
            self.push_proposed_plan_segment(segment);
        }
    }

    pub(crate) fn push_proposed_plan_segment(&mut self, segment: ProposedPlanSegment) {
        match segment {
            ProposedPlanSegment::Agent(text) => {
                self.transcript.assistant_reply_open |= !text.is_empty();
                let actions = self.transcript.assistant_stream.push(&text);
                self.apply_streaming_markdown_actions(actions);
            }
            ProposedPlanSegment::Plan(text) => {
                self.transcript.assistant_reply_open |= !text.is_empty();
                self.finish_assistant_markdown();
                self.push_proposed_plan_delta(text);
            }
        }
    }

    pub(crate) fn apply_streaming_markdown_actions(
        &mut self,
        actions: Vec<StreamingMarkdownAction>,
    ) {
        for action in actions {
            match action {
                StreamingMarkdownAction::UpdateTail(text) => self.write_assistant_tail(text, false),
                StreamingMarkdownAction::ExtendTail(text) => self.write_assistant_tail(text, true),
                StreamingMarkdownAction::FreezeTail {
                    text,
                    trailing_blank,
                } => {
                    if let Some(index) = self.transcript.assistant_stream_tail {
                        self.replace_message(
                            index,
                            ChatMessage::AssistantChunk {
                                text,
                                trailing_blank,
                            },
                        );
                    } else {
                        self.push_message(ChatMessage::AssistantChunk {
                            text,
                            trailing_blank,
                        });
                    }
                }
                StreamingMarkdownAction::AppendFrozen {
                    text,
                    trailing_blank,
                } => self.push_message(ChatMessage::AssistantChunk {
                    text,
                    trailing_blank,
                }),
                StreamingMarkdownAction::ClearTail => {
                    self.transcript.assistant_stream_tail = None;
                }
                StreamingMarkdownAction::FinishTail(suffix) => {
                    if let Some(index) = self.transcript.assistant_stream_tail {
                        if !suffix.is_empty() {
                            self.mutate_message(index, |message| {
                                let ChatMessage::Assistant(existing) = message else {
                                    unreachable!();
                                };
                                existing.push_str(&suffix);
                            });
                        }
                    } else if !suffix.is_empty() {
                        self.push_message(ChatMessage::Assistant(suffix));
                    }
                    self.transcript.assistant_stream_tail = None;
                }
            }
        }
    }

    fn write_assistant_tail(&mut self, text: String, append: bool) {
        if let Some(index) = self.transcript.assistant_stream_tail {
            self.mutate_message(index, |message| {
                let ChatMessage::Assistant(existing) = message else {
                    unreachable!()
                };
                if append {
                    existing.push_str(&text);
                } else {
                    *existing = text;
                }
            });
        } else {
            let index = self.transcript.messages.len();
            self.push_message(ChatMessage::Assistant(text));
            self.transcript.assistant_stream_tail = Some(index);
        }
    }

    pub(crate) fn delivery_already_visible(&self, id: &str) -> bool {
        self.transcript
            .pending_deliveries
            .iter()
            .any(|delivery| delivery.id == id)
            || self
                .transcript
                .messages
                .iter()
                .any(|row| matches!(row, ChatMessage::Delivery(delivery) if delivery.id == id))
    }

    fn append_delivery_row(&mut self, delivery: PresentedDelivery) {
        let row = ChatMessage::Delivery(delivery);
        if row.is_alarm_delivery()
            && self
                .transcript
                .messages
                .last()
                .is_some_and(ChatMessage::is_alarm_wake_note)
        {
            self.replace_message(self.transcript.messages.len() - 1, row);
        } else {
            self.push_message(row);
        }
    }

    fn flush_pending_deliveries(&mut self) {
        self.transcript.assistant_reply_open = false;
        for delivery in std::mem::take(&mut self.transcript.pending_deliveries) {
            self.append_delivery_row(delivery);
        }
    }

    pub(crate) fn finish_assistant_stream(&mut self) {
        self.finish_assistant_markdown();
        self.flush_pending_deliveries();
    }

    fn finish_assistant_markdown(&mut self) {
        let actions = self.transcript.assistant_stream.finish();
        self.apply_streaming_markdown_actions(actions);
        self.transcript.assistant_stream = StreamingMarkdownAssembler::default();
        self.transcript.assistant_stream_tail = None;
        let Some(index) = self.transcript.messages.len().checked_sub(1) else {
            return;
        };
        let needs_separator = matches!(
            self.transcript.messages.get(index),
            Some(ChatMessage::AssistantChunk {
                trailing_blank: false,
                ..
            })
        );
        if needs_separator {
            self.mutate_message(index, |message| {
                let ChatMessage::AssistantChunk { trailing_blank, .. } = message else {
                    unreachable!();
                };
                *trailing_blank = true;
            });
        }
    }

    pub(crate) fn reset_assistant_stream(&mut self) {
        self.transcript.assistant_reply_open = false;
        self.transcript.assistant_stream = StreamingMarkdownAssembler::default();
        self.transcript.assistant_stream_tail = None;
    }

    pub(crate) fn push_proposed_plan_delta(&mut self, text: String) {
        if text.is_empty() {
            return;
        }
        let last = self.transcript.messages.len().saturating_sub(1);
        if matches!(
            self.transcript.messages.last(),
            Some(ChatMessage::ProposedPlan(_))
        ) {
            self.mutate_message(last, |message| {
                let ChatMessage::ProposedPlan(existing) = message else {
                    unreachable!();
                };
                existing.push_str(&text);
            });
        } else {
            self.push_message(ChatMessage::ProposedPlan(text));
        }
    }

    pub(crate) fn current_turn_proposed_plan(&self) -> Option<String> {
        self.transcript
            .messages
            .get(
                self.transcript
                    .finalized_count
                    .min(self.transcript.messages.len())..,
            )
            .into_iter()
            .flatten()
            .rev()
            .find_map(|message| match message {
                ChatMessage::ProposedPlan(plan) if !plan.trim().is_empty() => Some(plan.clone()),
                _ => None,
            })
    }

    /// Move the live plan out of the bottom panel and into the scrollback as an archived
    /// checklist when a turn ends, so the panel stops occluding content once work is done.
    pub(crate) fn archive_current_plan(&mut self) {
        if let Some((explanation, plan)) = self.take_plan_for_archive() {
            self.push_message(ChatMessage::PlanUpdate { explanation, plan });
        }
    }

    /// Freeze the current turn: everything in `messages` becomes the immutable,
    /// finalized prefix. Called once a turn ends, after trailing reasoning is promoted
    /// and the live plan is archived, so the frozen transcript is in its final shape.
    pub(crate) fn finalize_turn(&mut self) {
        self.transcript.finalized_count = self.transcript.messages.len();
    }

    pub(crate) fn clear_receiving_tool_progress(&mut self) {
        let original_finalized_count = self.transcript.finalized_count;
        let has_receiving_progress = self.transcript.messages[original_finalized_count.min(self.transcript.messages.len())..]
            .iter()
            .any(|message| {
                matches!(message, ChatMessage::ToolCall { status, .. } if status == "receiving")
            });
        if !has_receiving_progress {
            return;
        }
        let mut index = 0;
        self.retain_messages(|message| {
            let remove = index >= original_finalized_count
                && matches!(message, ChatMessage::ToolCall { status, .. } if status == "receiving");
            index += 1;
            !remove
        });
    }
}

pub(crate) fn merge_background_task_snapshots(
    background: &[orca_core::task_types::BackgroundTaskSummary],
    focused: &[orca_core::task_types::BackgroundTaskSummary],
) -> Vec<orca_core::task_types::BackgroundTaskSummary> {
    let mut merged = background.to_vec();
    for child_task in focused {
        if let Some(existing) = merged.iter_mut().find(|task| task.id == child_task.id) {
            *existing = child_task.clone();
        } else {
            merged.push(child_task.clone());
        }
    }
    merged
}

fn format_argument_bytes(bytes: usize) -> String {
    if bytes < 1024 {
        format!("{bytes} B")
    } else {
        format!("{:.1} KB", bytes as f64 / 1024.0)
    }
}

fn is_panel_owned_tool_progress_name(name: &str) -> bool {
    matches!(
        name,
        "subagent" | "task_list" | "task_wait" | "task_read_output" | "update_plan"
    )
}

fn format_compaction_notice(
    reason: &str,
    strategy: &str,
    before_messages: usize,
    after_messages: usize,
    collapsed_messages: usize,
    status_text: &str,
) -> String {
    // The runtime reports a compaction whose result did not shrink the
    // history with strategy "none": the history is unchanged.
    if strategy == "none" {
        if before_messages == 0 {
            return "There is nothing to compact.".into();
        }
        return format!(
            "Context compaction could not shrink the conversation ({before_messages} messages unchanged)."
        );
    }
    let label = compaction_notice_label(reason, status_text);
    let detail = if collapsed_messages > 0 && !strategy.trim().is_empty() {
        format!(" (collapsed {collapsed_messages}, {strategy})")
    } else if collapsed_messages > 0 {
        format!(" (collapsed {collapsed_messages})")
    } else if !strategy.trim().is_empty() {
        format!(" ({strategy})")
    } else {
        String::new()
    };
    format!(
        "Compacted conversation context {label}: {before_messages} -> {after_messages} messages{detail}."
    )
}

fn compaction_notice_label(reason: &str, status_text: &str) -> String {
    let status = status_text.trim();
    if let Some(rest) = status.strip_prefix("compacted context ") {
        return rest.to_string();
    }
    match reason {
        "prompt_too_long_recovery" => "after prompt-too-long".to_string(),
        "exceeded_context_limit" => "at token limit".to_string(),
        "approaching_context_limit" => "near token limit".to_string(),
        "manual" => "manually".to_string(),
        value if !value.trim().is_empty() => value.replace('_', " "),
        _ => "completed".to_string(),
    }
}
