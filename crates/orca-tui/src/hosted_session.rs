//! Stateless hosted session snapshot and history event shaping.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crossbeam_channel as mpsc;
use orca_core::approval_types::{ApprovalDecision, ApprovalResolution};
use orca_core::config::HistoryMode;
use orca_core::conversation::{Message, is_internal_image_analysis};
use orca_core::event_schema::{EventEnvelope, EventType};
use orca_core::plan_types::{PlanItem, PlanStatus};
use orca_mcp::{
    McpElicitationHandler, McpElicitationMode, McpElicitationRequest, McpElicitationResponse,
};
use orca_runtime::history;
use orca_runtime::lifecycle::{
    RuntimeApprovalHandler, RuntimePermissionRequestHandler, RuntimeUserInputHandler,
    RuntimeUserInputRequest,
};
use orca_runtime::protocol::{PermissionGrantScope, PermissionResponseDecision};
use orca_runtime::runtime_host::{
    PromptQueueInteractionHandlers, RuntimeThreadHandle, runtime_wake_for_prompt,
};
use orca_runtime::runtime_permission::{RuntimePermissionRequest, RuntimePermissionResponse};
use orca_runtime::schedules::delivery::PresentedDelivery;
use orca_runtime::surface::RuntimeSurfaceHostHandle;
use orca_runtime::{AlarmHold, AlarmsView};
use std::io;

use crate::attachment_routing::send_attached_event;
use crate::composer_images::ComposerImageState;
use crate::hosted_settings::settings_updated_from_surface;
use crate::operation_controller::TuiSurfaceTaskControl;
use crate::protocol::SessionAttachmentId;
use crate::protocol::{
    TuiEvent, TuiInteractionKind, TuiInteractionResponse, TuiMcpElicitationMode,
    TuiPermissionDecision,
};
use crate::state_reducer::{ALARM_LIMIT_NOTIFICATION, runtime_wake_message};
use crate::surface_actions::TuiSurfaceActions;
use crate::surface_projection::{SessionProjectionPresentation, SurfaceProjectionState};
use crate::transcript_state::ChatMessage;

struct QueueInteractionRoute {
    control: TuiSurfaceTaskControl,
    thread_id: String,
    sender: mpsc::Sender<TuiEvent>,
}

impl QueueInteractionRoute {
    fn await_interaction(
        &self,
        request_id: String,
        kind: TuiInteractionKind,
        event: impl FnOnce(crate::protocol::TuiInteractionKey) -> TuiEvent,
    ) -> io::Result<TuiInteractionResponse> {
        self.control
            .await_queue_interaction(&self.thread_id, &self.sender, request_id, kind, event)
    }
}

impl RuntimeApprovalHandler for QueueInteractionRoute {
    fn resolve_interactive(
        &self,
        approval: &orca_core::approval_types::ApprovalRequest,
        request: &orca_core::tool_types::ToolRequest,
    ) -> io::Result<ApprovalResolution> {
        let tool = approval
            .tool
            .as_deref()
            .unwrap_or_else(|| request.name.as_str())
            .to_string();
        let response =
            self.await_interaction(approval.id.clone(), TuiInteractionKind::Approval, |key| {
                TuiEvent::ApprovalNeeded {
                    key,
                    tool,
                    target: approval.target.clone().or_else(|| request.target.clone()),
                    preview: approval
                        .preview
                        .clone()
                        .or_else(|| Some(approval.description.clone())),
                }
            })?;
        match response {
            TuiInteractionResponse::Approval(approved) => Ok(ApprovalResolution {
                id: approval.id.clone(),
                decision: if approved {
                    ApprovalDecision::Allow
                } else {
                    ApprovalDecision::Deny
                },
                reason: if approved {
                    "approved in TUI".to_string()
                } else {
                    "denied in TUI".to_string()
                },
            }),
            _ => Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "queued approval response kind did not match the request",
            )),
        }
    }
}

impl RuntimePermissionRequestHandler for QueueInteractionRoute {
    fn request_permissions(
        &self,
        request: &RuntimePermissionRequest,
    ) -> io::Result<RuntimePermissionResponse> {
        let response =
            self.await_interaction(request.id.clone(), TuiInteractionKind::Permission, |key| {
                TuiEvent::PermissionApprovalNeeded {
                    key,
                    tool: request.id.clone(),
                    target: None,
                    preview: request.reason.clone(),
                    permission_kind: permission_kind(request),
                }
            })?;
        let decision = match response {
            TuiInteractionResponse::Permission(decision) => decision,
            _ => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "queued permission response kind did not match the request",
                ));
            }
        };
        let (decision, scope) = match decision {
            TuiPermissionDecision::AllowOnce => (
                PermissionResponseDecision::Allow,
                PermissionGrantScope::Turn,
            ),
            TuiPermissionDecision::AllowSession => (
                PermissionResponseDecision::Allow,
                PermissionGrantScope::Session,
            ),
            TuiPermissionDecision::Deny => {
                (PermissionResponseDecision::Deny, PermissionGrantScope::Turn)
            }
        };
        Ok(RuntimePermissionResponse {
            decision,
            scope,
            permissions: request.permissions.clone(),
            strict_auto_review: false,
        })
    }
}

impl RuntimeUserInputHandler for QueueInteractionRoute {
    fn request_user_input(
        &self,
        request: &RuntimeUserInputRequest,
    ) -> io::Result<Option<orca_runtime::lifecycle::RuntimeUserInputResponse>> {
        let response =
            self.await_interaction(request.id.clone(), TuiInteractionKind::UserInput, |key| {
                TuiEvent::UserInputRequested {
                    key,
                    questionnaire: crate::protocol::TuiUserInputQuestionnaire {
                        questions: request
                            .questions
                            .iter()
                            .map(|question| crate::protocol::TuiUserInputQuestion {
                                id: question.id.clone(),
                                header: question.header.clone(),
                                question: question.question.clone(),
                                options: question
                                    .options
                                    .iter()
                                    .map(|option| crate::protocol::TuiUserInputOption {
                                        label: option.label.clone(),
                                        description: option.description.clone(),
                                        preview: option.preview.clone(),
                                    })
                                    .collect(),
                                multi_select: question.multi_select,
                            })
                            .collect(),
                    },
                }
            })?;
        match response {
            TuiInteractionResponse::UserQuestionnaire(
                crate::protocol::TuiUserInputResponse::Submitted { answers },
            ) => Ok(Some(
                orca_runtime::lifecycle::RuntimeUserInputResponse::Submitted {
                    answers: answers
                        .into_iter()
                        .map(|answer| orca_runtime::lifecycle::RuntimeUserInputAnswer {
                            question_id: answer.question_id,
                            answers: answer.answers,
                        })
                        .collect(),
                },
            )),
            TuiInteractionResponse::UserQuestionnaire(
                crate::protocol::TuiUserInputResponse::Chat { message },
            ) => Ok(Some(
                orca_runtime::lifecycle::RuntimeUserInputResponse::Chat { message },
            )),
            TuiInteractionResponse::UserQuestionnaire(
                crate::protocol::TuiUserInputResponse::Cancelled,
            ) => Ok(None),
            TuiInteractionResponse::UserInput(message) => Ok(Some(
                orca_runtime::lifecycle::RuntimeUserInputResponse::Chat { message },
            )),
            _ => Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "queued user-input response kind did not match the request",
            )),
        }
    }
}

impl McpElicitationHandler for QueueInteractionRoute {
    fn handle_elicitation(
        &self,
        request: McpElicitationRequest,
    ) -> Result<McpElicitationResponse, String> {
        let mode = match request.mode {
            McpElicitationMode::Form => TuiMcpElicitationMode::Form,
            McpElicitationMode::Url => TuiMcpElicitationMode::Url,
        };
        let response = self
            .await_interaction(
                request.id.clone(),
                TuiInteractionKind::McpElicitation,
                |key| TuiEvent::McpElicitationRequested {
                    key,
                    server_name: request.server_name.clone(),
                    mode,
                    message: request.message.clone(),
                    url: request.url.clone(),
                    requested_schema_json: request.requested_schema.as_ref().map(|value| {
                        serde_json::to_string(value).expect("MCP schema is serializable")
                    }),
                },
            )
            .map_err(|error| error.to_string())?;
        match response {
            TuiInteractionResponse::McpElicitation {
                accepted: true,
                content_json,
            } => {
                let content = serde_json::from_str(content_json.as_deref().unwrap_or("{}"))
                    .map_err(|error| format!("invalid queued MCP elicitation content: {error}"))?;
                Ok(McpElicitationResponse::accept(content))
            }
            TuiInteractionResponse::McpElicitation {
                accepted: false, ..
            } => Ok(McpElicitationResponse::decline()),
            _ => Err("queued MCP elicitation response kind did not match the request".to_string()),
        }
    }
}

fn permission_kind(
    request: &RuntimePermissionRequest,
) -> orca_runtime::runtime_permission::RuntimePermissionRequestKind {
    if request
        .permissions
        .network
        .as_ref()
        .is_some_and(|network| network.enabled == Some(true) || !network.domains.is_empty())
    {
        return orca_runtime::runtime_permission::RuntimePermissionRequestKind::NetworkBlock;
    }
    orca_runtime::runtime_permission::RuntimePermissionRequestKind::CapabilityBoundary
}

/// The script of a `run_script` request, to follow the request's own event.
fn runtime_event_script(event: &EventEnvelope) -> Option<TuiEvent> {
    if event.event_type != EventType::ToolCallRequested {
        return None;
    }
    let string = |key: &str| event.payload.get(key).and_then(|value| value.as_str());
    if string("name")? != crate::script_run::SCRIPT_TOOL {
        return None;
    }
    Some(TuiEvent::ToolScript {
        id: string("id")?.to_string(),
        script: crate::script_run::script_from_arguments(string("raw_arguments")?)?,
    })
}

fn runtime_event_to_tui(event: &EventEnvelope) -> Option<TuiEvent> {
    let string = |key: &str| event.payload.get(key).and_then(|value| value.as_str());
    match event.event_type {
        EventType::TurnStarted => Some(match string("turn_id") {
            Some(turn_id) => TuiEvent::RuntimeTurnStarted {
                turn_id: turn_id.to_string(),
                wake: string("prompt").and_then(runtime_wake_for_prompt),
            },
            None => TuiEvent::TurnStarted {
                started_at_ms: None,
                turn: event
                    .payload
                    .get("turn")
                    .and_then(|value| value.as_u64())
                    .unwrap_or_default() as u32,
                task: None,
            },
        }),
        EventType::AssistantReasoningDelta => {
            Some(TuiEvent::ReasoningDelta(string("text")?.to_string()))
        }
        EventType::AssistantMessageDelta => {
            Some(TuiEvent::MessageDelta(string("text")?.to_string()))
        }
        EventType::ContextCompactionStarted => Some(TuiEvent::CompactionStarted),
        EventType::ContextCompacted => Some(TuiEvent::Compacted {
            before_messages: event
                .payload
                .get("before_messages")
                .and_then(|value| value.as_u64())
                .unwrap_or_default() as usize,
            after_messages: event
                .payload
                .get("after_messages")
                .and_then(|value| value.as_u64())
                .unwrap_or_default() as usize,
            reason: string("reason").unwrap_or_default().to_string(),
            strategy: string("strategy").unwrap_or_default().to_string(),
            collapsed_messages: event
                .payload
                .get("collapsed_messages")
                .and_then(|value| value.as_u64())
                .unwrap_or_default() as usize,
            status_text: string("status_text").unwrap_or_default().to_string(),
        }),
        EventType::ModelResponseCompleted => serde_json::from_value::<
            orca_core::thread_item_projection::CompletedModelResponse,
        >(event.payload.clone())
        .ok()
        .map(|response| {
            TuiEvent::AssistantResponseCompleted(
                response.assistant_content,
                response.assistant_reasoning,
            )
        }),
        EventType::ToolCallProgress => Some(TuiEvent::ToolCallProgress {
            id: string("id")?.to_string(),
            name: string("name").map(str::to_string),
            arguments_bytes: event
                .payload
                .get("arguments_bytes")
                .and_then(|value| value.as_u64())
                .unwrap_or_default() as usize,
        }),
        EventType::ToolOutputDelta => Some(TuiEvent::ToolOutputDelta {
            id: string("id")?.to_string(),
            chunk: string("chunk")?.to_string(),
        }),
        EventType::ToolCallRequested => {
            let name = string("name")?;
            let target = string("raw_arguments")
                .and_then(|arguments| alarm_or_schedule_row_target(name, arguments))
                .or_else(|| string("target").map(str::to_string));
            Some(TuiEvent::ToolRequested {
                id: string("id")?.to_string(),
                name: name.to_string(),
                target,
            })
        }
        EventType::ToolCallCompleted => Some(TuiEvent::ToolCompleted {
            id: string("id")?.to_string(),
            name: string("name")?.to_string(),
            status: string("status").unwrap_or("completed").to_string(),
            output: string("output")
                .or_else(|| string("error"))
                .unwrap_or_default()
                .to_string(),
            diff: string("diff").map(str::to_string),
            kind: string("kind").map(str::to_string),
        }),
        // Subagent presentation is reduced once through the runtime surface and
        // reaches the TUI as SurfaceProjectionSynced. Mapping these raw events
        // would create a second ordering domain for the same dock state.
        EventType::SubagentStarted | EventType::SubagentProgress | EventType::SubagentCompleted => {
            None
        }
        EventType::WorkflowTasksUpdated | EventType::TaskStatusUpdated => None,
        EventType::PlanUpdated => serde_json::from_value(event.payload.clone()).ok().map(
            |plan: orca_core::plan_types::UpdatePlanArgs| TuiEvent::PlanUpdated {
                explanation: plan.explanation,
                plan: plan.plan,
            },
        ),
        EventType::SessionCompleted => Some(TuiEvent::SessionCompleted {
            status: string("status").unwrap_or("failed").to_string(),
        }),
        EventType::Error => Some(TuiEvent::Error(
            string("message")
                .unwrap_or("runtime operation failed")
                .to_string(),
        )),
        _ => None,
    }
}

const WATCH_POLL_INTERVAL: Duration = Duration::from_millis(20);

fn start_prompt_queue_watcher(
    mut queue_updates: tokio::sync::watch::Receiver<
        orca_runtime::prompt_queue::PromptQueueSnapshot,
    >,
    event_sink: Arc<Mutex<Option<mpsc::Sender<TuiEvent>>>>,
    stop: Arc<std::sync::atomic::AtomicBool>,
    spawn: impl FnOnce(Box<dyn FnOnce() + Send>) -> std::io::Result<()>,
) {
    let watcher_event_sink = event_sink.clone();
    let watcher_stop = stop.clone();
    let watcher = Box::new(move || {
        while !watcher_stop.load(std::sync::atomic::Ordering::Acquire) {
            match queue_updates.has_changed() {
                Ok(true) => {
                    let snapshot = queue_updates.borrow_and_update().clone();
                    let queue_events = watcher_event_sink
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .clone();
                    if let Some(queue_events) = queue_events
                        && queue_events
                            .send(TuiEvent::PromptQueueUpdated(snapshot))
                            .is_err()
                    {
                        watcher_stop.store(true, std::sync::atomic::Ordering::Release);
                        break;
                    }
                }
                Ok(false) => std::thread::sleep(WATCH_POLL_INTERVAL),
                Err(_) => break,
            }
        }
    });
    if let Err(error) = spawn(watcher) {
        stop.store(true, std::sync::atomic::Ordering::Release);
        if let Some(event_tx) = event_sink
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
        {
            let _ = event_tx.send(TuiEvent::Error(format!(
                "failed to start prompt queue watcher: {error}"
            )));
        }
    }
}

fn start_alarms_watcher(
    mut updates: tokio::sync::watch::Receiver<AlarmsView>,
    event_sink: Arc<Mutex<Option<mpsc::Sender<TuiEvent>>>>,
    stop: Arc<AtomicBool>,
    notify: impl Fn(&str, &str) + Send + 'static,
    spawn: impl FnOnce(Box<dyn FnOnce() + Send>) -> io::Result<()>,
) {
    let first = updates.borrow_and_update().clone();
    let mut previous_hold = first.hold;
    let attached_sender = |sink: &Mutex<Option<mpsc::Sender<TuiEvent>>>, stop: &AtomicBool| {
        let sender = sink.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        // The stop token is set before the shared sink is rebound.
        if stop.load(Ordering::Acquire) {
            None
        } else {
            sender.clone()
        }
    };
    if let Some(sender) = attached_sender(&event_sink, &stop)
        && sender.send(TuiEvent::AlarmsUpdated(Some(first))).is_err()
    {
        stop.store(true, Ordering::Release);
        return;
    }
    let watcher_sink = event_sink.clone();
    let watcher_stop = stop.clone();
    let watcher = Box::new(move || {
        while !watcher_stop.load(Ordering::Acquire) {
            match updates.has_changed() {
                Ok(true) => {
                    let view = updates.borrow_and_update().clone();
                    let limit_reached =
                        view.hold == Some(AlarmHold::Limit) && previous_hold != view.hold;
                    previous_hold = view.hold;
                    if let Some(sender) = attached_sender(&watcher_sink, &watcher_stop) {
                        let projection = sender.send(TuiEvent::AlarmsUpdated(Some(view)));
                        if projection.is_err()
                            || (limit_reached && sender.send(TuiEvent::AlarmLimitReached).is_err())
                        {
                            watcher_stop.store(true, Ordering::Release);
                            break;
                        }
                    }
                    if limit_reached && !watcher_stop.load(Ordering::Acquire) {
                        notify("Orca", ALARM_LIMIT_NOTIFICATION);
                    }
                }
                Ok(false) => {}
                Err(_) => break,
            }
            std::thread::sleep(WATCH_POLL_INTERVAL);
        }
    });
    if let Err(error) = spawn(watcher)
        && let Some(sender) = attached_sender(&event_sink, &stop)
    {
        stop.store(true, Ordering::Release);
        let _ = sender.send(TuiEvent::Error(format!(
            "failed to start alarms watcher: {error}"
        )));
    }
}

#[cfg(test)]
#[test]
fn recurring_schedule_watcher_projects_initial_and_changed_views() {
    let store = orca_runtime::schedules::ScheduleStore::restore(None, None);
    let (sender, events) = mpsc::unbounded();
    let stop = Arc::new(AtomicBool::new(false));
    let mut worker = None;
    start_schedules_watcher(
        store.subscribe(),
        Arc::new(Mutex::new(Some(sender))),
        stop.clone(),
        |watcher| {
            worker = Some(std::thread::spawn(watcher));
            Ok(())
        },
    );
    let expect = |view| {
        assert!(
            matches!(events.recv_timeout(Duration::from_secs(2)).unwrap(), TuiEvent::SchedulesUpdated(Some(actual)) if actual == view)
        )
    };
    expect(store.view());
    crate::surfaces::schedule::tests::create_task(&store, "Daily digest", 10);
    expect(store.view());
    stop.store(true, Ordering::Release);
    worker.unwrap().join().unwrap();
}

fn start_schedules_watcher(
    mut updates: tokio::sync::watch::Receiver<orca_runtime::schedules::SchedulesView>,
    event_sink: Arc<Mutex<Option<mpsc::Sender<TuiEvent>>>>,
    stop: Arc<AtomicBool>,
    spawn: impl FnOnce(Box<dyn FnOnce() + Send>) -> io::Result<()>,
) {
    let send = |sink: &Mutex<Option<mpsc::Sender<TuiEvent>>>, stop: &AtomicBool, event| {
        let sender = sink.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        if !stop.load(Ordering::Acquire)
            && let Some(sender) = sender.as_ref()
            && sender.send(event).is_err()
        {
            stop.store(true, Ordering::Release);
        }
    };
    let initial = updates.borrow_and_update().clone();
    send(
        &event_sink,
        &stop,
        TuiEvent::SchedulesUpdated(Some(initial)),
    );
    if stop.load(Ordering::Acquire) {
        return;
    }
    let watcher_sink = event_sink.clone();
    let watcher_stop = stop.clone();
    if let Err(error) = spawn(Box::new(move || {
        while !watcher_stop.load(Ordering::Acquire) {
            match updates.has_changed() {
                Ok(true) => send(
                    &watcher_sink,
                    &watcher_stop,
                    TuiEvent::SchedulesUpdated(Some(updates.borrow_and_update().clone())),
                ),
                Ok(false) => {}
                Err(_) => break,
            }
            std::thread::sleep(WATCH_POLL_INTERVAL);
        }
    })) {
        send(
            &event_sink,
            &stop,
            TuiEvent::Error(format!("failed to start schedules watcher: {error}")),
        );
    }
}

fn start_deliveries_watcher(
    mut updates: tokio::sync::watch::Receiver<Arc<[PresentedDelivery]>>,
    control: TuiSurfaceTaskControl,
    stop: Arc<AtomicBool>,
) -> io::Result<std::thread::JoinHandle<()>> {
    std::thread::Builder::new()
        .name("orca-tui-deliveries".into())
        .spawn(move || {
            while !stop.load(Ordering::Acquire) {
                let deliveries = updates.borrow_and_update().clone();
                if !control.hand_off_deliveries(&stop, &deliveries) {
                    return;
                }
                loop {
                    match updates.has_changed() {
                        Ok(true) => break,
                        Ok(false) if !stop.load(Ordering::Acquire) => {
                            std::thread::sleep(WATCH_POLL_INTERVAL);
                        }
                        _ => return,
                    }
                }
            }
        })
}

pub(crate) fn announce_runtime_ready(
    thread: &RuntimeThreadHandle,
    event_tx: &mpsc::Sender<TuiEvent>,
    control: &TuiSurfaceTaskControl,
) {
    let watcher_stop = control.bind_prompt_queue_runtime(thread.clone(), event_tx);
    // `/mcp` acts on the thread's servers from now on, so the MCP servers
    // that started with the TUI, should the thread have taken them, are its
    // own: no moment comes between when neither has them.
    control.hand_over_prestart_mcp(thread);
    let route = Arc::new(QueueInteractionRoute {
        control: control.clone(),
        thread_id: thread.thread_id().to_owned(),
        sender: event_tx.clone(),
    });
    thread.set_prompt_queue_interaction_handlers(PromptQueueInteractionHandlers {
        approval: Some(route.clone()),
        permission: Some(route.clone()),
        user_input: Some(route.clone()),
        mcp_elicitation: Some(route),
    });
    observe_prompt_queue(thread, event_tx, control);
    let _ = event_tx.send(TuiEvent::MentionRuntimeReady(thread.typed_surface()));
    if let Ok(snapshot) = thread.prompt_queue(orca_runtime::prompt_queue::PromptQueueAction::List) {
        let _ = event_tx.send(TuiEvent::PromptQueueUpdated(snapshot));
    }
    if let (Some(stop), Some(updates)) = (&watcher_stop, thread.subscribe_deliveries())
        && let Err(error) = start_deliveries_watcher(updates, control.clone(), stop.clone())
    {
        let _ = event_tx.send(TuiEvent::Error(format!(
            "failed to start deliveries watcher: {error}"
        )));
    }
    if let (Some(stop), Some(updates)) = (&watcher_stop, thread.subscribe_alarms()) {
        let notification_control = control.clone();
        start_alarms_watcher(
            updates,
            control.prompt_queue_event_sender(),
            stop.clone(),
            move |title, message| {
                if notification_control.desktop_notifications_enabled() {
                    let _ = orca_runtime::notify::notify(title, message);
                }
            },
            |watcher| {
                std::thread::Builder::new()
                    .name("orca-tui-alarms".to_string())
                    .spawn(watcher)
                    .map(|_| ())
            },
        );
    } else {
        let _ = event_tx.send(TuiEvent::AlarmsUpdated(
            thread.alarms().map(|store| store.view()),
        ));
    }
    if let (Some(stop), Some(updates)) = (&watcher_stop, thread.subscribe_schedules()) {
        start_schedules_watcher(
            updates,
            control.prompt_queue_event_sender(),
            stop.clone(),
            |watcher| {
                std::thread::Builder::new()
                    .name("orca-tui-schedules".into())
                    .spawn(watcher)
                    .map(|_| ())
            },
        );
    } else {
        let _ = event_tx.send(TuiEvent::SchedulesUpdated(
            thread.schedules().map(|store| store.view()),
        ));
    }
    if let Some(watcher_stop) = watcher_stop {
        start_prompt_queue_watcher(
            thread.subscribe_prompt_queue(),
            control.prompt_queue_event_sender(),
            watcher_stop,
            |watcher| {
                std::thread::Builder::new()
                    .name("orca-tui-prompt-queue".to_string())
                    .spawn(watcher)
                    .map(|_| ())
            },
        );
    }
    let actions = TuiSurfaceActions::new(thread.typed_surface());
    match actions.read_snapshot() {
        Ok(snapshot) => {
            match settings_updated_from_surface(&snapshot.settings.effective) {
                Ok(event) => {
                    let _ = event_tx.send(event);
                }
                Err(error) => {
                    let _ = event_tx.send(TuiEvent::OperationRejected(error));
                }
            }
            let _ = event_tx.send(TuiEvent::SurfaceProjectionSynced(Box::new(
                SurfaceProjectionState::from_surface_snapshot(&snapshot)
                    .with_local_mcp_configs(&thread.mcp_registry()),
            )));
            for warning in thread.startup_warnings() {
                let _ = event_tx.send(TuiEvent::StartupWarning(warning.clone()));
            }
            // The MCP servers' warnings come once none is still connecting:
            // those their startup left, however often the thread is shown
            // again.
            let mcp_warnings_tx = event_tx.clone();
            thread.on_mcp_warnings(move |warnings| {
                for warning in warnings {
                    let _ = mcp_warnings_tx.send(TuiEvent::StartupWarning(warning));
                }
            });
        }
        Err(error) => {
            let _ = event_tx.send(TuiEvent::Error(format!(
                "failed to project the active conversation: {error}"
            )));
        }
    }
}

fn observe_prompt_queue(
    thread: &RuntimeThreadHandle,
    event_tx: &mpsc::Sender<TuiEvent>,
    control: &TuiSurfaceTaskControl,
) {
    let runtime_events = event_tx.clone();
    let raw: Arc<dyn orca_core::event_sink::EventObserver> =
        Arc::new(move |event: &EventEnvelope| {
            if let Some(projected) = runtime_event_to_tui(event) {
                let _ = runtime_events.send(projected);
                if event.event_type == EventType::ModelResponseCompleted
                    && let Some(reason) = event.payload.get("cut_short")
                    && let Ok(reason) = serde_json::from_value(reason.clone())
                {
                    let _ = runtime_events.send(TuiEvent::AssistantReplyKept(reason));
                }
                if let Some(script) = runtime_event_script(event) {
                    let _ = runtime_events.send(script);
                }
            }
            Ok(())
        });
    let (send, follows) = std::sync::mpsc::channel();
    let relay = event_tx.clone();
    let control = control.clone();
    let owner = thread.clone();
    match std::thread::Builder::new()
        .name("orca-tui-queue-presentation".into())
        .spawn(move || {
            let errors = relay.clone();
            dispatch_queue_follows(
                follows,
                move |follow| {
                    if let Err(error) = crate::surface_client::follow_queue_operation(
                        follow, &owner, &control, &relay,
                    ) {
                        let _ = relay.send(TuiEvent::Error(error.to_string()));
                    }
                },
                &errors,
            );
        }) {
        Ok(_) => thread.set_prompt_queue_surface_observer(raw, send),
        Err(error) => {
            let _ = event_tx.send(TuiEvent::Error(format!(
                "cannot follow queued operations: {error}"
            )));
        }
    }
}

pub(crate) fn dispatch_queue_follows(
    follows: std::sync::mpsc::Receiver<orca_runtime::runtime_host::QueueSurfaceFollow>,
    run: impl Fn(orca_runtime::runtime_host::QueueSurfaceFollow) + Clone + Send + 'static,
    errors: &mpsc::Sender<TuiEvent>,
) {
    for follow in follows {
        let run = run.clone();
        if let Err(error) = std::thread::Builder::new()
            .name("orca-tui-follow-operation".into())
            .spawn(move || run(follow))
        {
            let _ = errors.send(TuiEvent::Error(error.to_string()));
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) enum HistoryTarget {
    Conversation,
    Side,
}

pub(crate) fn read_hosted_projection_batch(
    thread: &RuntimeThreadHandle,
    target: HistoryTarget,
) -> Result<(SurfaceProjectionState, HostedConversation), String> {
    TuiSurfaceActions::new(thread.typed_surface())
        .read_snapshot()
        .map(|snapshot| hosted_projection_batch_from_snapshot(thread, &snapshot, target))
        .map_err(|error| error.to_string())
}

pub(crate) fn hosted_projection_batch_from_snapshot(
    thread: &RuntimeThreadHandle,
    snapshot: &orca_runtime::surface::SurfaceSnapshot,
    target: HistoryTarget,
) -> (SurfaceProjectionState, HostedConversation) {
    let projection = SurfaceProjectionState::from_surface_snapshot(snapshot)
        .with_local_mcp_configs(&thread.mcp_registry());
    let mut conversation = HostedConversation::from_snapshot(snapshot, target, &projection);
    if let Some(session_id) = thread.session_id()
        && let Ok(transcript) = load_saved_history_fallback(session_id)
    {
        conversation.messages = match target {
            HistoryTarget::Conversation
                if snapshot.items.is_empty() && !transcript.deliveries.is_empty() =>
            {
                let mut rows = HistoryReplay::default().convert_transcript(
                    transcript.messages,
                    transcript
                        .deliveries
                        .into_iter()
                        .map(|entry| (entry.message, entry.delivery)),
                );
                rows.extend(conversation.messages);
                rows
            }
            HistoryTarget::Conversation => {
                project_saved_deliveries(snapshot, conversation.messages, &transcript)
            }
            HistoryTarget::Side => {
                attach_history_images(conversation.messages, &transcript.messages)
            }
        };
    } else if matches!(target, HistoryTarget::Conversation)
        && thread.session_id().is_none()
        && let Some(feed) = thread.subscribe_deliveries()
    {
        let deliveries = feed.borrow();
        if !deliveries.is_empty() {
            conversation.messages = place_deliveries(
                snapshot,
                deliveries.iter().map(|delivery| (delivery, None, 0)),
            );
        }
    }
    if let Some(message) = crate::surface_projection::latest_terminal_message(snapshot) {
        conversation.messages.push(message);
    }
    (projection, conversation)
}

pub(crate) struct HostedConversation {
    pub(crate) agent_lines: crate::subagent_lines::AnnouncedAgentLines,
    pub(crate) messages: Vec<ChatMessage>,
    pub(crate) plan: Option<(Option<String>, Vec<PlanItem>)>,
}

impl HostedConversation {
    pub(crate) fn from_snapshot(
        snapshot: &orca_runtime::surface::SurfaceSnapshot,
        target: HistoryTarget,
        projection: &SurfaceProjectionState,
    ) -> Self {
        let (messages, agent_lines) = match target {
            HistoryTarget::Conversation => (
                crate::surface_projection::history_messages_from_surface_snapshot(snapshot),
                crate::subagent_lines::AnnouncedAgentLines::from_tasks(&projection.workflow_tasks),
            ),
            HistoryTarget::Side => (
                crate::surface_projection::history_messages_from_surface_items(
                    &snapshot.items,
                    &snapshot.tools,
                ),
                Default::default(),
            ),
        };
        Self {
            messages,
            plan: snapshot_plan(snapshot),
            agent_lines,
        }
    }

    pub(crate) fn into_event(self, label: Option<&str>) -> TuiEvent {
        let Self {
            messages,
            plan,
            agent_lines,
        } = self;
        match label {
            Some(label) => TuiEvent::HistoryLoaded {
                agent_lines,
                messages,
                plan: None,
                label: label.to_owned(),
            },
            None => TuiEvent::ConversationReprojected {
                agent_lines,
                messages,
                plan,
            },
        }
    }
}

pub(crate) fn project_hosted_thread_attached(
    projection: SurfaceProjectionState,
    conversation: HostedConversation,
    label: Option<&str>,
    attachment: SessionAttachmentId,
    root_event_tx: &mpsc::Sender<TuiEvent>,
) -> Result<(), String> {
    send_attached_event(
        root_event_tx,
        attachment,
        TuiEvent::SessionProjectionReset(Box::new(projection)),
    )
    .map_err(|error| error.to_string())?;
    send_attached_event(root_event_tx, attachment, conversation.into_event(label))
        .map_err(|error| error.to_string())
}

fn snapshot_plan(
    snapshot: &orca_runtime::surface::SurfaceSnapshot,
) -> Option<(Option<String>, Vec<PlanItem>)> {
    if snapshot.plan.items.is_empty() && snapshot.plan.explanation.is_none() {
        None
    } else {
        Some((
            snapshot
                .plan
                .explanation
                .as_ref()
                .map(|text| text.as_str().to_string()),
            snapshot
                .plan
                .items
                .iter()
                .map(|item| PlanItem {
                    step: item.step.as_str().to_string(),
                    status: match item.status {
                        orca_runtime::surface::SurfacePlanStatus::Pending => PlanStatus::Pending,
                        orca_runtime::surface::SurfacePlanStatus::InProgress => {
                            PlanStatus::InProgress
                        }
                        orca_runtime::surface::SurfacePlanStatus::Completed => {
                            PlanStatus::Completed
                        }
                    },
                })
                .collect(),
        ))
    }
}

pub(crate) fn emit_typed_history_snapshot(
    thread: &RuntimeThreadHandle,
    mode: &HistoryMode,
    session_presentation: Option<SessionProjectionPresentation>,
    event_tx: &mpsc::Sender<TuiEvent>,
) -> Result<(), String> {
    let actions = TuiSurfaceActions::new(thread.typed_surface());
    let snapshot = actions.read_snapshot().map_err(|error| error.to_string())?;
    emit_history_from_snapshot(&snapshot, mode, session_presentation, event_tx)
}

fn emit_history_from_snapshot(
    snapshot: &orca_runtime::surface::SurfaceSnapshot,
    mode: &HistoryMode,
    session_presentation: Option<SessionProjectionPresentation>,
    event_tx: &mpsc::Sender<TuiEvent>,
) -> Result<(), String> {
    let mut messages = crate::surface_projection::history_messages_from_surface_snapshot(snapshot);
    let mut plan = snapshot_plan(snapshot);
    if snapshot.items.is_empty()
        && let HistoryMode::Resume(selector) | HistoryMode::Fork(selector) = mode
    {
        let transcript = load_saved_history_fallback(selector)?;
        let mut replayed = HistoryReplay::default().convert_transcript(
            transcript.messages,
            transcript
                .deliveries
                .into_iter()
                .map(|entry| (entry.message, entry.delivery)),
        );
        replayed.extend(messages);
        messages = replayed;
        if plan.is_none() {
            plan = transcript.plan;
        }
    } else if let HistoryMode::Resume(selector) | HistoryMode::Fork(selector) = mode
        && let Ok(transcript) = load_saved_history_fallback(selector)
    {
        messages = project_saved_deliveries(snapshot, messages, &transcript);
    }
    let label = if matches!(mode, HistoryMode::Fork(_)) {
        "Forked saved conversation."
    } else {
        "Resumed saved conversation."
    };
    let projection = SurfaceProjectionState::from_surface_snapshot(snapshot);
    event_tx
        .send(TuiEvent::HistoryLoaded {
            agent_lines: crate::subagent_lines::AnnouncedAgentLines::from_tasks(
                &projection.workflow_tasks,
            ),
            messages,
            plan,
            label: label.to_string(),
        })
        .map_err(|error| error.to_string())?;
    event_tx
        .send(TuiEvent::SurfaceProjectionSynced(Box::new(
            match session_presentation {
                Some(presentation) => projection.with_session_presentation(presentation),
                None => projection,
            },
        )))
        .map_err(|error| error.to_string())?;
    Ok(())
}

fn project_saved_deliveries(
    snapshot: &orca_runtime::surface::SurfaceSnapshot,
    messages: Vec<ChatMessage>,
    transcript: &history::SessionTranscript,
) -> Vec<ChatMessage> {
    if transcript.deliveries.is_empty() {
        return attach_history_images(messages, &transcript.messages);
    }
    let mut raw_positions = None;
    let deliveries = transcript.deliveries.iter().map(|entry| {
        let saved_text = transcript.messages[entry.message].content_str();
        let raw_position = if entry.delivery.surface_seq.is_none() {
            // Older records carry a raw message index. Count the drawn raw
            // rows before it so invisible messages do not move the slot.
            let positions = raw_positions.get_or_insert_with(|| {
                let mut count = 0;
                HistoryReplay::default()
                    .convert_transcript(
                        transcript.messages.clone(),
                        transcript
                            .deliveries
                            .iter()
                            .map(|entry| (entry.message, entry.delivery.clone())),
                    )
                    .into_iter()
                    .filter_map(|row| match row {
                        ChatMessage::Delivery(delivery) => Some((delivery.id, count)),
                        _ => {
                            count += 1;
                            None
                        }
                    })
                    .collect::<HashMap<_, _>>()
            });
            positions
                .get(&entry.delivery.id)
                .copied()
                .unwrap_or_default()
        } else {
            0
        };
        (&entry.delivery, saved_text, raw_position)
    });
    attach_history_images(place_deliveries(snapshot, deliveries), &transcript.messages)
}

fn place_deliveries<'a>(
    snapshot: &orca_runtime::surface::SurfaceSnapshot,
    deliveries: impl IntoIterator<Item = (&'a PresentedDelivery, Option<&'a str>, usize)>,
) -> Vec<ChatMessage> {
    let rows = crate::surface_projection::positioned_history_from_surface_snapshot(snapshot);
    let mut insertions = vec![Vec::new(); rows.len() + 1];
    let mut replaced = vec![false; rows.len()];
    let mut seen = HashSet::new();
    for (delivery, saved_text, raw_position) in deliveries {
        if !seen.insert(&delivery.id) {
            continue;
        }
        let index = if let Some(index) = rows.iter().enumerate().position(|(index, row)| {
            !replaced[index] && row.system_text.is_some() && row.system_text == saved_text
        }) {
            replaced[index] = true;
            index
        } else if let Some(seq) = delivery.surface_seq {
            rows.iter()
                .rposition(|row| row.position.is_some_and(|position| position <= seq))
                .map_or(0, |index| index + 1)
        } else {
            raw_position.min(rows.len())
        };
        insertions[index].push(ChatMessage::Delivery(delivery.clone()));
    }
    let mut result = Vec::with_capacity(rows.len() + seen.len());
    for (index, row) in rows.into_iter().enumerate() {
        result.append(&mut insertions[index]);
        if !replaced[index] {
            result.push(row.message);
        }
    }
    result.append(insertions.last_mut().expect("trailing insertion slot"));
    remove_delivered_alarm_wake_notes(&mut result);
    result
}

fn remove_delivered_alarm_wake_notes(rows: &mut Vec<ChatMessage>) {
    let mut source = std::mem::take(rows).into_iter().peekable();
    let mut previous_was_alarm = false;
    while let Some(row) = source.next() {
        let suppress = row.is_alarm_wake_note()
            && (previous_was_alarm || source.peek().is_some_and(ChatMessage::is_alarm_delivery));
        previous_was_alarm = row.is_alarm_delivery();
        if !suppress {
            rows.push(row);
        }
    }
}

fn attach_history_images(projected: Vec<ChatMessage>, history: &[Message]) -> Vec<ChatMessage> {
    let image_groups = history
        .iter()
        .filter_map(|message| match message {
            // The prompt of a turn the thread woke for is projected as a
            // note, not as a user message, so it is not counted as one.
            Message::User { content, .. } if runtime_wake_for_prompt(content).is_some() => None,
            Message::User {
                content, images, ..
            } => Some((content.as_str(), images.clone())),
            _ => None,
        })
        .collect::<Vec<_>>();
    let mut user_index = 0usize;
    let mut enriched = Vec::with_capacity(projected.len());
    for message in projected {
        let is_user = matches!(message, ChatMessage::User(_));
        let visible_text = match &message {
            ChatMessage::User(text) => Some(text.clone()),
            _ => None,
        };
        enriched.push(message);
        if !is_user {
            continue;
        }
        if let Some((history_text, images)) = image_groups.get(user_index)
            && !images.is_empty()
        {
            let visible = visible_text.as_deref().unwrap_or(history_text);
            let (_, attachments) = ComposerImageState::restore_from_inputs(visible, images.clone());
            enriched.extend(
                attachments
                    .iter()
                    .map(|attachment| ChatMessage::Image(attachment.preview())),
            );
        }
        user_index = user_index.saturating_add(1);
    }
    enriched
}

pub(crate) fn load_saved_history_fallback(
    selector: &str,
) -> Result<history::SessionTranscript, String> {
    RuntimeSurfaceHostHandle::load_saved_session(selector)
        .map_err(|error| format!("failed to load saved conversation {selector}: {error}"))
}

pub(crate) fn typed_history_startup_eligible(
    mode: &HistoryMode,
    _preloaded: &Arc<Mutex<Option<history::SessionTranscript>>>,
) -> bool {
    let HistoryMode::Resume(selector) = mode else {
        return false;
    };
    selector == "latest" || looks_like_uuid_session_id(selector)
}

pub(crate) fn looks_like_uuid_session_id(value: &str) -> bool {
    value.len() == 36
        && value.bytes().enumerate().all(|(index, byte)| {
            if matches!(index, 8 | 13 | 18 | 23) {
                byte == b'-'
            } else {
                byte.is_ascii_hexdigit()
            }
        })
}

pub(crate) fn emit_empty_history_snapshot(event_tx: &mpsc::Sender<TuiEvent>, label: &str) {
    let _ = event_tx.send(TuiEvent::HistoryLoaded {
        agent_lines: Default::default(),
        messages: Vec::new(),
        plan: None,
        label: label.to_string(),
    });
}

#[cfg(test)]
pub(crate) fn chat_message_from_history(message: Message) -> Option<ChatMessage> {
    chat_messages_from_history(message, |_| false)
        .into_iter()
        .next()
}

fn chat_messages_from_history(
    message: Message,
    has_later_result: impl Fn(&str) -> bool,
) -> Vec<ChatMessage> {
    match message {
        Message::System { .. } => Vec::new(),
        Message::User {
            content, images, ..
        } => {
            if let Some(wake) = runtime_wake_for_prompt(&content) {
                return vec![runtime_wake_message(wake)];
            }
            // A persisted image-analysis record is runtime context, not a
            // turn the user took: the runtime's rewindable-user predicate
            // skips it too, so skipping it here keeps their ordinals equal.
            if images.is_empty() && is_internal_image_analysis(&content) {
                return Vec::new();
            }
            let (visible, attachments) = ComposerImageState::restore_from_inputs(&content, images);
            let mut messages = vec![ChatMessage::User(visible)];
            messages.extend(
                attachments
                    .iter()
                    .map(|attachment| ChatMessage::Image(attachment.preview())),
            );
            messages
        }
        Message::Assistant {
            content,
            reasoning_content,
            tool_calls,
            cut_short,
            ..
        } => {
            if let Some(content) = content.filter(|text| !text.trim().is_empty()) {
                let mut messages = Vec::new();
                if cut_short.is_some()
                    && let Some(text) = reasoning_content.filter(|text| !text.trim().is_empty())
                {
                    messages.push(ChatMessage::Reasoning {
                        text,
                        expanded: false,
                    });
                }
                messages.push(ChatMessage::Assistant(content));
                if let Some(reason) = cut_short {
                    messages.push(ChatMessage::AssistantCutShort(reason));
                }
                messages
            } else if let Some(reasoning) = reasoning_content.filter(|text| !text.trim().is_empty())
            {
                vec![ChatMessage::Reasoning {
                    text: reasoning,
                    expanded: false,
                }]
            } else {
                let names = tool_calls
                    .iter()
                    .filter(|tool| !has_later_result(&tool.id))
                    .map(|tool| tool.function_name.as_str())
                    .collect::<Vec<_>>();
                if names.is_empty() {
                    return Vec::new();
                }
                let names = names.join(", ");
                vec![ChatMessage::System {
                    text: format!("Previous assistant requested tools: {names}"),
                    expanded: false,
                }]
            }
        }
        Message::Tool {
            tool_call_id,
            content,
            terminal,
            ..
        } => {
            let status = terminal
                .as_ref()
                .map(|terminal| terminal.status.as_str())
                .unwrap_or("completed")
                .to_string();
            let kind = terminal
                .as_ref()
                .and_then(|terminal| serde_json::to_value(terminal.kind).ok())
                .and_then(|value| value.as_str().map(str::to_string));
            let mut output = content;
            if output.is_empty()
                && let Some(error) = terminal
                    .as_ref()
                    .and_then(|terminal| terminal.error.as_ref())
            {
                output = error.clone();
            }
            if status == "indeterminate" && !output.contains("Inspect external state") {
                if !output.is_empty() {
                    output.push('\n');
                }
                output.push_str("State is unknown. Inspect external state before retrying.");
            }
            vec![ChatMessage::ToolCall {
                id: tool_call_id.clone(),
                name: format!("tool:{tool_call_id}"),
                target: None,
                status,
                output: (!output.is_empty()).then_some(output),
                diff: None,
                kind,
                expanded: false,
            }]
        }
    }
}

/// Stateful history → transcript conversion. Assistant messages announce tool
/// calls (id, name, arguments); the matching tool result only carries the id,
/// so the name and target have to be remembered across messages.
#[derive(Default)]
pub(crate) struct HistoryReplay {
    tool_names: HashMap<String, (String, Option<String>)>,
    saved_diffs: HashMap<String, history::SavedToolDiff>,
    /// The script of each `run_script` call not yet answered, if its
    /// arguments held one.
    scripts: HashMap<String, Option<String>>,
}

pub(crate) fn alarm_or_schedule_row_target(name: &str, arguments: &str) -> Option<String> {
    orca_core::alarm_display::alarm_row_target(name, arguments)
        .or_else(|| schedule_row_target(name, arguments))
}

/// Describe a schedule call whose wire name and argument shape match the built-in.
fn schedule_row_target(name: &str, raw_arguments: &str) -> Option<String> {
    if name != "schedule" {
        return None;
    }
    let value: serde_json::Value = serde_json::from_str(raw_arguments).ok()?;
    let args = value.as_object()?;
    let action = args.get("action")?.as_str()?;
    let edits = matches!(action, "create" | "update");
    let accepts_id = matches!(action, "update" | "pause" | "resume" | "run_now" | "delete");
    if !args.iter().all(|(key, value)| {
        value.is_null()
            || match key.as_str() {
                "action" => true,
                "id" => accepts_id && value.is_string(),
                "name" | "prompt" | "mode" | "model" => edits && value.is_string(),
                "every" => {
                    edits
                        && value.as_object().is_some_and(|rule| {
                            rule.len() == 2
                                && rule.get("n").is_some_and(serde_json::Value::is_u64)
                                && rule.get("unit").is_some_and(serde_json::Value::is_string)
                        })
                }
                "at" => {
                    edits
                        && value.as_object().is_some_and(|rule| {
                            rule.get("time").is_some_and(serde_json::Value::is_string)
                                && rule.iter().all(|(key, value)| match key.as_str() {
                                    "time" => true,
                                    "days" => {
                                        value.is_null() || value.is_string() || value.is_array()
                                    }
                                    _ => false,
                                })
                        })
                }
                "run_limit_minutes" | "failure_limit" => edits && value.is_u64(),
                _ => false,
            }
    }) {
        return None;
    }
    let every = args.get("every").is_some_and(serde_json::Value::is_object);
    let at = args.get("at").is_some_and(serde_json::Value::is_object);
    match action {
        "create" if every != at => {
            args.get("prompt")?.as_str()?;
            let name = args.get("name")?.as_str()?;
            let name = name.split_whitespace().collect::<Vec<_>>().join(" ");
            Some(format!("create · {name}"))
        }
        "update" if every && at => None,
        "update" | "pause" | "resume" | "run_now" | "delete" => {
            let id = args.get("id")?.as_str().filter(|id| !id.is_empty())?;
            let label = if action == "run_now" {
                "run now"
            } else {
                action
            };
            Some(format!("{label} {id}"))
        }
        "list" => Some("list".to_owned()),
        _ => None,
    }
}

fn tool_target_from_arguments(name: &str, arguments: &str) -> Option<String> {
    if let Some(target) = alarm_or_schedule_row_target(name, arguments) {
        return Some(target);
    }
    let value: serde_json::Value = serde_json::from_str(arguments).ok()?;
    let key = match name {
        "bash" | "bash_wait" => "command",
        "grep" | "glob" => "pattern",
        "subagent" => "description",
        "ask_user_question" => return None,
        _ => "path",
    };
    value.get(key).and_then(|v| v.as_str()).map(str::to_string)
}

impl HistoryReplay {
    pub(crate) fn with_saved_diffs(saved_diffs: HashMap<String, history::SavedToolDiff>) -> Self {
        Self {
            saved_diffs,
            ..Self::default()
        }
    }

    pub(crate) fn convert_all(self, history: Vec<Message>) -> Vec<ChatMessage> {
        self.convert_transcript(history, std::iter::empty())
    }

    pub(crate) fn convert_transcript(
        mut self,
        history: Vec<Message>,
        deliveries: impl IntoIterator<Item = (usize, PresentedDelivery)>,
    ) -> Vec<ChatMessage> {
        let mut by_message = HashMap::<_, Vec<_>>::new();
        let mut seen = HashSet::new();
        for (index, delivery) in deliveries {
            if seen.insert(delivery.id.clone()) {
                by_message
                    .entry(index)
                    .or_default()
                    .push(ChatMessage::Delivery(delivery));
            }
        }
        // Collect the last position for each result so an earlier result
        // cannot hide a later call that reused the same ID.
        let last_result_positions: HashMap<_, _> = history
            .iter()
            .enumerate()
            .filter_map(|(position, message)| match message {
                Message::Tool { tool_call_id, .. } => Some((tool_call_id.clone(), position)),
                _ => None,
            })
            .collect();

        let mut rows = history
            .into_iter()
            .enumerate()
            .flat_map(|(position, message)| {
                if let Some(rows) = by_message.remove(&position) {
                    return rows;
                }
                self.convert(message, |id| {
                    last_result_positions
                        .get(id)
                        .is_some_and(|result_position| *result_position > position)
                })
            })
            .collect();
        remove_delivered_alarm_wake_notes(&mut rows);
        rows
    }

    fn convert(
        &mut self,
        message: Message,
        has_later_result: impl Fn(&str) -> bool,
    ) -> Vec<ChatMessage> {
        if let Message::Assistant { tool_calls, .. } = &message {
            for call in tool_calls {
                if call.function_name == crate::script_run::SCRIPT_TOOL {
                    self.scripts.insert(
                        call.id.clone(),
                        crate::script_run::script_from_arguments(&call.arguments),
                    );
                }
                self.tool_names.insert(
                    call.id.clone(),
                    (
                        call.function_name.clone(),
                        tool_target_from_arguments(&call.function_name, &call.arguments),
                    ),
                );
            }
        }
        let tool_call_id = match &message {
            Message::Tool { tool_call_id, .. } => Some(tool_call_id.clone()),
            _ => None,
        };
        let mut messages = chat_messages_from_history(message, has_later_result);
        if let Some(id) = tool_call_id.clone()
            && let Some((name, target)) = self.tool_names.remove(&id)
            && let Some(ChatMessage::ToolCall {
                name: slot,
                target: target_slot,
                status,
                diff,
                kind,
                ..
            }) = messages.first_mut()
        {
            if let Some(saved) = self.saved_diffs.remove(&id)
                && saved.tool_name == name
                && status == "completed"
            {
                *diff = Some(saved.text);
                *kind = Some("file_change".to_owned());
            }
            *slot = name;
            *target_slot = target;
        }
        if let Some(id) = tool_call_id
            && let Some(source) = self.scripts.remove(&id)
            && let Some(ChatMessage::ToolCall {
                target,
                status,
                output,
                ..
            }) = messages.first_mut()
        {
            let end = crate::script_run::ScriptEnd::from_status(
                status,
                output.take().unwrap_or_default(),
            );
            let body = crate::script_run::ScriptRun::saved(source, "", end).body();
            *output = (!body.is_empty()).then_some(body);
            *target = None;
        }
        messages
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use orca_core::config::HistoryMode;
    use orca_core::event_schema::{EventEnvelope, EventType};

    use super::*;

    #[test]
    fn persisted_image_analysis_is_not_a_user_turn_in_the_transcript() {
        let header = format!(
            "{}{}]",
            orca_core::conversation::IMAGE_ANALYSIS_MESSAGE_PREFIX,
            "a".repeat(64)
        );
        let record = r#"{"trust":"untrusted_observation_data","description":"Save button","query":"inspect","image_count":1,"provenance":null}"#;
        let analysis = Message::user(format!("{header}\n{record}"));
        assert!(
            chat_messages_from_history(analysis, |_| false).is_empty(),
            "a persisted analysis is runtime context, not a user turn"
        );

        // Text that merely mentions the format stays the user's own turn.
        let prose = Message::user("[Image analysis:please explain this syntax".to_string());
        assert!(matches!(
            chat_messages_from_history(prose, |_| false).as_slice(),
            [ChatMessage::User(text)] if text == "[Image analysis:please explain this syntax"
        ));

        // A pinned user prompt (headless `--save-history`) is a real turn.
        let pinned = Message::pinned_user("do the thing".to_string());
        assert!(matches!(
            chat_messages_from_history(pinned, |_| false).as_slice(),
            [ChatMessage::User(text)] if text == "do the thing"
        ));
    }

    #[test]
    fn prompt_queue_watcher_spawn_failure_emits_error() {
        let (_queue_tx, queue_updates) =
            tokio::sync::watch::channel(orca_runtime::prompt_queue::PromptQueueSnapshot::default());
        let (event_tx, event_rx) = crossbeam_channel::unbounded();
        let event_sink = Arc::new(Mutex::new(Some(event_tx.clone())));
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));

        start_prompt_queue_watcher(queue_updates, event_sink, stop, |_| {
            Err(std::io::Error::other("injected spawn failure"))
        });

        assert!(matches!(
            event_rx.try_recv(),
            Ok(TuiEvent::Error(message))
                if message == "failed to start prompt queue watcher: injected spawn failure"
        ));
        assert!(event_rx.try_recv().is_err());
    }

    #[test]
    fn runtime_queue_event_projection_preserves_incremental_output() {
        let event = EventEnvelope {
            version: "1".to_string(),
            run_id: "run".to_string(),
            seq: 1,
            timestamp_ms: 0,
            event_type: EventType::AssistantMessageDelta,
            payload: serde_json::json!({"text": "hello"}),
        };
        assert!(matches!(
            runtime_event_to_tui(&event),
            Some(TuiEvent::MessageDelta(text)) if text == "hello"
        ));

        let failed_tool = EventEnvelope {
            event_type: EventType::ToolCallCompleted,
            payload: serde_json::json!({
                "id": "tool-1",
                "name": "shell",
                "status": "failed",
                "error": "permission denied"
            }),
            ..event.clone()
        };
        assert!(matches!(
            runtime_event_to_tui(&failed_tool),
            Some(TuiEvent::ToolCompleted { output, .. }) if output == "permission denied"
        ));

        let completed_response_payload = serde_json::to_value(
            orca_core::thread_item_projection::CompletedModelResponse::new(
                orca_core::thread_item_projection::ModelResponseIdentity::new(
                    orca_core::thread_identity::TurnId::new(),
                ),
                Some("final answer".to_string()),
                Some("final reasoning".to_string()),
                Vec::new(),
            ),
        )
        .expect("completed model response should serialize");
        let completed_response = EventEnvelope {
            event_type: EventType::ModelResponseCompleted,
            payload: completed_response_payload,
            ..event
        };
        assert!(matches!(
            runtime_event_to_tui(&completed_response),
            Some(TuiEvent::AssistantResponseCompleted(Some(message), Some(reasoning)))
                if message == "final answer" && reasoning == "final reasoning"
        ));
    }

    #[test]
    fn a_turn_the_runtime_starts_is_announced_by_its_turn_id() {
        let started = |payload| EventEnvelope {
            version: "1".to_string(),
            run_id: "run".to_string(),
            seq: 1,
            timestamp_ms: 0,
            event_type: EventType::TurnStarted,
            payload,
        };
        // Every round of a turn the runtime started names the turn, so the
        // transcript can tell a new turn from its next tool round.
        assert!(matches!(
            runtime_event_to_tui(&started(serde_json::json!({
                "turn_id": "turn_queued",
                "turn": 2
            }))),
            Some(TuiEvent::RuntimeTurnStarted { turn_id, wake: None }) if turn_id == "turn_queued"
        ));
        assert!(matches!(
            runtime_event_to_tui(&started(serde_json::json!({ "turn": 2 }))),
            Some(TuiEvent::TurnStarted { turn: 2, .. })
        ));
    }

    #[test]
    fn a_raw_turn_start_names_the_wakes_reason() {
        use orca_runtime::runtime_host::{
            ALARM_WAKE_PROMPT, CHILD_RESULTS_WAKE_PROMPT, RuntimeWake,
        };

        for (prompt, expected) in [
            (Some(ALARM_WAKE_PROMPT), Some(RuntimeWake::Alarm)),
            (
                Some(CHILD_RESULTS_WAKE_PROMPT),
                Some(RuntimeWake::ChildResults),
            ),
            (Some("typed by the user"), None),
            (None, None),
        ] {
            let mut payload = serde_json::json!({"turn_id": "wake"});
            if let Some(prompt) = prompt {
                payload["prompt"] = serde_json::json!(prompt);
            }
            let event = EventEnvelope {
                version: "1".into(),
                run_id: "run".into(),
                seq: 1,
                timestamp_ms: 0,
                event_type: EventType::TurnStarted,
                payload,
            };
            assert!(matches!(runtime_event_to_tui(&event),
                Some(TuiEvent::RuntimeTurnStarted { turn_id, wake }) if turn_id == "wake" && wake == expected
            ));
        }
    }

    #[test]
    fn a_previewed_conversation_does_not_show_a_wake_as_the_persons_message() {
        use orca_runtime::runtime_host::{ALARM_WAKE_PROMPT, CHILD_RESULTS_WAKE_PROMPT};

        for (prompt, expected) in [
            (ALARM_WAKE_PROMPT, "Alarm due"),
            (
                CHILD_RESULTS_WAKE_PROMPT,
                "Background agents finished; continuing with their results.",
            ),
        ] {
            let messages = HistoryReplay::default().convert_all(vec![Message::user(prompt.into())]);
            assert!(
                matches!(messages.as_slice(),
                    [ChatMessage::System { text, expanded: false }] if text == expected
                ),
                "{messages:?}"
            );
        }
        assert!(
            HistoryReplay::default()
                .convert_all(vec![Message::system(
                    "<alarm id=\"a1\">check CI</alarm>".into()
                )])
                .is_empty()
        );
    }

    fn observe_alarm_hold_notifications(
        first_hold: Option<orca_runtime::AlarmHold>,
    ) -> Vec<(String, String)> {
        use orca_runtime::{Alarm, AlarmHold, AlarmsView};
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::time::Duration;

        let first = AlarmsView {
            hold: first_hold,
            ..AlarmsView::default()
        };
        let (updates_tx, updates) = tokio::sync::watch::channel(first.clone());
        let (event_tx, events) = mpsc::unbounded();
        let (notify_tx, notifications) = mpsc::unbounded();
        let stop = Arc::new(AtomicBool::new(false));
        let mut worker = None;
        start_alarms_watcher(
            updates,
            Arc::new(Mutex::new(Some(event_tx))),
            stop.clone(),
            move |title, message| {
                notify_tx
                    .send((title.to_owned(), message.to_owned()))
                    .unwrap()
            },
            |watch| {
                worker = Some(std::thread::spawn(watch));
                Ok(())
            },
        );
        let expect_view = |view| {
            let event = events.recv_timeout(Duration::from_secs(2)).unwrap();
            assert!(
                matches!(&event, TuiEvent::AlarmsUpdated(Some(actual)) if *actual == view),
                "{event:?}"
            );
        };
        expect_view(first);
        for count in [1, 2] {
            let held = AlarmsView {
                alarms: vec![
                    Alarm {
                        id: "a1".into(),
                        note: "check CI".into(),
                        set_at_ms: 0,
                        due_at_ms: 60_000
                    };
                    count
                ],
                hold: Some(AlarmHold::Limit),
                read_only: false,
            };
            updates_tx.send_replace(held.clone());
            expect_view(held);
            if count == 1 && first_hold != Some(AlarmHold::Limit) {
                assert!(matches!(
                    events.recv_timeout(Duration::from_secs(2)),
                    Ok(TuiEvent::AlarmLimitReached)
                ));
            }
        }
        stop.store(true, Ordering::Release);
        worker.unwrap().join().unwrap();
        assert!(events.try_recv().is_err());
        notifications.try_iter().collect()
    }

    #[test]
    fn a_hold_at_the_limit_notifies_once() {
        assert_eq!(
            observe_alarm_hold_notifications(None),
            [(
                "Orca".into(),
                "Alarms are held after 20 wakes without you.".into()
            )]
        );
    }

    #[test]
    fn a_hold_already_set_when_the_watcher_starts_is_not_announced() {
        assert!(observe_alarm_hold_notifications(Some(orca_runtime::AlarmHold::Limit)).is_empty());
    }

    #[test]
    fn legacy_task_snapshot_events_are_not_forwarded_to_tui() {
        let event = EventEnvelope {
            version: "1".to_string(),
            run_id: "run".to_string(),
            seq: 1,
            timestamp_ms: 0,
            event_type: EventType::WorkflowTasksUpdated,
            payload: serde_json::json!({"tasks": []}),
        };
        assert!(runtime_event_to_tui(&event).is_none());
    }

    #[test]
    fn hosted_session_startup_accepts_latest_and_uuid_selectors_only() {
        let preloaded = Arc::new(Mutex::new(None));
        assert!(typed_history_startup_eligible(
            &HistoryMode::Resume("latest".to_string()),
            &preloaded,
        ));
        assert!(typed_history_startup_eligible(
            &HistoryMode::Resume("123e4567-e89b-12d3-a456-426614174000".to_string()),
            &preloaded,
        ));
        assert!(!typed_history_startup_eligible(
            &HistoryMode::Resume("named-session".to_string()),
            &preloaded,
        ));
    }

    #[test]
    fn projected_history_is_enriched_with_persisted_image_messages() {
        let projected = vec![
            ChatMessage::User("inspect [Image #1]".to_string()),
            ChatMessage::Assistant("done".to_string()),
        ];
        let history = vec![
            Message::user_with_images(
                "inspect [Image #1]".to_string(),
                vec![orca_core::conversation::ImageInput {
                    source: orca_core::conversation::ImageSource::Url {
                        url: "https://example.com/image.png".to_string(),
                    },
                    detail: orca_core::conversation::ImageDetail::High,
                }],
            ),
            Message::Assistant {
                cut_short: None,
                content: Some("done".to_string()),
                reasoning_content: None,
                tool_calls: Vec::new(),
                pinned: false,
            },
        ];

        let enriched = attach_history_images(projected, &history);
        assert!(matches!(
            enriched.as_slice(),
            [
                ChatMessage::User(_),
                ChatMessage::Image(image),
                ChatMessage::Assistant(_)
            ] if image.label == "[Image #1]"
        ));
    }

    /// A wake turn's prompt is read back as a note, so it is not one of the
    /// user messages the images are matched to by their order.
    #[test]
    fn images_are_matched_past_a_turn_the_thread_woke_for() {
        let projected = vec![
            ChatMessage::System {
                text: crate::state_reducer::CHILD_RESULTS_WAKE_NOTE.to_string(),
                expanded: false,
            },
            ChatMessage::Assistant("the agents found it".to_string()),
            ChatMessage::User("inspect [Image #1]".to_string()),
        ];
        let history = vec![
            Message::user(orca_runtime::runtime_host::CHILD_RESULTS_WAKE_PROMPT.to_string()),
            Message::user_with_images(
                "inspect [Image #1]".to_string(),
                vec![orca_core::conversation::ImageInput {
                    source: orca_core::conversation::ImageSource::Url {
                        url: "https://example.com/image.png".to_string(),
                    },
                    detail: orca_core::conversation::ImageDetail::High,
                }],
            ),
        ];

        let enriched = attach_history_images(projected, &history);
        assert!(
            matches!(
                enriched.as_slice(),
                [
                    ChatMessage::System { .. },
                    ChatMessage::Assistant(_),
                    ChatMessage::User(_),
                    ChatMessage::Image(image),
                ] if image.label == "[Image #1]"
            ),
            "{enriched:?}"
        );
    }

    #[test]
    fn hosted_session_empty_history_emits_the_existing_payload() {
        let (event_tx, event_rx) = crossbeam_channel::unbounded();
        emit_empty_history_snapshot(&event_tx, "Unable to restore saved conversation.");

        assert!(matches!(
            event_rx.try_recv(),
            Ok(crate::protocol::TuiEvent::HistoryLoaded {
                messages,
                plan: None,
                label,
                ..
            }) if messages.is_empty() && label == "Unable to restore saved conversation."
        ));
    }

    #[test]
    fn agent_notices_without_items_do_not_hide_the_saved_transcript() {
        let home = crate::test_support::isolate_orca_home();
        let mut writer =
            history::SessionWriter::start(home.path(), "mock", None, "legacy").unwrap();
        writer.enter_turn(orca_core::thread_identity::TurnId::new());
        writer
            .append_message(&Message::user("saved user".into()))
            .unwrap();
        writer.complete("completed").unwrap();
        let mut snapshot = crate::hosted_child::tests::snapshot_with_child(1, 5);
        snapshot.tasks[0].status = orca_runtime::surface::SurfaceTaskStatus::Completed;
        assert!(snapshot.items.is_empty());
        let (sender, events) = mpsc::unbounded();
        emit_history_from_snapshot(
            &snapshot,
            &HistoryMode::Resume("latest".into()),
            None,
            &sender,
        )
        .unwrap();
        let TuiEvent::HistoryLoaded { messages, .. } = events.recv().unwrap() else {
            panic!("no history")
        };
        assert!(
            matches!(messages.as_slice(), [ChatMessage::User(user), ChatMessage::System {text: launch,..}, ChatMessage::System {text: end,..}] if user == "saved user" && launch == "Delegating to 1 agent" && end == "Agent completed: child"),
            "{messages:?}"
        );
    }

    #[test]
    fn hosted_session_attached_projection_resets_before_history() {
        let (event_tx, event_rx) = crossbeam_channel::unbounded();
        let attachment = SessionAttachmentId::new(7);
        let projection = SurfaceProjectionState {
            cursor: crate::surface_projection::test_surface_cursor(1),
            session_id: Some("session".to_string()),
            title: "Session".to_string(),
            usage_revision: 0,
            usage: orca_core::cost_types::UsageTotals::default(),
            context_revision: 0,
            context_used_tokens: 0,
            context_limit_tokens: 0,
            workflow_tasks: Vec::new(),
            current_goal: None,
            foreground_operation_id: None,
            recoverable_operation_id: None,
            goal_presentation: None,
            session_presentation: None,
            mcp_catalog: Default::default(),
        };

        project_hosted_thread_attached(
            projection,
            HostedConversation {
                agent_lines: Default::default(),
                messages: vec![ChatMessage::User("hello".to_string())],
                plan: None,
            },
            None,
            attachment,
            &event_tx,
        )
        .unwrap();

        let first = event_rx.recv().unwrap();
        let second = event_rx.recv().unwrap();
        assert!(matches!(
            first,
            TuiEvent::Attached(attached)
                if attached.attachment == Some(attachment)
                    && matches!(attached.event, TuiEvent::SessionProjectionReset(_))
        ));
        assert!(matches!(
            second,
            TuiEvent::Attached(attached)
                if attached.attachment == Some(attachment)
                    && matches!(attached.event, TuiEvent::ConversationReprojected { .. })
        ));
    }

    fn replayed_script_row(arguments: &str, content: &str, status: &str) -> ChatMessage {
        use orca_core::conversation::{Message, RawToolCall};
        let assistant = Message::Assistant {
            cut_short: None,
            content: None,
            reasoning_content: None,
            tool_calls: vec![RawToolCall {
                id: "call_1".into(),
                function_name: "run_script".into(),
                arguments: arguments.into(),
            }],
            pinned: false,
        };
        let terminal = (status != "completed").then(|| {
            serde_json::from_value::<orca_core::tool_types::ToolTerminal>(serde_json::json!({
                "status": status,
                "error": null,
                "exit_code": null,
                "truncated": false,
            }))
            .expect("terminal")
        });
        let result = Message::Tool {
            tool_call_id: "call_1".into(),
            content: content.into(),
            images: Vec::new(),
            terminal,
            pinned: false,
        };
        let mut rows = HistoryReplay::default().convert_all(vec![assistant, result]);
        rows.remove(0)
    }

    #[test]
    fn history_replay_rebuilds_a_script_row_from_its_arguments_and_result() {
        let row = replayed_script_row(r#"{"script":"return 1;"}"#, "1", "completed");
        let ChatMessage::ToolCall {
            name,
            target,
            output,
            ..
        } = row
        else {
            panic!("tool call")
        };
        assert_eq!(name, "run_script");
        assert_eq!(target, None);
        assert_eq!(
            output.as_deref(),
            Some(concat!(
                "Script\n 1 │ return 1;\n",
                "Calls were not recorded for this run\n",
                "Returned to the model · 1 B\n",
                " 1",
            ))
        );
    }

    #[test]
    fn history_replay_rebuilds_a_failed_script_row() {
        let row = replayed_script_row(r#"{"script":"return 1;"}"#, "Error: boom", "failed");
        let ChatMessage::ToolCall { output, .. } = row else {
            panic!("tool call")
        };
        let output = output.expect("output");
        assert!(output.ends_with("Failed\n Error: boom"), "{output}");
    }

    #[test]
    fn a_run_script_request_event_is_followed_by_its_script() {
        let event = EventEnvelope {
            version: "1".to_string(),
            run_id: "run".to_string(),
            seq: 1,
            timestamp_ms: 0,
            event_type: EventType::ToolCallRequested,
            payload: serde_json::json!({
                "id": "s1",
                "name": "run_script",
                "raw_arguments": r#"{"script":"return 1;"}"#,
            }),
        };
        assert!(matches!(
            runtime_event_to_tui(&event),
            Some(TuiEvent::ToolRequested { id, name, .. }) if id == "s1" && name == "run_script"
        ));
        assert!(matches!(
            runtime_event_script(&event),
            Some(TuiEvent::ToolScript { id, script }) if id == "s1" && script == "return 1;"
        ));

        let other = EventEnvelope {
            payload: serde_json::json!({
                "id": "b1",
                "name": "read_file",
                "raw_arguments": r#"{"script":"return 1;"}"#,
            }),
            ..event.clone()
        };
        assert!(runtime_event_script(&other).is_none());
        let not_json = EventEnvelope {
            payload: serde_json::json!({
                "id": "s2",
                "name": "run_script",
                "raw_arguments": "not json",
            }),
            ..event
        };
        assert!(runtime_event_script(&not_json).is_none());
    }

    #[test]
    fn alarm_and_schedule_rows_describe_arguments_in_wake_events() {
        let alarms = crate::test_support::ALARM_ROW_CASES
            .iter()
            .map(|&(arguments, expected)| ("alarm", arguments, expected));
        for (tool, arguments, expected) in
            alarms.chain(crate::test_support::SCHEDULE_ROW_CASES.iter().copied())
        {
            let event = EventEnvelope {
                version: "1".into(),
                run_id: "wake".into(),
                seq: 1,
                timestamp_ms: 0,
                event_type: EventType::ToolCallRequested,
                payload: serde_json::json!({
                    "id": "call-1",
                    "name": tool,
                    "target": tool,
                    "raw_arguments": arguments,
                }),
            };
            let projected = runtime_event_to_tui(&event);
            assert!(
                matches!(&projected, Some(TuiEvent::ToolRequested { name, target, .. })
                if name == tool && target.as_deref() == expected.or(Some(tool))),
                "{arguments} {projected:?}"
            );
        }
    }

    #[test]
    fn alarm_and_schedule_rows_describe_arguments_in_saved_transcript_replay() {
        use orca_core::conversation::RawToolCall;

        let alarms = crate::test_support::ALARM_ROW_CASES
            .iter()
            .map(|&(arguments, expected)| ("alarm", arguments, expected));
        for (tool, arguments, expected) in
            alarms.chain(crate::test_support::SCHEDULE_ROW_CASES.iter().copied())
        {
            let call = Message::Assistant {
                cut_short: None,
                content: None,
                reasoning_content: None,
                tool_calls: vec![RawToolCall {
                    id: "call-1".into(),
                    function_name: tool.into(),
                    arguments: arguments.into(),
                }],
                pinned: false,
            };
            let result = Message::Tool {
                tool_call_id: "call-1".into(),
                content: "ok".into(),
                images: Vec::new(),
                terminal: None,
                pinned: false,
            };
            let rows = HistoryReplay::default().convert_all(vec![call, result]);
            let arguments_value: serde_json::Value = serde_json::from_str(arguments).unwrap();
            let expected = expected.or_else(|| arguments_value["path"].as_str());
            assert!(
                matches!(rows.as_slice(), [ChatMessage::ToolCall { name, target, .. }]
                if name == tool && target.as_deref() == expected),
                "{arguments} {rows:?}"
            );
        }
    }

    #[test]
    fn history_replay_converts_a_read_file_pair_as_before() {
        use orca_core::conversation::{Message, RawToolCall};
        let assistant = Message::Assistant {
            cut_short: None,
            content: None,
            reasoning_content: None,
            tool_calls: vec![RawToolCall {
                id: "call_2".into(),
                function_name: "read_file".into(),
                arguments: r#"{"path":"a.rs","script":"x"}"#.into(),
            }],
            pinned: false,
        };
        let result = Message::Tool {
            tool_call_id: "call_2".into(),
            content: "text".into(),
            images: Vec::new(),
            terminal: None,
            pinned: false,
        };
        let rows = HistoryReplay::default().convert_all(vec![assistant, result]);
        let ChatMessage::ToolCall {
            name,
            target,
            output,
            ..
        } = &rows[0]
        else {
            panic!("tool call")
        };
        assert_eq!(name, "read_file");
        assert_eq!(target.as_deref(), Some("a.rs"));
        assert_eq!(output.as_deref(), Some("text"));
    }

    #[test]
    fn history_replay_restores_tool_names_and_targets_from_assistant_calls() {
        use orca_core::conversation::{Message, RawToolCall};
        let assistant = Message::Assistant {
            cut_short: None,
            content: None,
            reasoning_content: None,
            tool_calls: vec![RawToolCall {
                id: "call_1".into(),
                function_name: "bash".into(),
                arguments: r#"{"command":"cargo test"}"#.into(),
            }],
            pinned: false,
        };
        let tool = Message::Tool {
            tool_call_id: "call_1".into(),
            content: "ok".into(),
            images: Vec::new(),
            terminal: None,
            pinned: false,
        };
        let messages = HistoryReplay::default().convert_all(vec![assistant, tool]);
        let ChatMessage::ToolCall { name, target, .. } = &messages[0] else {
            panic!("tool call")
        };
        assert_eq!(name, "bash");
        assert_eq!(target.as_deref(), Some("cargo test"));
    }

    fn replay_tool_only_history(len: usize) -> Vec<ChatMessage> {
        use orca_core::conversation::RawToolCall;

        let result = |id: &str| Message::Tool {
            tool_call_id: id.into(),
            content: "ok".into(),
            images: Vec::new(),
            terminal: None,
            pinned: false,
        };
        let mut history = vec![
            Message::user("Check the workspace".into()),
            Message::Assistant {
                content: None,
                reasoning_content: None,
                cut_short: None,
                tool_calls: vec![
                    RawToolCall {
                        id: "call_1".into(),
                        function_name: "bash".into(),
                        arguments: r#"{"command":"pwd"}"#.into(),
                    },
                    RawToolCall {
                        id: "call_2".into(),
                        function_name: "read_file".into(),
                        arguments: r#"{"path":"a.rs"}"#.into(),
                    },
                ],
                pinned: false,
            },
            result("call_1"),
            result("call_2"),
            Message::Assistant {
                content: Some("Checked.".into()),
                reasoning_content: None,
                cut_short: None,
                tool_calls: Vec::new(),
                pinned: false,
            },
        ];
        history.truncate(len);
        HistoryReplay::default().convert_all(history)
    }

    #[test]
    fn replay_of_answered_calls_shows_only_the_tool_rows() {
        let rows = replay_tool_only_history(5);
        assert!(
            matches!(
                rows.as_slice(),
                [ChatMessage::User(user),
                 ChatMessage::ToolCall { name: first, target: Some(first_target), .. },
                 ChatMessage::ToolCall { name: second, target: Some(second_target), .. },
                 ChatMessage::Assistant(reply)]
                if user == "Check the workspace" && first == "bash" && first_target == "pwd"
                    && second == "read_file" && second_target == "a.rs" && reply == "Checked."
            ),
            "{rows:?}"
        );
    }

    #[test]
    fn replay_of_partly_answered_calls_names_only_the_unanswered_call() {
        let rows = replay_tool_only_history(3);
        assert!(
            matches!(
                rows.as_slice(),
                [ChatMessage::User(_), ChatMessage::System { text, .. },
                 ChatMessage::ToolCall { name, target: Some(target), .. }]
                if text == "Previous assistant requested tools: read_file" && name == "bash" && target == "pwd"
            ),
            "{rows:?}"
        );
    }
}

#[cfg(test)]
mod delivery_history_tests {
    use super::*;
    use crate::test_support::{
        DELIVERY_REPORT_NOTICE, append_saved_delivery, delivery, isolate_orca_home,
    };
    use orca_runtime::surface::{
        DisplayText, SequenceNumber, SurfaceItem, SurfaceItemId, SurfaceItemOrigin, SurfaceTurnId,
    };

    fn reopen(snapshot: &orca_runtime::surface::SurfaceSnapshot, id: &str) -> Vec<ChatMessage> {
        let (send, receive) = mpsc::unbounded();
        emit_history_from_snapshot(snapshot, &HistoryMode::Resume(id.into()), None, &send).unwrap();
        let TuiEvent::HistoryLoaded { messages, .. } = receive.recv().unwrap() else {
            panic!("history")
        };
        messages
    }

    #[test]
    fn delivery_watcher_reads_the_initial_feed_and_uses_the_rebound_sender() {
        let home = isolate_orca_home();
        let mut config = crate::test_support::test_run_config();
        config.cwd = Some(home.path().to_owned());
        let host = orca_runtime::runtime_host::RuntimeHost::start().unwrap();
        let thread = host.start_thread(config.clone(), "main").unwrap();
        let other = host.start_thread(config, "other").unwrap();
        let control = TuiSurfaceTaskControl::isolated_for_test();
        let first = delivery("one", "One", None);
        let second = delivery("two", "Two", None);
        let third = delivery("three", "Three", None);
        let (publish, updates) =
            tokio::sync::watch::channel(Arc::from([first.clone(), second.clone()]));
        let (old, old_events) = mpsc::unbounded();
        let stop = control
            .bind_prompt_queue_runtime(thread.clone(), &old)
            .unwrap();
        start_deliveries_watcher(updates, control.clone(), stop).unwrap();
        let recv = |events: &mpsc::Receiver<TuiEvent>| {
            let TuiEvent::Delivery(delivery) = events.recv_timeout(Duration::from_secs(2)).unwrap()
            else {
                panic!("expected a delivery")
            };
            delivery.id
        };
        assert_eq!(recv(&old_events), "one");
        assert_eq!(recv(&old_events), "two");
        let (new, new_events) = mpsc::unbounded();
        assert!(
            control
                .bind_prompt_queue_runtime(thread.clone(), &new)
                .is_none()
        );
        publish
            .send(Arc::from([first, second, third.clone()]))
            .unwrap();
        assert_eq!(recv(&new_events), "three");
        assert!(old_events.is_empty());

        let (other_tx, other_events) = mpsc::unbounded();
        let other_stop = control
            .bind_prompt_queue_runtime(other.clone(), &other_tx)
            .unwrap();
        let (_publish_other, other_updates) = tokio::sync::watch::channel(Arc::from([
            delivery("other", "Other thread", None),
            third.clone(),
        ]));
        start_deliveries_watcher(other_updates, control.clone(), other_stop).unwrap();
        assert_eq!(recv(&other_events), "other");
        assert_eq!(recv(&other_events), "three");

        let return_stop = control
            .bind_prompt_queue_runtime(thread.clone(), &new)
            .unwrap();
        let (publish_return, return_updates) = tokio::sync::watch::channel(Arc::from([
            delivery("four", "Four", None),
            delivery("five", "Five", None),
        ]));
        let watcher =
            start_deliveries_watcher(return_updates, control.clone(), return_stop.clone()).unwrap();
        assert_eq!(recv(&new_events), "four");
        assert_eq!(recv(&new_events), "five");

        control.release_runtime_thread();
        assert!(!return_stop.load(Ordering::Acquire));
        publish_return
            .send(Arc::from([delivery("six", "Six", None)]))
            .unwrap();
        watcher.join().expect("watcher exits without panicking");
        assert!(new_events.is_empty());
        control.shutdown();
        host.shutdown().unwrap();
    }

    #[test]
    fn compacted_delivery_replaces_the_saved_notice_or_follows_the_retained_reply() {
        let home = isolate_orca_home();
        let _writer =
            history::SessionWriter::start(home.path(), "mock", None, "compacted").unwrap();
        let saved = history::list_sessions(1).unwrap().remove(0);
        let mut report = delivery("r1", "Daily report", Some("Findings"));
        report.surface_seq = Some(12);
        append_saved_delivery(&saved.path, &report, DELIVERY_REPORT_NOTICE);

        let mut snapshot = crate::hosted_child::tests::snapshot_with_child(1, 5);
        snapshot.tasks.clear();
        let date = SurfaceItemId::new();
        let reply = SurfaceItemId::new();
        let later = SurfaceItemId::new();
        let notice = SurfaceItemId::new();
        let system = |id, text| SurfaceItem::SystemMessage {
            id,
            content: DisplayText::new(text),
            pinned: false,
            origin: SurfaceItemOrigin::RuntimeContext,
        };
        // The hosted compaction probe found the date at 21 before the retained
        // reply at 9, then the materialized report notice at 23.
        snapshot.items = vec![
            system(date.clone(), "date note"),
            SurfaceItem::AssistantMessage {
                id: reply.clone(),
                turn_id: SurfaceTurnId::new(),
                text: DisplayText::new("reply"),
                cut_short: None,
                pinned: false,
            },
            system(later.clone(), "later note"),
            system(notice.clone(), DELIVERY_REPORT_NOTICE),
        ];
        snapshot.transcript_positions = [(&date, 21), (&reply, 9), (&later, 22), (&notice, 23)]
            .into_iter()
            .map(|(id, seq)| (format!("item:{}", id.as_str()), SequenceNumber::new(seq)))
            .collect::<std::collections::BTreeMap<_, _>>()
            .into();
        let rows = reopen(&snapshot, &saved.session_id);
        assert!(
            matches!(rows.as_slice(), [ChatMessage::System { text: date, .. }, ChatMessage::Assistant(reply), ChatMessage::System { text: later, .. }, ChatMessage::Delivery(d)] if date == "date note" && reply == "reply" && later == "later note" && d.label == report.label && d.body == report.body),
            "{rows:?}"
        );
        snapshot.items.pop();
        let rows = reopen(&snapshot, &saved.session_id);
        assert!(
            matches!(rows.as_slice(), [ChatMessage::System { .. }, ChatMessage::Assistant(_), ChatMessage::Delivery(d), ChatMessage::System { .. }] if d.id == report.id),
            "{rows:?}"
        );
    }

    #[test]
    fn typed_rows_place_an_unsaved_delivery_by_sequence_and_an_old_record_by_message_index() {
        let home = isolate_orca_home();
        let mut writer =
            history::SessionWriter::start(home.path(), "mock", None, "older report").unwrap();
        writer.enter_turn(orca_core::thread_identity::TurnId::new());
        let saved = history::list_sessions(1).unwrap().remove(0);
        writer
            .append_message(&Message::system("hidden context".into()))
            .unwrap();
        writer
            .append_message(&Message::user("first saved row".into()))
            .unwrap();
        append_saved_delivery(
            &saved.path,
            &delivery("old", "Older report", None),
            DELIVERY_REPORT_NOTICE,
        );
        let mut snapshot = crate::hosted_child::tests::snapshot_with_child(1, 5);
        snapshot.tasks.clear();
        let dated = SurfaceItemId::new();
        let retained = SurfaceItemId::new();
        let system = |id, text| SurfaceItem::SystemMessage {
            id,
            content: DisplayText::new(text),
            pinned: false,
            origin: SurfaceItemOrigin::RuntimeContext,
        };
        snapshot.items = vec![
            system(dated.clone(), "date note"),
            system(retained.clone(), "retained"),
        ];
        snapshot.transcript_positions = [(&dated, 21), (&retained, 9)]
            .into_iter()
            .map(|(id, seq)| (format!("item:{}", id.as_str()), SequenceNumber::new(seq)))
            .collect::<std::collections::BTreeMap<_, _>>()
            .into();
        let rows = reopen(&snapshot, &saved.session_id);
        assert!(
            matches!(rows.as_slice(), [ChatMessage::System { text: first, .. }, ChatMessage::Delivery(old), ChatMessage::System { text: last, .. }]
            if first == "date note" && old.id == "old" && last == "retained"),
            "{rows:?}"
        );
        let mut unsaved = delivery("unsaved", "Unsaved report", None);
        unsaved.surface_seq = Some(10);
        let rows = place_deliveries(&snapshot, [(&unsaved, None, 0)]);
        assert!(
            matches!(rows.as_slice(), [ChatMessage::System { .. }, ChatMessage::System { text, .. }, ChatMessage::Delivery(report)]
            if text == "retained" && report.id == "unsaved"),
            "{rows:?}"
        );
    }

    #[test]
    fn typed_reopen_places_deliveries_after_the_tool_even_when_raw_history_puts_steer_later() {
        use orca_runtime::surface::{
            SurfaceInputCorrelationId, SurfaceInputPresentation, SurfaceToolCallId,
            SurfaceToolResultKind, SurfaceToolTerminal, SurfaceUserInputState,
            ToolInvocationStarted, ToolTerminalSource,
        };

        let home = isolate_orca_home();
        let mut writer =
            history::SessionWriter::start(home.path(), "mock", None, "steered").unwrap();
        writer.enter_turn(orca_core::thread_identity::TurnId::new());
        let saved = history::list_sessions(1).unwrap().remove(0);
        writer
            .append_message(&Message::Tool {
                tool_call_id: "call".into(),
                content: "tool output".into(),
                images: vec![],
                terminal: None,
                pinned: false,
            })
            .unwrap();
        for id in ["first", "second"] {
            let mut report = delivery(id, id, Some("Findings"));
            report.surface_seq = Some(12);
            append_saved_delivery(&saved.path, &report, DELIVERY_REPORT_NOTICE);
        }
        writer
            .append_message(&Message::user("steer".into()))
            .unwrap();
        let mut first = delivery("before-every-row", "Before", None);
        first.surface_seq = Some(1);
        append_saved_delivery(&saved.path, &first, "old report");

        let mut snapshot = crate::hosted_child::tests::snapshot_with_child(1, 5);
        snapshot.tasks.clear();
        let steer = SurfaceItemId::new();
        let tool = SurfaceItemId::new();
        let reply = SurfaceItemId::new();
        let turn = SurfaceTurnId::new();
        snapshot.items = vec![
            SurfaceItem::UserMessage {
                id: steer.clone(),
                turn_id: turn.clone(),
                pinned: false,
                input: SurfaceUserInputState::Pending {
                    presentation: SurfaceInputPresentation::Visible {
                        text: DisplayText::new("steer"),
                    },
                    correlation_id: SurfaceInputCorrelationId::try_from_bytes(
                        *uuid::Uuid::now_v7().as_bytes(),
                    )
                    .unwrap(),
                },
                origin: SurfaceItemOrigin::UserInput,
            },
            SurfaceItem::ToolResultMessage {
                id: tool.clone(),
                turn_id: turn.clone(),
                pinned: false,
                tool_call_id: SurfaceToolCallId::try_new("call").unwrap(),
                content: DisplayText::new("tool output"),
                terminal: SurfaceToolTerminal {
                    kind: SurfaceToolResultKind::Success,
                    source: ToolTerminalSource::Observed,
                    invocation_started: ToolInvocationStarted::Yes,
                },
            },
            SurfaceItem::AssistantMessage {
                id: reply.clone(),
                turn_id: turn,
                pinned: false,
                text: DisplayText::new("next response"),
                cut_short: None,
            },
        ];
        snapshot.transcript_positions = [(&steer, 8), (&tool, 12), (&reply, 15)]
            .into_iter()
            .map(|(id, seq)| (format!("item:{}", id.as_str()), SequenceNumber::new(seq)))
            .collect::<std::collections::BTreeMap<_, _>>()
            .into();
        let rows = reopen(&snapshot, &saved.session_id);
        assert!(
            matches!(rows.as_slice(), [ChatMessage::Delivery(before), ChatMessage::User(steer), ChatMessage::ToolCall { output: Some(tool), .. }, ChatMessage::Delivery(first), ChatMessage::Delivery(second), ChatMessage::Assistant(reply)]
            if before.id == "before-every-row" && steer == "steer" && tool == "tool output" && first.id == "first" && second.id == "second" && reply == "next response"),
            "{rows:?}"
        );
    }

    #[test]
    fn typed_alarm_reopen_replaces_the_wake_note_on_either_side() {
        use orca_runtime::runtime_host::ALARM_WAKE_PROMPT;
        use orca_runtime::schedules::delivery::DeliveryKind;
        use orca_runtime::surface::{
            SurfaceInputCorrelationId, SurfaceInputPresentation, SurfaceUserInputState,
        };

        for seq in [9, 11] {
            let home = isolate_orca_home();
            let _writer =
                history::SessionWriter::start(home.path(), "mock", None, "alarm wake").unwrap();
            let saved = history::list_sessions(1).unwrap().remove(0);
            let mut snapshot = crate::hosted_child::tests::snapshot_with_child(1, 5);
            snapshot.tasks.clear();
            let id = SurfaceItemId::new();
            snapshot.items = vec![SurfaceItem::UserMessage {
                id: id.clone(),
                turn_id: SurfaceTurnId::new(),
                pinned: false,
                input: SurfaceUserInputState::Pending {
                    presentation: SurfaceInputPresentation::Visible {
                        text: DisplayText::new(ALARM_WAKE_PROMPT),
                    },
                    correlation_id: SurfaceInputCorrelationId::try_from_bytes(
                        *uuid::Uuid::now_v7().as_bytes(),
                    )
                    .unwrap(),
                },
                origin: SurfaceItemOrigin::UserInput,
            }];
            snapshot.transcript_positions = std::collections::BTreeMap::from([(
                format!("item:{}", id.as_str()),
                SequenceNumber::new(10),
            )])
            .into();
            let rows = reopen(&snapshot, &saved.session_id);
            assert!(
                matches!(rows.as_slice(), [row] if row.is_alarm_wake_note()),
                "{rows:?}"
            );

            let mut alarm = delivery("alarm", "Alarm due: check CI", None);
            alarm.kind = DeliveryKind::Alarm;
            alarm.surface_seq = Some(seq);
            append_saved_delivery(&saved.path, &alarm, "<alarm>check CI</alarm>");
            let rows = reopen(&snapshot, &saved.session_id);
            assert!(
                matches!(rows.as_slice(), [ChatMessage::Delivery(row)] if row.label == alarm.label),
                "{rows:?}"
            );
        }
    }

    #[test]
    fn raw_reopen_places_two_reports_and_an_alarm_at_their_saved_messages() {
        use orca_runtime::{runtime_host::ALARM_WAKE_PROMPT, schedules::delivery::DeliveryKind};
        for alarm_first in [false, true] {
            let home = isolate_orca_home();
            let mut writer =
                history::SessionWriter::start(home.path(), "mock", None, "raw").unwrap();
            writer.enter_turn(orca_core::thread_identity::TurnId::new());
            let saved = history::list_sessions(1).unwrap().remove(0);
            append_saved_delivery(
                &saved.path,
                &delivery("r1", "Report one", None),
                DELIVERY_REPORT_NOTICE,
            );
            let mut alarm = delivery("a1", "Alarm due: check CI", None);
            alarm.kind = DeliveryKind::Alarm;
            let wake = Message::user(ALARM_WAKE_PROMPT.into());
            if !alarm_first {
                writer.append_message(&wake).unwrap();
            }
            append_saved_delivery(&saved.path, &alarm, "<alarm>check CI</alarm>");
            if alarm_first {
                writer.append_message(&wake).unwrap();
            }
            writer
                .append_message(&Message::user("next".into()))
                .unwrap();
            append_saved_delivery(
                &saved.path,
                &delivery("r2", "Report two", None),
                "unreadable report body",
            );
            writer.append_message(&wake).unwrap();
            let mut snapshot = crate::hosted_child::tests::snapshot_with_child(1, 5);
            snapshot.tasks.clear();
            let rows = reopen(&snapshot, &saved.session_id);
            let export = home.path().join("export.jsonl");
            history::SessionStore::new()
                .export_session(&saved.session_id, &export)
                .unwrap();
            let exported = std::fs::read_to_string(export).unwrap();
            assert_eq!(exported.matches("runtime.delivery.presented").count(), 3);
            assert!(exported.contains(DELIVERY_REPORT_NOTICE.lines().next().unwrap()));
            assert!(
                matches!(rows.as_slice(), [ChatMessage::Delivery(first), ChatMessage::Delivery(alarm), ChatMessage::User(next), ChatMessage::Delivery(second), ChatMessage::System { text, .. }] if first.label == "Report one" && first.body.as_deref() == Some("Findings") && alarm.label == "Alarm due: check CI" && next == "next" && second.label == "Report two" && second.body.is_none() && text == crate::state_reducer::ALARM_WAKE_NOTE),
                "{rows:?}"
            );
        }
    }
}
