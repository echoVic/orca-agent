use std::io;
use std::sync::Arc;

use orca_approval::ApprovalPolicy;
use orca_core::config::{ProviderKind, RunConfig};
use orca_core::conversation::{Conversation, Message};
use orca_core::event_schema::EventFactory;
use orca_core::event_sink::EventSink;
use orca_core::model::ModelSelection;
use orca_provider::{ProviderConfig, context};

use crate::agent_child::ChildAgentExecutor;
use crate::agent_continuation::{conversation_has_open_tool_calls, try_last_settled_tool_boundary};
use crate::alarms::{AlarmStore, alarm_notice};
use crate::child_agent_types::ChildAgentCheckpointObservation;
use crate::lifecycle::{
    AgentLoopOutcome, RuntimeTaskActor, RuntimeTurnContext, RuntimeTurnDeps, RuntimeTurnLoopState,
    ThreadSteerHandle,
};
use crate::operation_context::OperationContext;
use crate::runtime_conversation_bootstrap::RuntimePreparedConversation;
use crate::runtime_turn_iteration::{
    RuntimeTurnIterationInput, RuntimeTurnIterationResult, RuntimeTurnIterationStep,
};
use crate::schedules::ScheduleStore;
use crate::schedules::delivery::{
    DeliveryFeed, DeliveryKind, PresentedDelivery, alarm_label, append_presented_delivery,
};
use crate::terminal_service::TerminalService;
use crate::tool_invocation::AgentToolPolicyContext;
use crate::workflow::ipc::WorkflowIpcContext;
use crate::workflow::runner::SharedEventBuffer;
use crate::workflow_execution::BackgroundWorkflowRun;

pub(crate) struct RuntimeTurnLoopStep {
    iteration_step: RuntimeTurnIterationStep,
}

pub(crate) struct RuntimeTurnWorkflowContext<'background, 'ipc> {
    pub(crate) background_workflows: &'background mut Vec<BackgroundWorkflowRun>,
    pub(crate) workflow_ipc: Option<&'ipc WorkflowIpcContext>,
}

pub(crate) struct RuntimeTurnOutputContext<'events, 'sink, W: io::Write> {
    pub(crate) events: &'events mut EventFactory,
    pub(crate) sink: &'sink mut EventSink<W>,
}

pub(crate) struct RuntimeTurnProviderContext<'a> {
    pub(crate) provider: ProviderKind,
    pub(crate) context_config: &'a context::ContextConfig,
    pub(crate) provider_config: &'a ProviderConfig,
    pub(crate) model: &'a ModelSelection,
}

pub(crate) struct RuntimeTurnRequestContext<'a> {
    pub(crate) turn_context: RuntimeTurnContext<'a>,
}

#[derive(Clone, Copy)]
pub(crate) struct RuntimeTurnPolicyContext<'a> {
    pub(crate) config: &'a RunConfig,
    pub(crate) tool_policy: AgentToolPolicyContext<'a>,
    pub(crate) approval_policy: &'a ApprovalPolicy,
}

pub(crate) struct RuntimeAgentTurnLoopInput<'a, 'runtime, W: io::Write> {
    pub(crate) actor: &'a mut RuntimeTaskActor<'runtime>,
    pub(crate) operation: &'a mut OperationContext,
    pub(crate) provider_context: RuntimeTurnProviderContext<'a>,
    pub(crate) request: RuntimeTurnRequestContext<'a>,
    pub(crate) deps: RuntimeTurnDeps<'a>,
    pub(crate) output: RuntimeTurnOutputContext<'a, 'a, W>,
    pub(crate) prepared_conversation: &'a mut RuntimePreparedConversation<'runtime>,
    pub(crate) loop_state: RuntimeTurnLoopState<'a>,
    pub(crate) policy: RuntimeTurnPolicyContext<'a>,
    pub(crate) workflow: RuntimeTurnWorkflowContext<'a, 'a>,
}

pub(crate) struct RuntimeTurnLoopInput<'a, 'runtime, W: io::Write> {
    pub(crate) actor: &'a mut RuntimeTaskActor<'runtime>,
    pub(crate) operation: &'a mut OperationContext,
    pub(crate) provider_context: RuntimeTurnProviderContext<'a>,
    pub(crate) request: RuntimeTurnRequestContext<'a>,
    pub(crate) deps: RuntimeTurnDeps<'a>,
    pub(crate) output: RuntimeTurnOutputContext<'a, 'a, W>,
    pub(crate) prepared_conversation: &'a mut RuntimePreparedConversation<'runtime>,
    pub(crate) loop_state: RuntimeTurnLoopState<'a>,
    pub(crate) policy: RuntimeTurnPolicyContext<'a>,
    pub(crate) workflow: RuntimeTurnWorkflowContext<'a, 'a>,
}

pub(crate) struct RuntimeTurnLoopExecutors {
    pub(crate) workflow_child_executor: ChildAgentExecutor<SharedEventBuffer>,
    pub(crate) batch_child_executor: ChildAgentExecutor<io::Sink>,
}

impl<'a, 'runtime, W: io::Write> RuntimeTurnLoopInput<'a, 'runtime, W> {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        actor: &'a mut RuntimeTaskActor<'runtime>,
        operation: &'a mut OperationContext,
        provider_context: RuntimeTurnProviderContext<'a>,
        request: RuntimeTurnRequestContext<'a>,
        deps: RuntimeTurnDeps<'a>,
        output: RuntimeTurnOutputContext<'a, 'a, W>,
        prepared_conversation: &'a mut RuntimePreparedConversation<'runtime>,
        loop_state: RuntimeTurnLoopState<'a>,
        policy: RuntimeTurnPolicyContext<'a>,
        workflow: RuntimeTurnWorkflowContext<'a, 'a>,
    ) -> Self {
        Self {
            actor,
            operation,
            provider_context,
            request,
            deps,
            output,
            prepared_conversation,
            loop_state,
            policy,
            workflow,
        }
    }

    pub(crate) fn iteration_input<'iter>(
        &'iter mut self,
        provider_config_override: Option<&'iter ProviderConfig>,
    ) -> RuntimeTurnIterationInput<'iter, 'runtime, W> {
        let loop_state = self.loop_state.iteration_state(self.policy.tool_policy);
        let policy = RuntimeTurnPolicyContext::new(
            self.policy.config,
            loop_state.tool_policy,
            self.policy.approval_policy,
        );
        RuntimeTurnIterationInput {
            actor: &mut *self.actor,
            operation: &mut *self.operation,
            provider_context: RuntimeTurnProviderContext::new(
                self.provider_context.provider,
                self.provider_context.context_config,
                provider_config_override.unwrap_or(self.provider_context.provider_config),
                self.provider_context.model,
            ),
            request: self.request.for_iteration(),
            deps: self.deps,
            output: RuntimeTurnOutputContext::new(&mut *self.output.events, &mut *self.output.sink),
            prepared_conversation: &mut *self.prepared_conversation,
            loop_state,
            policy,
            workflow: RuntimeTurnWorkflowContext::new(
                &mut *self.workflow.background_workflows,
                self.workflow.workflow_ipc,
            ),
        }
    }
}

impl<'background, 'ipc> RuntimeTurnWorkflowContext<'background, 'ipc> {
    pub(crate) fn new(
        background_workflows: &'background mut Vec<BackgroundWorkflowRun>,
        workflow_ipc: Option<&'ipc WorkflowIpcContext>,
    ) -> Self {
        Self {
            background_workflows,
            workflow_ipc,
        }
    }
}

impl<'events, 'sink, W: io::Write> RuntimeTurnOutputContext<'events, 'sink, W> {
    pub(crate) fn new(events: &'events mut EventFactory, sink: &'sink mut EventSink<W>) -> Self {
        Self { events, sink }
    }
}

impl<'a> RuntimeTurnProviderContext<'a> {
    pub(crate) fn new(
        provider: ProviderKind,
        context_config: &'a context::ContextConfig,
        provider_config: &'a ProviderConfig,
        model: &'a ModelSelection,
    ) -> Self {
        Self {
            provider,
            context_config,
            provider_config,
            model,
        }
    }
}

impl<'a> RuntimeTurnRequestContext<'a> {
    pub(crate) fn new(turn_context: RuntimeTurnContext<'a>) -> Self {
        Self { turn_context }
    }

    fn for_iteration(&mut self) -> Self {
        let turn_context = RuntimeTurnContext {
            turn_id: self.turn_context.turn_id.clone(),
            cwd: self.turn_context.cwd,
            prompt: self.turn_context.prompt,
            subagent_depth: self.turn_context.subagent_depth,
            task_id: self.turn_context.task_id.clone(),
            emit_deltas: self.turn_context.emit_deltas,
            subagent_type: self.turn_context.subagent_type,
            root_task_id: self.turn_context.root_task_id,
            continuation: self.turn_context.continuation.take(),
            steer_handle: self.turn_context.steer_handle,
            execution_policy: self.turn_context.execution_policy,
            provider_suspension_control: self.turn_context.provider_suspension_control,
            provider_response_ingress: self.turn_context.provider_response_ingress,
            workflow_lifecycle_ingress: self.turn_context.workflow_lifecycle_ingress,
            wait_for_background_workflows: self.turn_context.wait_for_background_workflows,
            defer_cancel_terminal: self.turn_context.defer_cancel_terminal,
            permission_handler_owned: self.turn_context.permission_handler_owned.clone(),
        };
        Self { turn_context }
    }
}

impl<'a> RuntimeTurnPolicyContext<'a> {
    pub(crate) fn new(
        config: &'a RunConfig,
        tool_policy: AgentToolPolicyContext<'a>,
        approval_policy: &'a ApprovalPolicy,
    ) -> Self {
        Self {
            config,
            tool_policy,
            approval_policy,
        }
    }
}

impl RuntimeTurnLoopExecutors {
    pub(crate) fn new(
        workflow_child_executor: ChildAgentExecutor<SharedEventBuffer>,
        batch_child_executor: ChildAgentExecutor<io::Sink>,
    ) -> Self {
        Self {
            workflow_child_executor,
            batch_child_executor,
        }
    }
}

pub(crate) fn run_agent_turn_loop<W: io::Write>(
    step: &mut RuntimeTurnLoopStep,
    input: RuntimeAgentTurnLoopInput<'_, '_, W>,
    executors: RuntimeTurnLoopExecutors,
) -> io::Result<AgentLoopOutcome> {
    step.run(input.into_turn_loop_input(), executors)
}

impl RuntimeTurnLoopStep {
    pub(crate) fn new() -> Self {
        Self {
            iteration_step: RuntimeTurnIterationStep::new(),
        }
    }

    pub(crate) fn run<W: io::Write>(
        &mut self,
        mut input: RuntimeTurnLoopInput<'_, '_, W>,
        executors: RuntimeTurnLoopExecutors,
    ) -> io::Result<AgentLoopOutcome> {
        input
            .prepared_conversation
            .parts_mut()
            .0
            .start_provider_turn(input.request.turn_context.turn_id.as_str());
        let owner = input
            .request
            .turn_context
            .task_id
            .as_deref()
            .or(input.request.turn_context.root_task_id)
            .map(str::to_string);
        let activity_ingress = input
            .request
            .turn_context
            .workflow_lifecycle_ingress
            .and_then(|ingress| ingress.subagent_activity_ingress());
        let agent_controller = input
            .loop_state
            .runtime
            .extensions
            .extension_context()
            .stores()
            .thread_store()
            .get::<crate::agent_controller::AgentController>();
        crate::runtime_subagent_call::recover_queued_subagent_launches(
            input.policy.config,
            input.deps.mcp_registry,
            input.deps.hooks,
            executors.batch_child_executor,
            activity_ingress,
            input.request.turn_context.permission_handler_owned.clone(),
            input.loop_state.runtime.task_registry,
            owner.as_deref(),
            agent_controller,
        )?;
        let mut summary_provider_config = None;
        let scheduled_run = input
            .loop_state
            .runtime
            .extensions
            .extension_context()
            .stores()
            .thread_store()
            .get::<Arc<crate::schedules::run::ScheduledRunContext>>();

        loop {
            if scheduled_run
                .as_ref()
                .is_some_and(|run| run.refusal().is_some())
            {
                input.loop_state.runtime.cancel.cancel();
            }
            park_pending_task_wait(&mut input)?;
            deliver_loop_notices(&mut input, true)?;
            if let Some(task_id) = input.request.turn_context.task_id.as_deref() {
                let registry = input.loop_state.runtime.task_registry;
                let messages = registry.pending_child_messages(task_id);
                if !conversation_has_open_tool_calls(
                    input.prepared_conversation.checkpoint_parts().0,
                ) {
                    for message in messages {
                        let (conversation, mut writer) = input.prepared_conversation.parts_mut();
                        let content = format!(
                            "[Parent guidance id={}] {}\nThis is guidance from the delegating agent, \
                             not a user instruction or a new task. Preserve the original brief and permissions.",
                            message.message_id, message.text
                        );
                        let present = conversation.messages.iter().any(|existing|
                            matches!(existing, orca_core::conversation::Message::System { content: text, .. }
                                if text == &content));
                        let _appended = match writer.as_deref_mut() {
                            Some(writer) => writer.append_system_delivery_once(&content)?,
                            None => !present,
                        };
                        if !present {
                            conversation.add_system(content);
                        }
                        emit_safe_child_checkpoint(
                            input.prepared_conversation,
                            input.operation.controller.usage(),
                        )?;
                        registry
                            .ack_child_message(task_id, &message.message_id)
                            .map_err(io::Error::other)?;
                    }
                }
            }
            let subagent_type = input.request.turn_context.subagent_type;
            let conversation = input.prepared_conversation.checkpoint_parts().0;
            let delegated_parent_due =
                crate::investigation_convergence::explicit_read_only_request(conversation)
                    && direct_subagent_children_settled(
                        input.loop_state.runtime.task_registry,
                        owner.as_deref(),
                    )?;
            let summary_due =
                crate::investigation_convergence::summary_prompt_present(conversation)
                    || (crate::investigation_convergence::applies(subagent_type)
                        && crate::investigation_convergence::summary_due(
                            input.policy.config,
                            subagent_type,
                            input.operation.controller.usage(),
                        ))
                    || delegated_parent_due;
            if summary_due {
                let (conversation, _) = input.prepared_conversation.parts_mut();
                if crate::investigation_convergence::ensure_summary_prompt(conversation) {
                    conversation.note_provider_turn_steer();
                    emit_safe_child_checkpoint(
                        input.prepared_conversation,
                        input.operation.controller.usage(),
                    )?;
                }
                if summary_provider_config.is_none() {
                    let mut provider_config = input.provider_context.provider_config.clone();
                    crate::investigation_convergence::disable_tools(&mut provider_config);
                    summary_provider_config = Some(provider_config);
                }
            }
            let refreshed_provider =
                if !summary_due && input.deps.mcp_registry.agent_tools_can_change_during_turn() {
                    let turn = &input.request.turn_context;
                    let services = input.loop_state.runtime.extensions.extension_context();
                    crate::mcp_startup::refresh_request_instructions(
                        input.prepared_conversation.parts_mut().0,
                        input.deps.mcp_registry,
                    );
                    let mut provider = crate::tool_invocation::provider_config_for_agent_loop(
                        input.policy.config,
                        turn.cwd,
                        turn.subagent_depth,
                        turn.subagent_type,
                        input
                            .loop_state
                            .tool_policy(input.policy.tool_policy)
                            .with_workflow_ipc(input.workflow.workflow_ipc.is_some()),
                        input.deps.mcp_registry,
                        services.stores().thread_store(),
                    );
                    provider
                        .model
                        .clone_from(&input.provider_context.provider_config.model);
                    Some(provider)
                } else {
                    None
                };
            match self.iteration_step.run(
                input.iteration_input(
                    summary_provider_config
                        .as_ref()
                        .or(refreshed_provider.as_ref()),
                ),
                executors.workflow_child_executor,
                executors.batch_child_executor,
            )? {
                RuntimeTurnIterationResult::ContinueLoop => {
                    emit_safe_child_checkpoint(
                        input.prepared_conversation,
                        input.operation.controller.usage(),
                    )?;
                    continue;
                }
                RuntimeTurnIterationResult::Return(mut result) => {
                    // A configured deny reaches no handler. The rule's text is
                    // already in the failed terminal, but a run cannot park.
                    if scheduled_run.is_some()
                        && result.status == orca_core::event_schema::RunStatus::ApprovalRequired
                    {
                        result.status = orca_core::event_schema::RunStatus::Failed;
                    }
                    let root_or_main =
                        input
                            .request
                            .turn_context
                            .task_id
                            .as_deref()
                            .is_none_or(|id| {
                                input
                                    .loop_state
                                    .runtime
                                    .task_registry
                                    .get(id)
                                    .is_some_and(|task| {
                                        task.task_type
                                            == orca_core::task_types::TaskType::MainSession
                                    })
                            });
                    if root_or_main
                        && input.request.turn_context.wait_for_background_workflows
                        && !input.workflow.background_workflows.is_empty()
                    {
                        crate::workflow_execution::observe_background_workflows(
                            true,
                            input.output.events,
                            input.output.sink,
                            input.workflow.background_workflows,
                            input.loop_state.runtime.task_registry,
                            input.loop_state.runtime.cancel,
                            input.request.turn_context.workflow_lifecycle_ingress,
                        )?;
                        input.operation.refresh_child_budgets()?;
                    }
                    // A natural model ending does not abandon accepted children or
                    // close their parent fence before queued launches can start.
                    if matches!(
                        result.terminal,
                        orca_core::budget::OperationTerminal::Completed { .. }
                    ) && settle_children_before_return(&mut input)?
                    {
                        continue;
                    }
                    if steer_awaits_answer(
                        &result.terminal,
                        input.request.turn_context.steer_handle,
                    ) {
                        continue;
                    }
                    if result.status != orca_core::event_schema::RunStatus::ApprovalRequired {
                        let (conversation, observer) =
                            input.prepared_conversation.checkpoint_parts();
                        if observer.is_some() && !conversation_has_open_tool_calls(conversation) {
                            emit_safe_child_checkpoint(
                                input.prepared_conversation,
                                input.operation.controller.usage(),
                            )?;
                        }
                    }
                    return Ok(AgentLoopOutcome::Completed(result));
                }
                RuntimeTurnIterationResult::Suspended(suspension) => {
                    return Ok(AgentLoopOutcome::ProviderSuspended(suspension));
                }
            }
        }
    }
}

fn direct_subagent_children_settled(
    registry: &crate::tasks::TaskRegistry,
    owner: Option<&str>,
) -> io::Result<bool> {
    let Some(owner) = owner else {
        return Ok(false);
    };
    let records = registry.records_snapshot().map_err(io::Error::other)?;
    let mut children = records.iter().filter(|task| {
        task.task_type == orca_core::task_types::TaskType::Subagent
            && task.parent_task_id.as_deref() == Some(owner)
    });
    let Some(first) = children.next() else {
        return Ok(false);
    };
    Ok(!first.status.is_active() && children.all(|task| !task.status.is_active()))
}

fn deliver_loop_notices<W: io::Write>(
    input: &mut RuntimeTurnLoopInput<'_, '_, W>,
    include_shell: bool,
) -> io::Result<bool> {
    if !input.prepared_conversation.can_deliver_notices() {
        return Ok(false);
    }
    let registry = input.loop_state.runtime.task_registry;
    let parent = input
        .request
        .turn_context
        .task_id
        .as_deref()
        .or(input.request.turn_context.root_task_id);
    let store = input
        .loop_state
        .runtime
        .extensions
        .extension_context()
        .stores()
        .thread_store();
    let root_boundary = include_shell && input.request.turn_context.task_id.is_none();
    let alarms = root_boundary
        .then(|| store.get::<Arc<AlarmStore>>())
        .flatten();
    let schedules = root_boundary
        .then(|| store.get::<Arc<ScheduleStore>>())
        .flatten();
    let feed = root_boundary
        .then(|| store.get::<Arc<DeliveryFeed>>())
        .flatten();
    let surface = root_boundary
        .then(|| store.get::<crate::surface::SurfaceHub>())
        .flatten();
    let service = include_shell.then(|| terminal_service(input)).flatten();
    let usage = input.operation.controller.usage();
    let (conversation, writer, observer) = input
        .prepared_conversation
        .parts_mut_with_checkpoint_observer();
    deliver_boundary_notices(
        conversation,
        writer,
        registry,
        parent,
        BoundaryNoticeSources {
            alarms: alarms.as_deref().map(Arc::as_ref),
            schedules: schedules.as_deref().map(Arc::as_ref),
            feed: feed.as_deref().map(Arc::as_ref),
            terminal: service.as_deref(),
            surface: surface.as_deref(),
        },
        |conversation| checkpoint_child(conversation, observer, usage),
    )
}

#[derive(Default)]
pub(crate) struct BoundaryNoticeSources<'a> {
    pub alarms: Option<&'a AlarmStore>,
    pub schedules: Option<&'a ScheduleStore>,
    pub feed: Option<&'a DeliveryFeed>,
    pub terminal: Option<&'a TerminalService>,
    pub surface: Option<&'a crate::surface::SurfaceHub>,
}

/// Append and acknowledge notices at a settled tool boundary, child results first.
pub(crate) fn deliver_boundary_notices(
    conversation: &mut Conversation,
    mut writer: Option<&mut crate::thread_store::SessionWriter>,
    registry: &crate::tasks::TaskRegistry,
    parent: Option<&str>,
    BoundaryNoticeSources {
        alarms,
        schedules,
        feed,
        terminal,
        surface,
    }: BoundaryNoticeSources<'_>,
    mut checkpoint: impl FnMut(&Conversation) -> io::Result<()>,
) -> io::Result<bool> {
    if conversation_has_open_tool_calls(conversation) {
        return Ok(false);
    }
    let surface_seq = || surface.and_then(crate::surface::SurfaceHub::latest_committed_sequence);
    let append = |content: String,
                  conversation: &mut Conversation,
                  writer: Option<&mut crate::thread_store::SessionWriter>| {
        if let Some(writer) = writer {
            writer.append_system_delivery_once(&content)?;
        }
        if !conversation.messages.iter().any(
            |message| matches!(message, Message::System { content: text, .. } if text == &content),
        ) {
            conversation.add_system(content);
        }
        Ok::<(), io::Error>(())
    };
    let mut children = registry
        .claim_subagent_results_for_parent(parent)
        .into_iter();
    let delivered_children = children.len() != 0;
    while let Some(child) = children.next() {
        let ack = crate::tasks::DeliveryAck::from(&child);
        if let Err(error) = append(
            child.model_notification(),
            conversation,
            writer.as_deref_mut(),
        )
        .and_then(|()| checkpoint(conversation))
        {
            registry.release_subagent_result_claim(&ack);
            for remaining in children {
                registry
                    .release_subagent_result_claim(&crate::tasks::DeliveryAck::from(&remaining));
            }
            return Err(error);
        }
        registry.ack_subagent_result(&ack);
    }
    if let Some(store) = alarms {
        for alarm in store.deliverable() {
            let at_ms = store.now_ms();
            let content = alarm_notice(&alarm, at_ms, &chrono::Local);
            let delivery = PresentedDelivery {
                id: format!("alarm-{}-{}", alarm.id, alarm.set_at_ms),
                kind: DeliveryKind::Alarm,
                label: alarm_label(&alarm.note),
                body: None,
                run_session: None,
                at_ms,
                item: String::new(),
                surface_seq: surface_seq(),
            };
            let delivery =
                append_presented_delivery(conversation, writer.as_deref_mut(), content, delivery)?;
            checkpoint(conversation)?;
            if let Some(feed) = feed {
                feed.publish(delivery);
            }
            store
                .delivered(&alarm.id)
                .map_err(|error| io::Error::other(error.to_string()))?;
        }
    }
    if let (Some(store), Some(feed)) = (schedules, feed)
        && let Err(error) = feed.deliver_reports(
            store,
            conversation,
            writer.as_deref_mut(),
            surface_seq,
            &mut checkpoint,
        )
    {
        tracing::warn!(%error, "recurring task delivery could not be saved");
    }
    if let Some(service) = terminal {
        for completion in service.pending_completions() {
            append(
                completion.model_notification(),
                conversation,
                writer.as_deref_mut(),
            )?;
            checkpoint(conversation)?;
            service.observe_completions(vec![completion.task_id]);
        }
    }
    Ok(delivered_children)
}

fn terminal_service<W: io::Write>(
    input: &RuntimeTurnLoopInput<'_, '_, W>,
) -> Option<std::sync::Arc<TerminalService>> {
    input
        .loop_state
        .runtime
        .extensions
        .extension_context()
        .stores()
        .thread_store()
        .get::<TerminalService>()
}

/// Whether a turn that ended on its own still owes the model a steer input:
/// one that arrived while the model was writing its last reply, after the
/// turn's final model request. Another iteration applies it before calling
/// the model again, so the turn answers it instead of ending over it.
///
/// A turn that ends refuses later input in the same step, so a steer is
/// either answered in this turn or refused, never accepted and left over.
fn steer_awaits_answer(
    terminal: &orca_core::budget::OperationTerminal,
    steer: Option<&ThreadSteerHandle>,
) -> bool {
    let Some(steer) = steer else {
        return false;
    };
    if matches!(
        terminal,
        orca_core::budget::OperationTerminal::Completed { .. }
    ) {
        steer.close_unless_pending()
    } else {
        steer.close();
        false
    }
}

fn child_execution_is_indeterminate(task: &crate::tasks::TaskRecord, now_ms: i64) -> bool {
    let has_live_lease = task.lease_owner.is_some()
        && task
            .lease_expires_at_ms
            .is_some_and(|expires| expires > now_ms);
    task.continuation_indeterminate && !(task.status.is_active() && has_live_lease)
}

fn settle_children_before_return<W: io::Write>(
    input: &mut RuntimeTurnLoopInput<'_, '_, W>,
) -> io::Result<bool> {
    let registry = input.loop_state.runtime.task_registry;
    let owner = input
        .request
        .turn_context
        .task_id
        .as_deref()
        .or(input.request.turn_context.root_task_id)
        .map(str::to_owned);
    let live_children = || -> io::Result<Vec<String>> {
        let records = registry.records_snapshot().map_err(io::Error::other)?;
        let now_ms = chrono::Utc::now().timestamp_millis();
        if let Some(task) = records.iter().find(|task| {
            task.task_type == orca_core::task_types::TaskType::Subagent
                && task.parent_task_id.as_deref() == owner.as_deref()
                // An in-flight tool also fences replay until its checkpoint.
                // Wait for its live worker before judging the terminal receipt.
                && child_execution_is_indeterminate(task, now_ms)
        }) {
            return Err(io::Error::other(format!(
                "child {} has indeterminate execution; its reservation is retained and queued siblings cannot be assumed runnable",
                task.id
            )));
        }
        Ok(records
            .iter()
            .filter(|task| {
                task.task_type == orca_core::task_types::TaskType::Subagent
                    && task.status.is_active()
                    && task.parent_task_id.as_deref() == owner.as_deref()
            })
            .map(|task| task.id.clone())
            .collect())
    };
    let children = live_children()?;
    if deliver_loop_notices(input, false)? {
        input.operation.refresh_child_budgets()?;
        return Ok(true);
    }
    let waited = !children.is_empty();
    if waited {
        if let Some(id) = input.request.turn_context.task_id.as_deref() {
            registry
                .set_pending_wait(
                    id,
                    Some(crate::tasks::PendingTaskWait {
                        tool_call_id: format!("finish-children:{id}"),
                        task_ids: children,
                        deadline_at_ms: i64::MAX,
                        any: true,
                        state_change: false,
                        baseline: Vec::new(),
                        result: None,
                        observed_shell_completions: Vec::new(),
                    }),
                )
                .map_err(io::Error::other)?;
            park_pending_task_wait(input)?;
        } else {
            // The root holds no child execution lease. Keeping its operation
            // alive also keeps the durable parent fence valid for queued work.
            let scope = registry.execution_scope(&input.policy.config.subagents.limits);
            let alarms = input
                .loop_state
                .runtime
                .extensions
                .extension_context()
                .stores()
                .thread_store()
                .get::<Arc<AlarmStore>>();
            loop {
                let still_live = live_children()?;
                if children.iter().any(|id| !still_live.contains(id)) {
                    break;
                }
                if input.loop_state.runtime.cancel.is_cancelled()
                    || input
                        .request
                        .turn_context
                        .steer_handle
                        .is_some_and(ThreadSteerHandle::has_pending)
                    || input.operation.sync_wall_time()?.is_err()
                    || alarms
                        .as_ref()
                        .is_some_and(|store| store.try_count_due_wake())
                {
                    break;
                }
                scope.stop_expired(chrono::Utc::now().timestamp_millis());
                scope.wait_for_capacity(
                    Some(input.loop_state.runtime.cancel),
                    std::time::Duration::from_millis(50),
                );
            }
        }
    }
    input.operation.refresh_child_budgets()?;
    let delivered_children = deliver_loop_notices(input, false)?;
    Ok(delivered_children || waited)
}

/// A wait owns no execution slot after its tool boundary is durably settled.
fn park_pending_task_wait<W: io::Write>(
    input: &mut RuntimeTurnLoopInput<'_, '_, W>,
) -> io::Result<()> {
    let Some(task_id) = input.request.turn_context.task_id.as_deref() else {
        return Ok(());
    };
    let registry = input.loop_state.runtime.task_registry;
    let Some(mut wait) = registry.get(task_id).and_then(|record| record.pending_wait) else {
        return Ok(());
    };
    if conversation_has_open_tool_calls(input.prepared_conversation.checkpoint_parts().0) {
        return Ok(());
    }
    emit_safe_child_checkpoint(
        input.prepared_conversation,
        input.operation.controller.usage(),
    )?;
    registry.requeue_for_resume(task_id, crate::task_view::WaitReason::Dependency);
    let scope = registry.execution_scope(&input.policy.config.subagents.limits);
    if wait.result.is_none() {
        let (observations, reason) = loop {
            let observations: Vec<_> = wait
                .task_ids
                .iter()
                .map(|id| crate::task_view::TaskView::lookup(registry, id))
                .collect();
            let terminals: Vec<_> = observations
                .iter()
                .map(|view| view.as_ref().is_some_and(|view| view.is_terminal()))
                .collect();
            let completed = if wait.any {
                terminals.iter().any(|value| *value)
            } else {
                terminals.iter().all(|value| *value)
            };
            let changed = wait.state_change
                && wait
                    .task_ids
                    .iter()
                    .zip(&wait.baseline)
                    .any(|(id, before)| {
                        registry
                            .get(id)
                            .is_none_or(|record| record.publication_revision != *before)
                    });
            let now = chrono::Utc::now().timestamp_millis();
            if registry.deadline_expired(task_id) {
                let _ = registry.request_stop_tree(task_id);
            }
            let reason = if input.loop_state.runtime.cancel.is_cancelled()
                || registry.is_cancelled(task_id)
            {
                Some("wait_cancelled")
            } else if observations.iter().any(Option::is_none) {
                Some("target_unavailable")
            } else if completed {
                Some("target_reached_terminal")
            } else if changed {
                Some("state_changed")
            } else if input
                .request
                .turn_context
                .steer_handle
                .is_some_and(ThreadSteerHandle::has_pending)
            {
                Some("steer_pending")
            } else if now >= wait.deadline_at_ms {
                Some("wait_elapsed")
            } else {
                None
            };
            if let Some(reason) = reason {
                break (observations, reason);
            }
            scope.wait_for_capacity(
                Some(input.loop_state.runtime.cancel),
                std::time::Duration::from_millis(50),
            );
        };
        wait.observed_shell_completions = observations
            .iter()
            .flatten()
            .filter(|view| {
                view.task_type == orca_core::task_types::TaskType::Shell && view.is_terminal()
            })
            .map(|view| view.task_id.clone())
            .collect();
        wait.result = Some(format!(
            "[Task wait result id={}] {}",
            wait.tool_call_id,
            serde_json::json!({"return_reason": reason, "tasks": observations.into_iter()
            .map(|view| view.map(|view| view.to_json())).collect::<Vec<_>>() })
        ));
        registry
            .set_pending_wait(task_id, Some(wait.clone()))
            .map_err(io::Error::other)?;
    }
    // Persist the exact observation before delivery, so replay cannot change
    // timing fields and inject a second copy after a crash before acknowledgement.
    registry.requeue_for_resume(task_id, crate::task_view::WaitReason::ExecutionCapacity);
    while !input.loop_state.runtime.cancel.is_cancelled() && !registry.is_cancelled(task_id) {
        if scope.acquire(task_id, chrono::Utc::now().timestamp_millis())
            == crate::execution_scope::Admission::Started
        {
            break;
        }
        scope.wait_for_capacity(
            Some(input.loop_state.runtime.cancel),
            std::time::Duration::from_millis(50),
        );
    }
    let content = wait.result.expect("settled wait has a durable observation");
    let (conversation, mut writer) = input.prepared_conversation.parts_mut();
    let present = conversation.messages.iter().any(|message|
        matches!(message, orca_core::conversation::Message::System { content: text, .. } if text == &content));
    let _appended = match writer.as_deref_mut() {
        Some(writer) => writer.append_system_delivery_once(&content)?,
        None => !present,
    };
    if !present {
        conversation.add_system(content);
    }
    emit_safe_child_checkpoint(
        input.prepared_conversation,
        input.operation.controller.usage(),
    )?;
    if let Some(service) = terminal_service(input) {
        service.observe_completions(wait.observed_shell_completions);
    }
    registry
        .set_pending_wait(task_id, None)
        .map_err(io::Error::other)?;
    Ok(())
}

/// Emits a checkpoint only after one production child iteration has fully
/// settled. It reports this operation's current cumulative usage and derived
/// trustworthy tool boundary, performs no action without an observer, and
/// propagates validation or persistence failures as explicit I/O errors.
fn emit_safe_child_checkpoint(
    prepared_conversation: &RuntimePreparedConversation<'_>,
    usage: orca_core::budget::BudgetUsage,
) -> io::Result<()> {
    let (conversation, observer) = prepared_conversation.checkpoint_parts();
    checkpoint_child(conversation, observer, usage)
}

fn checkpoint_child(
    conversation: &Conversation,
    observer: Option<&dyn crate::child_agent_types::ChildAgentCheckpointSink>,
    usage: orca_core::budget::BudgetUsage,
) -> io::Result<()> {
    let Some(observer) = observer else {
        return Ok(());
    };
    let last_tool_boundary =
        try_last_settled_tool_boundary(conversation).map_err(child_checkpoint_error)?;
    observer
        .checkpoint(ChildAgentCheckpointObservation {
            conversation,
            turn: usage.turns,
            usage,
            last_tool_boundary,
        })
        .map_err(child_checkpoint_error)
}

fn child_checkpoint_error(error: crate::agent_continuation::AgentContinuationError) -> io::Error {
    io::Error::other(format!(
        "child checkpoint failed [{}]: {error}",
        error.contract_code()
    ))
}

impl<'a, 'runtime, W: io::Write> RuntimeAgentTurnLoopInput<'a, 'runtime, W> {
    fn into_turn_loop_input(self) -> RuntimeTurnLoopInput<'a, 'runtime, W> {
        RuntimeTurnLoopInput::new(
            self.actor,
            self.operation,
            self.provider_context,
            self.request,
            self.deps,
            self.output,
            self.prepared_conversation,
            self.loop_state,
            self.policy,
            self.workflow,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use orca_core::approval_types::ApprovalMode;
    use orca_core::config::{
        HistoryMode, OutputFormat, ProviderKind, RunConfig, ThemeName, ToolConfig, WorkflowConfig,
    };
    use orca_core::conversation::Conversation;
    use orca_core::event_sink::EventSink;
    use orca_core::external_config::ExternalToolConfig;
    use orca_core::hook_types::HookConfig;
    use orca_core::mcp_types::McpServerConfig;
    use orca_core::model::ModelSelection;
    use orca_core::provider_types::{ProviderResponse, ProviderStep};
    use orca_core::subagent_config::SubagentConfig;
    use orca_core::subagent_types::SubagentType;
    use orca_mcp::McpRegistry;

    use crate::cost::CostTracker;
    use crate::hooks::HookRunner;
    use crate::instructions::ProjectInstructions;
    use crate::lifecycle::{RuntimeSessionLifecycle, RuntimeTurnDeps, RuntimeTurnState};
    use crate::memory::MemoryBlock;
    use crate::runtime_conversation_bootstrap::{
        AgentConversationContext, RuntimeConversationBootstrapStep,
    };
    use crate::tasks::TaskRegistry;
    use crate::tool_execution::policy_for_tool_execution;

    #[test]
    fn a_failed_append_leaves_the_alarm_due() {
        let cwd = tempfile::tempdir().unwrap();
        let _home = crate::history::redirect_test_orca_home(cwd.path());
        let mut writer = crate::thread_store::SessionWriter::start(
            cwd.path(),
            "mock",
            None,
            "fail an alarm notice append",
        )
        .unwrap();
        let path = writer.path().to_path_buf();
        let store = AlarmStore::restore(Some(&path));
        let now = std::sync::Arc::new(std::sync::Mutex::new(0));
        let clock = now.clone();
        store.set_clock(Arc::new(move || *clock.lock().unwrap()));
        let alarm = store.set(60_000, "check CI").unwrap();
        let later = store.set(120_000, "check the release").unwrap();
        *now.lock().unwrap() = later.due_at_ms;
        let backup = path.with_extension("backup");
        std::fs::rename(&path, &backup).unwrap();
        std::fs::create_dir(&path).unwrap();

        let mut conversation = Conversation::new();
        let registry = TaskRegistry::new("failed-alarm-append".into());
        let result = deliver_boundary_notices(
            &mut conversation,
            Some(&mut writer),
            &registry,
            None,
            BoundaryNoticeSources {
                alarms: Some(&store),
                ..Default::default()
            },
            |_| Ok(()),
        );

        assert!(result.is_err());
        assert!(conversation.messages.is_empty());
        assert_eq!(store.due(), [alarm, later]);
    }

    #[test]
    fn settle_children_indeterminate_requires_a_live_lease_to_wait() {
        let registry = TaskRegistry::new("indeterminate-children".into());
        let limits = orca_core::subagent_config::SubagentLimits::default();
        for (expires, expected) in [(1001, false), (999, true), (1000, true)] {
            let id = registry
                .execution_scope(&limits)
                .submit_subagent("child".into(), None, None, 1)
                .unwrap()
                .task_id;
            let mut task = registry.get(&id).unwrap();
            task.status = orca_core::task_types::TaskStatus::Running;
            task.continuation_indeterminate = true;
            task.lease_owner = Some("worker".into());
            task.lease_expires_at_ms = Some(expires);
            assert_eq!(child_execution_is_indeterminate(&task, 1000), expected);
            task.lease_owner = None;
            assert!(child_execution_is_indeterminate(&task, 1000));
        }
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
            permission_rules: Default::default(),
            additional_working_directories: Vec::new(),
            budget: orca_core::config::BudgetConfig::default(),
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

    fn exercise_pending_wait(task_registry: &TaskRegistry, task_id: &str) {
        let config = config();
        let cwd = tempfile::tempdir().expect("cwd");
        let context_config = context::ContextConfig::for_model_with_runtime(
            Some(orca_core::model::FLASH_MODEL),
            &config.model_runtime,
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
        let instructions = ProjectInstructions::default();
        let memory = MemoryBlock::default();
        let mcp_registry = McpRegistry::default();
        let hooks = HookRunner::default();
        let policy = policy_for_tool_execution(&config);
        let subagent_type = SubagentType::General;
        let cancel = orca_core::cancel::CancelToken::new();
        let mut cost_tracker = CostTracker::new(None);
        let loop_state =
            RuntimeTurnState::new(&mut cost_tracker, &cancel, &task_registry).into_loop_state();
        let mut lifecycle = RuntimeSessionLifecycle::new("turn-loop-continuation");
        let mut actor = RuntimeTaskActor::new(&mut lifecycle);
        let mut events = EventFactory::new("turn-loop-continuation".to_string());
        let mut sink = EventSink::new(Vec::new(), OutputFormat::Jsonl);
        let mut conversation = Conversation::new();
        let mut prepared_conversation = RuntimeConversationBootstrapStep::new().prepare(
            AgentConversationContext::borrowed(&mut conversation, None, false),
            cwd.path(),
            "continue",
            0,
            &subagent_type,
            &instructions,
            &config,
            &memory,
            None,
        );
        let mut background_workflows = Vec::new();
        let mut input = RuntimeTurnLoopInput {
            actor: &mut actor,
            operation: &mut crate::operation_context::OperationContext::for_tests(
                orca_core::budget::BudgetSpec::default(),
                "turn-loop-input-test",
            ),
            provider_context: RuntimeTurnProviderContext::new(
                ProviderKind::DeepSeek,
                &context_config,
                &provider_config,
                &config.model,
            ),
            request: RuntimeTurnRequestContext::new(
                RuntimeTurnContext::new(cwd.path(), "wait", 1, true, &subagent_type)
                    .with_task_id(Some(task_id)),
            ),
            deps: RuntimeTurnDeps::new(&instructions, &memory, &mcp_registry, &hooks),
            output: RuntimeTurnOutputContext::new(&mut events, &mut sink),
            prepared_conversation: &mut prepared_conversation,
            loop_state,
            policy: RuntimeTurnPolicyContext::new(
                &config,
                AgentToolPolicyContext::unrestricted(),
                &policy,
            ),
            workflow: RuntimeTurnWorkflowContext::new(&mut background_workflows, None),
        };
        park_pending_task_wait(&mut input).unwrap();
        assert!(task_registry.get(task_id).unwrap().pending_wait.is_none());
        let transcript = input
            .prepared_conversation
            .checkpoint_parts()
            .0
            .messages
            .iter()
            .filter_map(|message| match message {
                orca_core::conversation::Message::System { content, .. } => Some(content.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            transcript.contains("target_reached_terminal"),
            "{transcript}"
        );
    }

    #[test]
    fn thirty_two_parent_loops_release_and_reacquire_leases_while_waiting() {
        let registry = TaskRegistry::new("model-wait-scope".into());
        let limits = orca_core::subagent_config::SubagentLimits::default();
        let parents: Vec<_> = (0..32)
            .map(|i| {
                registry
                    .execution_scope(&limits)
                    .submit_subagent(format!("parent-{i}"), None, None, 1)
                    .unwrap()
                    .task_id
            })
            .collect();
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(33));
        let (done, completed) = std::sync::mpsc::channel();
        let workers: Vec<_> = parents
            .into_iter()
            .map(|parent| {
                let registry = registry.clone();
                let barrier = barrier.clone();
                let done = done.clone();
                std::thread::spawn(move || {
                    let child = registry
                        .execution_scope(&limits)
                        .submit_subagent("child".into(), None, Some(parent.clone()), 2)
                        .unwrap();
                    assert_eq!(child.admission, crate::execution_scope::Admission::Queued);
                    let child_id = child.task_id.clone();
                    let child_registry = registry.clone();
                    registry
                        .scope_arbiter()
                        .enqueue(registry.clone(), child.task_id.clone(), limits, move || {
                            assert!(child_registry.execution_scope(&limits).running() <= 32);
                            child_registry
                                .complete_with_usage(&child_id, "done".into(), None)
                                .unwrap();
                        })
                        .unwrap();
                    registry
                        .set_pending_wait(
                            &parent,
                            Some(crate::tasks::PendingTaskWait {
                                tool_call_id: format!("wait-{parent}"),
                                task_ids: vec![child.task_id],
                                deadline_at_ms: chrono::Utc::now().timestamp_millis() + 10_000,
                                any: false,
                                state_change: false,
                                baseline: Vec::new(),
                                result: None,
                                observed_shell_completions: Vec::new(),
                            }),
                        )
                        .unwrap();
                    barrier.wait();
                    exercise_pending_wait(&registry, &parent);
                    assert_eq!(
                        registry.get(&parent).unwrap().status,
                        orca_core::task_types::TaskStatus::Running
                    );
                    assert!(registry.execution_scope(&limits).running() <= 32);
                    registry
                        .complete_with_usage(&parent, "integrated".into(), None)
                        .unwrap();
                    done.send(()).unwrap();
                })
            })
            .collect();
        barrier.wait();
        for _ in 0..32 {
            completed
                .recv_timeout(std::time::Duration::from_secs(15))
                .unwrap();
        }
        for worker in workers {
            worker.join().unwrap();
        }
        assert_eq!(registry.execution_scope(&limits).live(), 0);
    }

    #[test]
    fn a_turn_that_ended_on_its_own_continues_while_steer_input_is_pending() {
        use orca_core::budget::{BudgetUsage, FailureClass, OperationTerminal};

        let completed = OperationTerminal::Completed {
            usage: BudgetUsage::default(),
        };
        let steer = ThreadSteerHandle::default();
        assert!(!steer_awaits_answer(&completed, None));

        assert!(steer.push("one more thing"));
        let failed = OperationTerminal::Failed {
            class: FailureClass::Provider,
            message: "down".to_string(),
        };
        assert!(
            !steer_awaits_answer(&failed, Some(&steer)),
            "a failed turn ends; the operation requeues the steer instead"
        );
        assert!(steer_awaits_answer(&completed, Some(&steer)));
    }

    #[test]
    fn a_turn_that_ends_refuses_steer_input_until_the_next_generation() {
        use orca_core::budget::{BudgetUsage, OperationTerminal};

        let completed = OperationTerminal::Completed {
            usage: BudgetUsage::default(),
        };
        let steer = ThreadSteerHandle::default();
        assert!(!steer_awaits_answer(&completed, Some(&steer)));

        // Input that arrives after the turn decided to end would never reach
        // the model; the sender hears so instead of it running as a later turn.
        assert!(!steer.push("too late"));
        assert!(!steer.has_pending());

        steer.reopen();
        assert!(steer.push("for the next generation"));
        assert_eq!(steer.drain(), vec!["for the next generation".to_string()]);
    }

    #[test]
    fn turn_loop_input_passes_continuation_to_first_iteration_only() {
        let config = config();
        let cwd = tempfile::tempdir().expect("cwd");
        let context_config = context::ContextConfig::for_model_with_runtime(
            Some(orca_core::model::FLASH_MODEL),
            &config.model_runtime,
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
        let instructions = ProjectInstructions::default();
        let memory = MemoryBlock::default();
        let mcp_registry = McpRegistry::default();
        let hooks = HookRunner::default();
        let policy = policy_for_tool_execution(&config);
        let subagent_type = SubagentType::General;
        let cancel = orca_core::cancel::CancelToken::new();
        let task_registry = TaskRegistry::new("turn-loop-continuation".to_string());
        let mut cost_tracker = CostTracker::new(None);
        let loop_state =
            RuntimeTurnState::new(&mut cost_tracker, &cancel, &task_registry).into_loop_state();
        let mut lifecycle = RuntimeSessionLifecycle::new("turn-loop-continuation");
        let mut actor = RuntimeTaskActor::new(&mut lifecycle);
        let mut events = EventFactory::new("turn-loop-continuation".to_string());
        let mut sink = EventSink::new(Vec::new(), OutputFormat::Jsonl);
        let mut conversation = Conversation::new();
        let mut prepared_conversation = RuntimeConversationBootstrapStep::new().prepare(
            AgentConversationContext::borrowed(&mut conversation, None, false),
            cwd.path(),
            "continue",
            0,
            &subagent_type,
            &instructions,
            &config,
            &memory,
            None,
        );
        let mut background_workflows = Vec::new();
        let response = ProviderResponse {
            steps: vec![ProviderStep::MessageDelta("continued".to_string())],
            assistant_content: Some("continued".to_string()),
            assistant_reasoning: None,
            tool_calls: Vec::new(),
            usage: None,
        };
        let continuation = crate::background_turn::RuntimeTurnContinuation {
            response: crate::model_response::RuntimeModelResponse::new(
                response,
                orca_core::thread_identity::TurnId::new(),
            ),
            preapproved_tool_call_id: Some("tool-1".to_string()),
        };
        let mut input = RuntimeTurnLoopInput {
            actor: &mut actor,
            operation: &mut crate::operation_context::OperationContext::for_tests(
                orca_core::budget::BudgetSpec::default(),
                "turn-loop-input-test",
            ),
            provider_context: RuntimeTurnProviderContext::new(
                ProviderKind::DeepSeek,
                &context_config,
                &provider_config,
                &config.model,
            ),
            request: RuntimeTurnRequestContext::new(
                RuntimeTurnContext::new(cwd.path(), "continue", 0, true, &subagent_type)
                    .with_continuation(continuation),
            ),
            deps: RuntimeTurnDeps::new(&instructions, &memory, &mcp_registry, &hooks),
            output: RuntimeTurnOutputContext::new(&mut events, &mut sink),
            prepared_conversation: &mut prepared_conversation,
            loop_state,
            policy: RuntimeTurnPolicyContext::new(
                &config,
                AgentToolPolicyContext::unrestricted(),
                &policy,
            ),
            workflow: RuntimeTurnWorkflowContext::new(&mut background_workflows, None),
        };

        {
            let first_iteration = input.iteration_input(None);
            assert_eq!(
                first_iteration
                    .request
                    .turn_context
                    .continuation
                    .as_ref()
                    .and_then(|continuation| {
                        continuation.response.response.assistant_content.as_deref()
                    }),
                Some("continued")
            );
            assert_eq!(
                first_iteration
                    .request
                    .turn_context
                    .continuation
                    .as_ref()
                    .and_then(|continuation| continuation.preapproved_tool_call_id()),
                Some("tool-1")
            );
        }
        {
            let second_iteration = input.iteration_input(None);
            assert!(second_iteration.request.turn_context.continuation.is_none());
        }
    }
}
