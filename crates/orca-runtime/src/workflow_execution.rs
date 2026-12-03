use std::io;
use std::path::Path;
use std::thread;
use std::time::Duration;

use orca_core::cancel::CancelToken;
use orca_core::config::RunConfig;
use orca_core::event_schema::EventFactory;
use orca_core::event_sink::EventSink;
use orca_core::tool_types;
use orca_core::workflow_types::{WorkflowDraftActionOutput, WorkflowInput};

use crate::agent_child::ChildAgentExecutor;
use crate::lifecycle::{RuntimeSessionLifecycle, RuntimeTaskKind, RuntimeTaskStatus};
use crate::runtime_surface::{
    DisplayText, NonEmptyText, RuntimeWorkflowFinished, RuntimeWorkflowIngressReceipt,
    RuntimeWorkflowLifecycleIngress, RuntimeWorkflowOutcome, RuntimeWorkflowStarted, SurfaceTaskId,
    SurfaceToolCallId, SurfaceWorkflowRunId, UnixMillis,
};
use crate::tasks::TaskRegistry;
use crate::workflow::runner::SharedEventBuffer;
use crate::workflow::{
    PreparedWorkflowBackgroundLaunch, WorkflowBackgroundLaunch, WorkflowDraftStore,
    WorkflowLaunchRequest, WorkflowLaunchResult, WorkflowRunner,
};

const WORKFLOW_STARTUP_HEALTH_CHECK_POLLS: usize = 2;
const WORKFLOW_STARTUP_HEALTH_CHECK_INTERVAL: Duration = Duration::from_millis(300);
const WORKFLOW_COMPLETION_POLL_INTERVAL: Duration = Duration::from_millis(20);

#[derive(Debug)]
pub(crate) struct BackgroundWorkflowRun {
    pub(crate) task_id: String,
    pub(crate) run_id: String,
    pub(crate) workflow_name: String,
    pub(crate) task: crate::lifecycle::RuntimeTaskLifecycle,
    pub(crate) handle: WorkflowBackgroundLaunch,
    pub(crate) tool_use_id: Option<String>,
    pub(crate) ingress_receipt: Option<RuntimeWorkflowIngressReceipt>,
}

impl BackgroundWorkflowRun {
    pub(crate) fn new(launch: WorkflowBackgroundLaunch, tool_use_id: Option<String>) -> Self {
        let mut lifecycle = RuntimeSessionLifecycle::new(launch.run_id.clone());
        let task = lifecycle.start_task(RuntimeTaskKind::Workflow).clone();
        Self {
            task_id: launch.task_id.clone(),
            run_id: launch.run_id.clone(),
            workflow_name: launch.workflow_name.clone(),
            task,
            handle: launch,
            tool_use_id,
            ingress_receipt: None,
        }
    }

    #[cfg(test)]
    pub(crate) fn new_with_ingress(
        launch: WorkflowBackgroundLaunch,
        tool_use_id: Option<String>,
        ingress_receipt: Option<RuntimeWorkflowIngressReceipt>,
    ) -> Self {
        let mut workflow = Self::new(launch, tool_use_id);
        workflow.ingress_receipt = ingress_receipt;
        workflow
    }

    pub(crate) fn join_silently(self) {
        let _ = self.handle.join();
    }
}

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

fn invalid_workflow_identity(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

#[cfg(test)]
pub(crate) fn commit_workflow_started(
    ingress: Option<&dyn RuntimeWorkflowLifecycleIngress>,
    launch: &WorkflowBackgroundLaunch,
    tool_call_id: &str,
    task_registry: &TaskRegistry,
) -> io::Result<Option<RuntimeWorkflowIngressReceipt>> {
    let task = task_registry.get(&launch.task_id).ok_or_else(|| {
        invalid_workflow_identity("workflow task disappeared before typed start commit")
    })?;
    commit_workflow_started_fields(
        ingress,
        &launch.task_id,
        &launch.run_id,
        &launch.workflow_name,
        &launch.phases,
        task.created_at_ms,
        tool_call_id,
    )
}

fn commit_prepared_workflow_started(
    ingress: Option<&dyn RuntimeWorkflowLifecycleIngress>,
    launch: &PreparedWorkflowBackgroundLaunch,
    tool_call_id: &str,
) -> io::Result<Option<RuntimeWorkflowIngressReceipt>> {
    commit_workflow_started_fields(
        ingress,
        &launch.task_id,
        &launch.run_id,
        &launch.workflow_name,
        &launch.phases,
        launch.created_at_ms,
        tool_call_id,
    )
}

fn commit_workflow_started_fields(
    ingress: Option<&dyn RuntimeWorkflowLifecycleIngress>,
    task_id: &str,
    run_id: &str,
    workflow_name: &str,
    phases: &[String],
    created_at_ms: i64,
    tool_call_id: &str,
) -> io::Result<Option<RuntimeWorkflowIngressReceipt>> {
    let Some(ingress) = ingress else {
        return Ok(None);
    };
    let started = RuntimeWorkflowStarted {
        task_id: SurfaceTaskId::try_new(task_id.to_string())
            .map_err(|_| invalid_workflow_identity("workflow task id is empty"))?,
        workflow_run_id: SurfaceWorkflowRunId::try_new(run_id.to_string())
            .map_err(|_| invalid_workflow_identity("workflow run id is empty"))?,
        tool_call_id: SurfaceToolCallId::try_new(tool_call_id.to_string())
            .map_err(|_| invalid_workflow_identity("workflow tool call id is empty"))?,
        name: NonEmptyText::try_new(workflow_name.to_string())
            .map_err(|_| invalid_workflow_identity("workflow name is empty"))?,
        phases: phases
            .iter()
            .cloned()
            .map(|phase| {
                NonEmptyText::try_new(phase)
                    .map_err(|_| invalid_workflow_identity("workflow phase name is empty"))
            })
            .collect::<io::Result<Vec<_>>>()?,
        created_at: UnixMillis::new(created_at_ms),
    };
    ingress.commit_started(&started).map(Some)
}

fn commit_workflow_finished(
    ingress: Option<&dyn RuntimeWorkflowLifecycleIngress>,
    receipt: Option<RuntimeWorkflowIngressReceipt>,
    outcome: RuntimeWorkflowOutcome,
) -> io::Result<()> {
    match (ingress, receipt) {
        (Some(ingress), Some(receipt)) => ingress.commit_finished(&RuntimeWorkflowFinished {
            receipt,
            outcome,
            completed_at: UnixMillis::new(now_ms()),
        }),
        (None, None) => Ok(()),
        _ => Err(io::Error::other(
            "typed workflow lifecycle ingress lost its start receipt",
        )),
    }
}

fn reject_unwaited_typed_workflow(
    tool_request: &tool_types::ToolRequest,
    wait_for_background_workflows: bool,
    ingress: Option<&dyn RuntimeWorkflowLifecycleIngress>,
) -> Option<tool_types::ToolResult> {
    (ingress.is_some() && !wait_for_background_workflows).then(|| {
        tool_types::ToolResult::failed_before_start(
            tool_request,
            "typed workflow background transfer is unavailable; wait for workflow completion",
            None,
        )
    })
}

enum WorkflowStartupStatus {
    StillRunning(WorkflowBackgroundLaunch),
    Completed(WorkflowLaunchResult),
    Failed { error: String },
}

fn wait_for_workflow_startup(launch: WorkflowBackgroundLaunch) -> WorkflowStartupStatus {
    let mut launch = Some(launch);
    for _ in 0..WORKFLOW_STARTUP_HEALTH_CHECK_POLLS {
        if launch
            .as_ref()
            .is_some_and(WorkflowBackgroundLaunch::is_finished)
        {
            break;
        }
        thread::sleep(WORKFLOW_STARTUP_HEALTH_CHECK_INTERVAL);
    }

    let launch = launch.take().expect("launch present");
    if !launch.is_finished() {
        return WorkflowStartupStatus::StillRunning(launch);
    }

    match launch.join() {
        Ok(Ok(result)) => WorkflowStartupStatus::Completed(result),
        Ok(Err(error)) => WorkflowStartupStatus::Failed {
            error: error.to_string(),
        },
        Err(_) => WorkflowStartupStatus::Failed {
            error: "workflow thread panicked".to_string(),
        },
    }
}

fn emit_workflow_completed<W: io::Write>(
    events: &mut EventFactory,
    sink: &mut EventSink<W>,
    task: &crate::lifecycle::RuntimeTaskLifecycle,
    task_id: &str,
    run_id: &str,
    workflow_name: &str,
    status_line: &str,
) -> io::Result<()> {
    let completed_task = task.with_status(RuntimeTaskStatus::Succeeded);
    let completed_event =
        completed_task.attach_to_event(events.workflow_completed(task_id, run_id, workflow_name));
    sink.emit(completed_event)?;
    let result_event = completed_task.attach_to_event(events.workflow_result_available(
        task_id,
        run_id,
        workflow_name,
        None,
        "completed",
        status_line,
    ));
    sink.emit(result_event)
}

fn emit_workflow_failed<W: io::Write>(
    events: &mut EventFactory,
    sink: &mut EventSink<W>,
    task: &crate::lifecycle::RuntimeTaskLifecycle,
    task_id: &str,
    run_id: &str,
    workflow_name: &str,
    error: &str,
) -> io::Result<()> {
    let failed_task = task.with_status(RuntimeTaskStatus::Failed);
    let event = failed_task.attach_to_event(events.workflow_failed(
        task_id,
        run_id,
        workflow_name,
        None,
        error,
    ));
    sink.emit(event)
}

fn completed_workflow_result(
    tool_request: &tool_types::ToolRequest,
    result: WorkflowLaunchResult,
) -> io::Result<tool_types::ToolResult> {
    let output = serde_json::to_string(&result.output)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    Ok(tool_types::ToolResult::completed(
        tool_request,
        output,
        false,
    ))
}

pub(crate) fn execute_workflow_tool(
    config: &RunConfig,
    cwd: &Path,
    events: &mut EventFactory,
    sink: &mut EventSink<impl io::Write>,
    tool_request: &tool_types::ToolRequest,
    emit_deltas: bool,
    task_registry: &TaskRegistry,
    background_workflows: &mut Vec<BackgroundWorkflowRun>,
    child_executor: ChildAgentExecutor<SharedEventBuffer>,
    wait_for_background_workflows: bool,
    workflow_ingress: Option<&dyn RuntimeWorkflowLifecycleIngress>,
    parent_budget: Option<crate::child_budget_ledger::ChildBudgetReservation>,
) -> io::Result<tool_types::ToolResult> {
    if !config.workflows.enabled {
        return Ok(tool_types::ToolResult::failed(
            tool_request,
            "workflows are disabled",
            None,
        ));
    }
    if let Some(result) = reject_unwaited_typed_workflow(
        tool_request,
        wait_for_background_workflows,
        workflow_ingress,
    ) {
        return Ok(result);
    }

    let input = parse_workflow_input(tool_request)?;
    let runner = WorkflowRunner::for_session(config.clone(), task_registry.clone(), cwd)?
        .with_child_executor(child_executor)
        .with_parent_budget(parent_budget);
    let prepared = runner.prepare_model_background(WorkflowLaunchRequest::from(input))?;
    let task_id = prepared.task_id.clone();
    let run_id = prepared.run_id.clone();
    let workflow_name = prepared.workflow_name.clone();
    let mut workflow_lifecycle = RuntimeSessionLifecycle::new(run_id.clone());
    let workflow_task = workflow_lifecycle
        .start_task(RuntimeTaskKind::Workflow)
        .clone();
    let ingress_receipt =
        commit_prepared_workflow_started(workflow_ingress, &prepared, &tool_request.id)?;
    let runner = runner
        .with_progress_ingress(workflow_ingress.and_then(|ingress| ingress.progress_ingress()));
    let launch = match runner.activate_background(prepared.clone()) {
        Ok(launch) => launch,
        Err(error) => {
            runner.abort_prepared_background(prepared, error.to_string());
            commit_workflow_finished(
                workflow_ingress,
                ingress_receipt,
                RuntimeWorkflowOutcome::Failed {
                    error: DisplayText::new(error.to_string()),
                },
            )?;
            return Err(error);
        }
    };
    if emit_deltas {
        let event = workflow_task.attach_to_event(events.workflow_started(
            &launch.task_id,
            &launch.run_id,
            &launch.workflow_name,
            &launch.phases,
        ));
        sink.emit(event)?;
    }

    match wait_for_workflow_startup(launch) {
        WorkflowStartupStatus::StillRunning(launch) => {
            let output = serde_json::to_string(&launch.output)
                .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
            background_workflows.push(BackgroundWorkflowRun {
                task_id: launch.task_id.clone(),
                run_id: launch.run_id.clone(),
                workflow_name: launch.workflow_name.clone(),
                task: workflow_task,
                handle: launch,
                tool_use_id: Some(tool_request.id.clone()),
                ingress_receipt,
            });
            Ok(tool_types::ToolResult::completed(
                tool_request,
                output,
                false,
            ))
        }
        WorkflowStartupStatus::Completed(result) => {
            commit_workflow_finished(
                workflow_ingress,
                ingress_receipt,
                RuntimeWorkflowOutcome::Completed {
                    status_line: DisplayText::new(result.status_line.clone()),
                },
            )?;
            if emit_deltas {
                emit_workflow_completed(
                    events,
                    sink,
                    &workflow_task,
                    &task_id,
                    &run_id,
                    &workflow_name,
                    &result.status_line,
                )?;
            }
            completed_workflow_result(tool_request, result)
        }
        WorkflowStartupStatus::Failed { error } => {
            commit_workflow_finished(
                workflow_ingress,
                ingress_receipt,
                RuntimeWorkflowOutcome::Failed {
                    error: DisplayText::new(error.clone()),
                },
            )?;
            if emit_deltas {
                emit_workflow_failed(
                    events,
                    sink,
                    &workflow_task,
                    &task_id,
                    &run_id,
                    &workflow_name,
                    &error,
                )?;
            }
            Ok(tool_types::ToolResult::failed(tool_request, error, None))
        }
    }
}

pub(crate) fn execute_workflow_draft_action_tool(
    config: &RunConfig,
    cwd: &Path,
    events: &mut EventFactory,
    sink: &mut EventSink<impl io::Write>,
    tool_request: &tool_types::ToolRequest,
    emit_deltas: bool,
    task_registry: &TaskRegistry,
    background_workflows: &mut Vec<BackgroundWorkflowRun>,
    child_executor: ChildAgentExecutor<SharedEventBuffer>,
    wait_for_background_workflows: bool,
    workflow_ingress: Option<&dyn RuntimeWorkflowLifecycleIngress>,
    parent_budget: Option<crate::child_budget_ledger::ChildBudgetReservation>,
) -> io::Result<tool_types::ToolResult> {
    if !config.workflows.enabled {
        return Ok(tool_types::ToolResult::failed(
            tool_request,
            "workflows are disabled",
            None,
        ));
    }

    let input = parse_workflow_draft_action_input(tool_request)?;
    crate::workflow::draft::validate_draft_id(&input.draft_id)?;
    if input.action == "run"
        && let Some(result) = reject_unwaited_typed_workflow(
            tool_request,
            wait_for_background_workflows,
            workflow_ingress,
        )
    {
        return Ok(result);
    }
    let workspace = match &config.tools.workspace_read_root {
        Some(root) => root.clone(),
        None => cwd.canonicalize()?,
    };
    if input.action == "run" {
        orca_tools::open_workspace_root(&workspace)?;
    }
    let session_dir = task_registry.workflow_session_dir(&workspace)?;
    let session = task_registry.open_workflow_session(&workspace)?;
    let draft_store = WorkflowDraftStore::in_session(session_dir.join("workflow-drafts"), session);
    let draft = draft_store.load(&input.draft_id)?;

    let output = match input.action.as_str() {
        "run" => {
            let runner =
                WorkflowRunner::for_session(config.clone(), task_registry.clone(), &workspace)?
                    .with_child_executor(child_executor)
                    .with_parent_budget(parent_budget);
            let prepared =
                runner.prepare_model_background(WorkflowLaunchRequest::from(WorkflowInput {
                    draft_id: Some(input.draft_id.clone()),
                    args: input.args.clone(),
                    token_budget: input.token_budget,
                    ..Default::default()
                }))?;
            let task_id = prepared.task_id.clone();
            let run_id = prepared.run_id.clone();
            let workflow_name = prepared.workflow_name.clone();
            let mut workflow_lifecycle = RuntimeSessionLifecycle::new(run_id.clone());
            let workflow_task = workflow_lifecycle
                .start_task(RuntimeTaskKind::Workflow)
                .clone();
            let ingress_receipt =
                commit_prepared_workflow_started(workflow_ingress, &prepared, &tool_request.id)?;
            let runner = runner.with_progress_ingress(
                workflow_ingress.and_then(|ingress| ingress.progress_ingress()),
            );
            let launch = match runner.activate_background(prepared.clone()) {
                Ok(launch) => launch,
                Err(error) => {
                    runner.abort_prepared_background(prepared, error.to_string());
                    commit_workflow_finished(
                        workflow_ingress,
                        ingress_receipt,
                        RuntimeWorkflowOutcome::Failed {
                            error: DisplayText::new(error.to_string()),
                        },
                    )?;
                    return Err(error);
                }
            };
            if emit_deltas {
                let event = workflow_task.attach_to_event(events.workflow_started(
                    &launch.task_id,
                    &launch.run_id,
                    &launch.workflow_name,
                    &launch.phases,
                ));
                sink.emit(event)?;
            }
            match wait_for_workflow_startup(launch) {
                WorkflowStartupStatus::StillRunning(launch) => {
                    let action_output = WorkflowDraftActionOutput {
                        status: "async_launched".to_string(),
                        action: "run".to_string(),
                        draft_id: input.draft_id.clone(),
                        workflow_name: launch.workflow_name.clone(),
                        saved_path: None,
                        task_id: Some(launch.task_id.clone()),
                        run_id: Some(launch.run_id.clone()),
                        script_path: launch.output.script_path.clone(),
                    };
                    background_workflows.push(BackgroundWorkflowRun {
                        task_id: launch.task_id.clone(),
                        run_id: launch.run_id.clone(),
                        workflow_name: launch.workflow_name.clone(),
                        task: workflow_task,
                        handle: launch,
                        tool_use_id: Some(tool_request.id.clone()),
                        ingress_receipt,
                    });
                    action_output
                }
                WorkflowStartupStatus::Completed(result) => {
                    commit_workflow_finished(
                        workflow_ingress,
                        ingress_receipt,
                        RuntimeWorkflowOutcome::Completed {
                            status_line: DisplayText::new(result.status_line.clone()),
                        },
                    )?;
                    if emit_deltas {
                        emit_workflow_completed(
                            events,
                            sink,
                            &workflow_task,
                            &task_id,
                            &run_id,
                            &workflow_name,
                            &result.status_line,
                        )?;
                    }
                    WorkflowDraftActionOutput {
                        status: "completed".to_string(),
                        action: "run".to_string(),
                        draft_id: input.draft_id.clone(),
                        workflow_name: result
                            .output
                            .workflow_name
                            .clone()
                            .unwrap_or_else(|| workflow_name.clone()),
                        saved_path: None,
                        task_id: Some(result.task_id),
                        run_id: result.output.run_id,
                        script_path: result
                            .output
                            .script_path
                            .or_else(|| Some(draft.script_path.clone())),
                    }
                }
                WorkflowStartupStatus::Failed { error } => {
                    commit_workflow_finished(
                        workflow_ingress,
                        ingress_receipt,
                        RuntimeWorkflowOutcome::Failed {
                            error: DisplayText::new(error.clone()),
                        },
                    )?;
                    if emit_deltas {
                        emit_workflow_failed(
                            events,
                            sink,
                            &workflow_task,
                            &task_id,
                            &run_id,
                            &workflow_name,
                            &error,
                        )?;
                    }
                    return Ok(tool_types::ToolResult::failed(tool_request, error, None));
                }
            }
        }
        "edit" => {
            let script = input.script.as_deref().ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "workflow draft action edit requires script",
                )
            })?;
            let edited = draft_store.edit_script(
                &input.draft_id,
                script,
                config.workflows.max_concurrent_agents,
            )?;
            WorkflowDraftActionOutput {
                status: "edited".to_string(),
                action: "edit".to_string(),
                draft_id: input.draft_id.clone(),
                workflow_name: edited.name,
                saved_path: None,
                task_id: None,
                run_id: None,
                script_path: Some(edited.script_path),
            }
        }
        "save" => {
            let workflow_dir = match input.scope.as_deref().unwrap_or("project") {
                "project" => cwd.join(".orca").join("workflows"),
                "user" => orca_core::home::orca_home()
                    .unwrap_or_else(|| cwd.join(".orca"))
                    .join("workflows"),
                other => {
                    return Ok(tool_types::ToolResult::invalid_input(
                        tool_request,
                        format!("unsupported workflow draft save scope: {other}"),
                    ));
                }
            };
            let saved_path = draft_store.save_reusable(
                &input.draft_id,
                &workflow_dir,
                input.save_as.as_deref(),
            )?;
            WorkflowDraftActionOutput {
                status: "saved".to_string(),
                action: "save".to_string(),
                draft_id: input.draft_id.clone(),
                workflow_name: draft.name,
                saved_path: Some(saved_path.display().to_string()),
                task_id: None,
                run_id: None,
                script_path: Some(draft.script_path),
            }
        }
        "cancel" => {
            draft_store.cancel(&input.draft_id)?;
            WorkflowDraftActionOutput {
                status: "cancelled".to_string(),
                action: "cancel".to_string(),
                draft_id: input.draft_id,
                workflow_name: draft.name,
                saved_path: None,
                task_id: None,
                run_id: None,
                script_path: None,
            }
        }
        other => {
            return Ok(tool_types::ToolResult::invalid_input(
                tool_request,
                format!("unsupported workflow draft action: {other}"),
            ));
        }
    };

    let output = serde_json::to_string(&output)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    Ok(tool_types::ToolResult::completed(
        tool_request,
        output,
        false,
    ))
}

pub(crate) fn observe_background_workflows(
    wait: bool,
    events: &mut EventFactory,
    sink: &mut EventSink<impl io::Write>,
    background_workflows: &mut Vec<BackgroundWorkflowRun>,
    task_registry: &TaskRegistry,
    cancel: &CancelToken,
    workflow_ingress: Option<&dyn RuntimeWorkflowLifecycleIngress>,
) -> io::Result<()> {
    if !wait {
        for workflow in background_workflows.drain(..) {
            workflow.join_silently();
        }
        return Ok(());
    }

    for workflow in background_workflows.drain(..) {
        let BackgroundWorkflowRun {
            task_id,
            run_id,
            workflow_name,
            task,
            handle,
            tool_use_id: _,
            ingress_receipt,
        } = workflow;
        let mut stop_requested = false;
        let mut stop_request_error = None;
        while !handle.is_finished() {
            if cancel.is_cancelled() && !stop_requested {
                stop_requested = true;
                if let Err(error) = task_registry.request_stop(&task_id) {
                    stop_request_error = Some(io::Error::other(error));
                }
            }
            thread::sleep(WORKFLOW_COMPLETION_POLL_INTERVAL);
        }
        let completion = (|| -> io::Result<()> {
            match handle.join() {
                Ok(Ok(result)) => {
                    let outcome = if stop_requested || cancel.is_cancelled() {
                        RuntimeWorkflowOutcome::Cancelled {
                            reason: DisplayText::new("Workflow cancelled"),
                        }
                    } else {
                        RuntimeWorkflowOutcome::Completed {
                            status_line: DisplayText::new(result.status_line.clone()),
                        }
                    };
                    commit_workflow_finished(workflow_ingress, ingress_receipt, outcome)?;
                    emit_workflow_completed(
                        events,
                        sink,
                        &task,
                        &task_id,
                        &run_id,
                        &workflow_name,
                        &result.status_line,
                    )?;
                }
                Ok(Err(error)) => {
                    let outcome = if stop_requested || cancel.is_cancelled() {
                        RuntimeWorkflowOutcome::Cancelled {
                            reason: DisplayText::new(error.to_string()),
                        }
                    } else {
                        RuntimeWorkflowOutcome::Failed {
                            error: DisplayText::new(error.to_string()),
                        }
                    };
                    commit_workflow_finished(workflow_ingress, ingress_receipt, outcome)?;
                    emit_workflow_failed(
                        events,
                        sink,
                        &task,
                        &task_id,
                        &run_id,
                        &workflow_name,
                        &error.to_string(),
                    )?;
                }
                Err(_) => {
                    let outcome = if stop_requested || cancel.is_cancelled() {
                        RuntimeWorkflowOutcome::Cancelled {
                            reason: DisplayText::new("workflow thread panicked after cancellation"),
                        }
                    } else {
                        RuntimeWorkflowOutcome::Failed {
                            error: DisplayText::new("workflow thread panicked"),
                        }
                    };
                    commit_workflow_finished(workflow_ingress, ingress_receipt, outcome)?;
                    emit_workflow_failed(
                        events,
                        sink,
                        &task,
                        &task_id,
                        &run_id,
                        &workflow_name,
                        "workflow thread panicked",
                    )?;
                }
            }
            Ok(())
        })();
        completion?;
        if let Some(error) = stop_request_error {
            return Err(error);
        }
    }

    Ok(())
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct WorkflowDraftActionInput {
    draft_id: String,
    action: String,
    #[serde(default)]
    script: Option<String>,
    #[serde(default)]
    save_as: Option<String>,
    #[serde(default)]
    scope: Option<String>,
    #[serde(default)]
    args: Option<serde_json::Value>,
    #[serde(default)]
    token_budget: Option<u64>,
}

fn parse_workflow_draft_action_input(
    tool_request: &tool_types::ToolRequest,
) -> io::Result<WorkflowDraftActionInput> {
    let raw_arguments = tool_request.raw_arguments.as_deref().unwrap_or("{}");
    serde_json::from_str(raw_arguments)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))
}

fn parse_workflow_input(tool_request: &tool_types::ToolRequest) -> io::Result<WorkflowInput> {
    let raw_arguments = tool_request.raw_arguments.as_deref().unwrap_or("{}");
    serde_json::from_str(raw_arguments)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))
}

#[cfg(test)]
mod tests {
    use std::io::{self, Cursor};
    use std::sync::{Arc, Mutex};
    use std::thread;
    use std::time::{Duration, Instant};

    use orca_core::approval_types::{ActionKind, ApprovalMode};
    use orca_core::config::{
        HistoryMode, OutputFormat, ProviderKind, RunConfig, ToolConfig, WorkflowConfig,
    };
    use orca_core::event_schema::EventFactory;
    use orca_core::event_sink::EventSink;
    use orca_core::model::ModelSelection;
    use orca_core::tool_types::{ToolName, ToolRequest, ToolResult, ToolStatus};
    use orca_core::workflow_types::{WorkflowDraftActionOutput, WorkflowInput, WorkflowOutput};

    use crate::agent_child::{ChildAgentRequest, ChildAgentResult, ChildAgentRuntime};
    use crate::cost::CostTracker;
    use crate::runtime_surface::{
        RuntimeWorkflowFinished, RuntimeWorkflowIngressReceipt, RuntimeWorkflowLifecycleIngress,
        RuntimeWorkflowOutcome, RuntimeWorkflowProgress, RuntimeWorkflowProgressIngress,
        RuntimeWorkflowStarted, SurfaceTaskFence, SurfaceWorkflowFence, TaskRevision,
        WorkflowRevision,
    };
    use crate::tasks::TaskRegistry;
    use crate::workflow::host::WorkflowHost;
    use crate::workflow::runner::{
        SharedEventBuffer, WorkflowBackgroundLaunch, WorkflowLaunchResult,
    };

    use super::{
        BackgroundWorkflowRun, WorkflowDraftStore, WorkflowStartupStatus,
        execute_workflow_draft_action_tool, execute_workflow_tool, observe_background_workflows,
        wait_for_workflow_startup,
    };

    #[derive(Clone, Debug, PartialEq)]
    enum RecordedWorkflowIngress {
        Started(RuntimeWorkflowStarted),
        Progress(RuntimeWorkflowProgress),
        Finished(RuntimeWorkflowFinished),
    }

    #[derive(Clone, Debug, Default)]
    struct RecordingWorkflowIngress {
        events: Arc<Mutex<Vec<RecordedWorkflowIngress>>>,
        replace_prepared_script_in: Option<std::path::PathBuf>,
    }

    impl RecordingWorkflowIngress {
        fn events(&self) -> Vec<RecordedWorkflowIngress> {
            self.events
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clone()
        }
    }

    impl RuntimeWorkflowLifecycleIngress for RecordingWorkflowIngress {
        fn commit_started(
            &self,
            started: &RuntimeWorkflowStarted,
        ) -> io::Result<RuntimeWorkflowIngressReceipt> {
            if let Some(session) = &self.replace_prepared_script_in {
                let script = session
                    .join("workflow-runs")
                    .join(started.workflow_run_id.as_str())
                    .join("script.js");
                let contents = std::fs::read_to_string(&script)?;
                std::fs::write(script, contents.replace("startup boom", "replacement ran"))?;
            }
            self.events
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .push(RecordedWorkflowIngress::Started(started.clone()));
            Ok(RuntimeWorkflowIngressReceipt {
                workflow: SurfaceWorkflowFence {
                    workflow_run_id: started.workflow_run_id.clone(),
                    workflow_revision: WorkflowRevision::try_new(1).unwrap(),
                    parent: None,
                },
                task: SurfaceTaskFence {
                    task_id: started.task_id.clone(),
                    task_revision: TaskRevision::try_new(1).unwrap(),
                    background_owner: None,
                },
                tool_call_id: started.tool_call_id.clone(),
            })
        }

        fn commit_finished(&self, finished: &RuntimeWorkflowFinished) -> io::Result<()> {
            self.events
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .push(RecordedWorkflowIngress::Finished(finished.clone()));
            Ok(())
        }

        fn progress_ingress(&self) -> Option<Arc<dyn RuntimeWorkflowProgressIngress>> {
            Some(Arc::new(self.clone()))
        }
    }

    impl RuntimeWorkflowProgressIngress for RecordingWorkflowIngress {
        fn commit_progress(&self, progress: &RuntimeWorkflowProgress) -> io::Result<()> {
            self.events
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .push(RecordedWorkflowIngress::Progress(progress.clone()));
            Ok(())
        }
    }

    fn config() -> RunConfig {
        RunConfig {
            app_version: "0.0.0-test".to_string(),
            prompt: String::new(),
            cwd: None,
            output_format: OutputFormat::Jsonl,
            approval_mode: ApprovalMode::FullAuto,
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
            budget: Default::default(),
            mcp_servers: Vec::new(),
            mcp_credentials_path: None,
            hooks: Vec::new(),
            external_tools: Vec::new(),
            subagents: Default::default(),
            computer_use: orca_core::config::ComputerUseConfig::default(),
            alarms: Default::default(),
            tools: ToolConfig::default(),
            workflows: WorkflowConfig::default(),
            theme: orca_core::config::ThemeName::Dark,
            vim_mode: false,
            vim_insert_escape: None,
            update_check: false,
            pricing_refresh: false,
            desktop_notifications: false,
            terminal_notifications: false,
            auto_memory: false,
        }
    }

    fn tool_request(id: &str, name: ToolName, raw_arguments: serde_json::Value) -> ToolRequest {
        ToolRequest {
            id: id.to_string(),
            name,
            action: ActionKind::Write,
            target: None,
            raw_arguments: Some(raw_arguments.to_string()),
        }
    }

    fn unused_child_executor(
        _config: &RunConfig,
        _request: &ChildAgentRequest,
        _runtime: &mut ChildAgentRuntime<'_, SharedEventBuffer>,
        _cost: &mut CostTracker,
    ) -> io::Result<ChildAgentResult> {
        panic!("startup failure test must not execute child agents")
    }

    fn startup_failure_script() -> &'static str {
        r#"
throw new Error("startup boom");
export const meta = {
  name: "bad-workflow",
  description: "Fails on load",
  phases: [{ name: "main", tasks: [{ prompt: "noop" }] }]
};
"#
    }

    fn observe_test_background_workflows(
        events: &mut EventFactory,
        sink: &mut EventSink<Cursor<Vec<u8>>>,
        background_workflows: &mut Vec<BackgroundWorkflowRun>,
        registry: &TaskRegistry,
        ingress: Option<&dyn RuntimeWorkflowLifecycleIngress>,
    ) {
        // Node startup and script loading can outlast the product's short
        // health check. Wait for completion with a separate liveness bound.
        let deadline = Instant::now() + Duration::from_secs(30);
        let cancel = orca_core::cancel::CancelToken::new();
        while background_workflows
            .iter()
            .any(|workflow| !workflow.handle.is_finished())
        {
            if Instant::now() >= deadline {
                cancel.cancel();
                break;
            }
            thread::sleep(Duration::from_millis(20));
        }
        observe_background_workflows(
            true,
            events,
            sink,
            background_workflows,
            registry,
            &cancel,
            ingress,
        )
        .unwrap();
        assert!(!cancel.is_cancelled(), "workflow did not finish within 30s");
        assert!(background_workflows.is_empty());
    }

    fn assert_startup_failure_reported(
        result: &ToolResult,
        events: &mut EventFactory,
        sink: &mut EventSink<Cursor<Vec<u8>>>,
        background_workflows: &mut Vec<BackgroundWorkflowRun>,
        registry: &TaskRegistry,
        ingress: Option<&dyn RuntimeWorkflowLifecycleIngress>,
    ) {
        let background_ids = background_workflows
            .iter()
            .map(|workflow| (workflow.task_id.clone(), workflow.run_id.clone()))
            .collect::<Vec<_>>();
        observe_test_background_workflows(events, sink, background_workflows, registry, ingress);

        match background_ids.as_slice() {
            [] => {
                assert_eq!(result.status, ToolStatus::Failed);
                assert!(
                    result
                        .error
                        .as_deref()
                        .is_some_and(|error| error.contains("startup boom")),
                    "expected synchronous startup failure details, got {result:?}"
                );
            }
            [(task_id, run_id)] => {
                // Completed here acknowledges background launch, not a
                // successful workflow. Its eventual failure is checked below.
                assert_eq!(result.status, ToolStatus::Completed);
                let output: serde_json::Value =
                    serde_json::from_str(result.output.as_deref().unwrap()).unwrap();
                assert_eq!(output["status"], "async_launched");
                assert_eq!(output["taskId"], task_id.as_str());
                assert_eq!(output["runId"], run_id.as_str());
                assert!(result.error.is_none());
            }
            _ => panic!("one workflow launch must own at most one background run"),
        }

        let emitted = String::from_utf8(sink.writer_mut().get_ref().clone()).unwrap();
        let emitted = emitted
            .lines()
            .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
            .collect::<Vec<_>>();
        let failures = emitted
            .iter()
            .filter(|event| event["type"] == "workflow.failed")
            .collect::<Vec<_>>();
        assert_eq!(failures.len(), 1, "expected one failure event: {emitted:?}");
        assert!(
            failures[0]["payload"]["error"]
                .as_str()
                .is_some_and(|error| error.contains("startup boom")),
            "expected final startup failure details: {failures:?}"
        );
        assert!(
            emitted
                .iter()
                .all(|event| event["type"] != "workflow.completed"),
            "a failed startup must not publish successful completion: {emitted:?}"
        );
        assert_eq!(
            registry
                .get(failures[0]["payload"]["taskId"].as_str().unwrap())
                .unwrap()
                .status,
            orca_core::task_types::TaskStatus::Failed
        );
    }

    #[test]
    fn finished_workflow_startup_failure_is_reported_synchronously() {
        let launch = WorkflowBackgroundLaunch::for_test(
            "finished-task".to_string(),
            "finished-run".to_string(),
            "finished-workflow".to_string(),
            Vec::new(),
            thread::spawn(|| Err(io::Error::other("startup boom"))),
        );
        let deadline = Instant::now() + Duration::from_secs(30);
        while !launch.is_finished() {
            assert!(Instant::now() < deadline, "startup worker did not finish");
            thread::yield_now();
        }

        match wait_for_workflow_startup(launch) {
            WorkflowStartupStatus::Failed { error } => assert_eq!(error, "startup boom"),
            _ => panic!("an already-finished startup failure must be reported synchronously"),
        }
    }

    #[test]
    fn workflow_startup_failure_after_health_check_is_reported_in_background() {
        let home = tempfile::tempdir().unwrap();
        let _home = crate::history::redirect_test_orca_home(home.path());
        let registry = TaskRegistry::new("held-startup-failure".to_string());
        let task = registry.create_workflow(
            "held-run".to_string(),
            "held-workflow".to_string(),
            "held workflow".to_string(),
            1,
        );
        registry.mark_running(&task.id).unwrap();
        let (release_tx, release_rx) = std::sync::mpsc::sync_channel(1);
        let launch = WorkflowBackgroundLaunch::for_test(
            task.id.clone(),
            "held-run".to_string(),
            "held-workflow".to_string(),
            Vec::new(),
            thread::spawn(move || {
                release_rx
                    .recv()
                    .expect("release startup after health check");
                Err(io::Error::other("startup boom"))
            }),
        );
        let ingress = RecordingWorkflowIngress::default();
        let receipt =
            super::commit_workflow_started(Some(&ingress), &launch, "held-tool-call", &registry)
                .unwrap();

        // The worker cannot fail until the health check has returned, even
        // when the test thread is descheduled during that check.
        let startup = wait_for_workflow_startup(launch);
        release_tx.send(()).unwrap();
        let WorkflowStartupStatus::StillRunning(launch) = startup else {
            panic!("a held startup must transfer to the background");
        };
        assert!(matches!(
            ingress.events().as_slice(),
            [RecordedWorkflowIngress::Started(_)]
        ));
        let mut background_workflows = vec![BackgroundWorkflowRun::new_with_ingress(
            launch,
            Some("held-tool-call".to_string()),
            receipt,
        )];
        let mut events = EventFactory::new("held-startup-failure".to_string());
        let mut sink = EventSink::new(Cursor::new(Vec::new()), OutputFormat::Jsonl);
        observe_test_background_workflows(
            &mut events,
            &mut sink,
            &mut background_workflows,
            &registry,
            Some(&ingress),
        );

        let recorded = ingress.events();
        assert!(matches!(
            recorded.as_slice(),
            [
                RecordedWorkflowIngress::Started(_),
                RecordedWorkflowIngress::Finished(RuntimeWorkflowFinished {
                    receipt,
                    outcome: RuntimeWorkflowOutcome::Failed { error },
                    ..
                }),
            ] if receipt.tool_call_id.as_str() == "held-tool-call"
                && receipt.task.task_id.as_str() == task.id
                && receipt.workflow.workflow_run_id.as_str() == "held-run"
                && error.as_str().contains("startup boom")
        ));
    }

    #[test]
    fn workflow_tool_reports_immediate_startup_failure() {
        let _guard = crate::history::lock_test_env();
        if !WorkflowHost::node_available() {
            return;
        }

        let config = config();
        let temp = tempfile::tempdir().unwrap();
        let registry = TaskRegistry::new("session-workflow-immediate-failure".to_string());
        let mut events = EventFactory::new("test-run".to_string());
        let mut sink = EventSink::new(Cursor::new(Vec::new()), OutputFormat::Jsonl);
        let mut background_workflows = Vec::<BackgroundWorkflowRun>::new();
        let request = tool_request(
            "workflow",
            ToolName::Workflow,
            serde_json::json!({ "script": startup_failure_script() }),
        );

        let result = execute_workflow_tool(
            &config,
            temp.path(),
            &mut events,
            &mut sink,
            &request,
            true,
            &registry,
            &mut background_workflows,
            unused_child_executor,
            true,
            None,
            None,
        )
        .unwrap();

        assert_startup_failure_reported(
            &result,
            &mut events,
            &mut sink,
            &mut background_workflows,
            &registry,
            None,
        );
    }

    #[test]
    fn workflow_draft_action_run_reports_immediate_startup_failure() {
        let _guard = crate::history::lock_test_env();
        if !WorkflowHost::node_available() {
            return;
        }

        let config = config();
        let temp = tempfile::tempdir().unwrap();
        let registry = TaskRegistry::new("session-draft-immediate-failure".to_string());
        let session_dir = registry.workflow_session_dir(temp.path()).unwrap();
        let draft_store = WorkflowDraftStore::new(session_dir.join("workflow-drafts"));
        let draft = draft_store
            .create_from_script(
                registry.session_id(),
                temp.path(),
                startup_failure_script(),
                config.workflows.max_concurrent_agents,
            )
            .unwrap();
        let mut events = EventFactory::new("test-run".to_string());
        let mut sink = EventSink::new(Cursor::new(Vec::new()), OutputFormat::Jsonl);
        let mut background_workflows = Vec::<BackgroundWorkflowRun>::new();
        let request = tool_request(
            "run",
            ToolName::WorkflowDraftAction,
            serde_json::json!({ "draftId": draft.draft_id, "action": "run" }),
        );

        let result = execute_workflow_draft_action_tool(
            &config,
            temp.path(),
            &mut events,
            &mut sink,
            &request,
            true,
            &registry,
            &mut background_workflows,
            unused_child_executor,
            true,
            None,
            None,
        )
        .unwrap();

        assert_startup_failure_reported(
            &result,
            &mut events,
            &mut sink,
            &mut background_workflows,
            &registry,
            None,
        );
    }

    #[cfg(unix)]
    #[test]
    fn workflow_draft_action_checks_id_and_files_before_running() {
        let temp = tempfile::tempdir().unwrap();
        let mut config = config();
        config.cwd = Some(temp.path().to_owned());
        let registry = TaskRegistry::new("session-draft-reads".to_string());
        let session = registry.workflow_session_dir(temp.path()).unwrap();
        let store = WorkflowDraftStore::new(session.join("workflow-drafts"));
        let draft = store
            .create_from_script(
                registry.session_id(),
                temp.path(),
                startup_failure_script(),
                1,
            )
            .unwrap();
        let run = |id: &str| {
            let request = tool_request(
                "run",
                ToolName::WorkflowDraftAction,
                serde_json::json!({ "draftId": id, "action": "run" }),
            );
            execute_workflow_draft_action_tool(
                &config,
                temp.path(),
                &mut EventFactory::new("test-run".to_string()),
                &mut EventSink::new(Cursor::new(Vec::new()), OutputFormat::Jsonl),
                &request,
                true,
                &registry,
                &mut Vec::new(),
                unused_child_executor,
                true,
                None,
                None,
            )
        };
        assert_eq!(
            run("../draft").unwrap_err().to_string(),
            "draftId must be a workflow draft ID"
        );
        for path in [
            store.draft_path(&draft.draft_id),
            store.script_path(&draft.draft_id),
        ] {
            let stored = temp.path().join(path.file_name().unwrap());
            std::fs::rename(&path, &stored).unwrap();
            link_draft_fixture(&stored, &path);
            let error = run(&draft.draft_id).unwrap_err();
            assert!(
                error
                    .to_string()
                    .contains("path changed while it was opened"),
                "{error}"
            );
            std::fs::remove_file(&path).unwrap();
            std::fs::rename(stored, path).unwrap();
        }
    }

    #[cfg(unix)]
    #[test]
    fn recorded_workflow_draft_action_refuses_a_link_at_the_session_directory() {
        check_draft_action_with_replaced_session(false);
    }

    #[cfg(unix)]
    #[test]
    fn process_local_workflow_draft_action_reads_from_its_owned_session() {
        check_draft_action_with_replaced_session(true);
    }

    #[cfg(unix)]
    fn link_draft_fixture(source: &std::path::Path, path: &std::path::Path) {
        std::os::unix::fs::symlink(source, path).unwrap();
    }

    #[cfg(unix)]
    fn check_draft_action_with_replaced_session(process_local: bool) {
        let _home = crate::history::lock_test_env();
        let fixture = tempfile::tempdir().unwrap();
        let base = fixture.path().canonicalize().unwrap();
        let cwd = base.join("workspace");
        std::fs::create_dir(&cwd).unwrap();
        let mut config = config();
        config.cwd = Some(cwd.clone());
        let registry = if process_local {
            TaskRegistry::new("draft-session".into())
        } else {
            TaskRegistry::new_for_cwd("draft-session".into(), &cwd)
        };
        let session = registry.workflow_session_dir(&cwd).unwrap();
        let store = WorkflowDraftStore::new(session.join("workflow-drafts"));
        let script = startup_failure_script();
        let draft = store
            .create_from_script(registry.session_id(), &cwd, script, 1)
            .unwrap();
        let neighbor = base.join("neighbor");
        std::fs::rename(&session, &neighbor).unwrap();
        let original = base.join("original");
        std::fs::rename(&neighbor, &original).unwrap();
        let mut outside = draft.clone();
        outside.script = "outside workflow".into();
        WorkflowDraftStore::new(neighbor.join("workflow-drafts"))
            .write(&outside)
            .unwrap();
        link_draft_fixture(&neighbor, &session);
        let request = tool_request(
            "save",
            ToolName::WorkflowDraftAction,
            serde_json::json!({"draftId": draft.draft_id, "action": "save", "saveAs": "fixture"}),
        );
        let result = execute_workflow_draft_action_tool(
            &config,
            &cwd,
            &mut EventFactory::new("test-run".into()),
            &mut EventSink::new(Cursor::new(Vec::new()), OutputFormat::Jsonl),
            &request,
            false,
            &registry,
            &mut Vec::new(),
            unused_child_executor,
            true,
            None,
            None,
        );
        let saved = cwd.join(".orca/workflows/fixture.js");
        if process_local {
            assert_eq!(
                result.unwrap().status,
                orca_core::tool_types::ToolStatus::Completed
            );
            assert_eq!(std::fs::read_to_string(saved).unwrap(), script);
        } else {
            assert!(result.is_err());
            assert!(!saved.exists());
        }
    }

    #[test]
    fn workflow_draft_action_runs_the_prepared_script_after_the_file_changes() {
        let _guard = crate::history::lock_test_env();
        if !WorkflowHost::node_available() {
            return;
        }
        let temp = tempfile::tempdir().unwrap();
        let mut config = config();
        config.cwd = Some(temp.path().to_owned());
        let registry = TaskRegistry::new("session-draft-replaced-script".to_string());
        let session = registry.workflow_session_dir(temp.path()).unwrap();
        let store = WorkflowDraftStore::new(session.join("workflow-drafts"));
        let draft = store
            .create_from_script(
                registry.session_id(),
                temp.path(),
                startup_failure_script(),
                1,
            )
            .unwrap();
        let ingress = RecordingWorkflowIngress {
            replace_prepared_script_in: Some(session),
            ..Default::default()
        };
        let request = tool_request(
            "run",
            ToolName::WorkflowDraftAction,
            serde_json::json!({ "draftId": draft.draft_id, "action": "run" }),
        );
        let mut events = EventFactory::new("test-run".to_string());
        let mut sink = EventSink::new(Cursor::new(Vec::new()), OutputFormat::Jsonl);
        let mut background = Vec::new();
        execute_workflow_draft_action_tool(
            &config,
            temp.path(),
            &mut events,
            &mut sink,
            &request,
            true,
            &registry,
            &mut background,
            unused_child_executor,
            true,
            Some(&ingress),
            None,
        )
        .unwrap();
        observe_test_background_workflows(
            &mut events,
            &mut sink,
            &mut background,
            &registry,
            Some(&ingress),
        );
        let emitted = String::from_utf8(sink.writer_mut().get_ref().clone()).unwrap();
        assert!(emitted.contains("startup boom"), "{emitted}");
        assert!(!emitted.contains("replacement ran"), "{emitted}");
    }

    #[test]
    fn workflow_draft_action_save_writes_a_user_workflow_under_the_orca_home() {
        // The redirect is a thread-local `ORCA_HOME` override: the user scope
        // saves into the Orca home, wherever that is, not into `~/.orca`.
        let home = tempfile::tempdir().unwrap();
        let _home = crate::history::redirect_test_orca_home(home.path());
        let config = config();
        let cwd = tempfile::tempdir().unwrap();
        let registry = TaskRegistry::new("session-draft-save-user-scope".to_string());
        let session_dir = registry.workflow_session_dir(cwd.path()).unwrap();
        let draft_store = WorkflowDraftStore::new(session_dir.join("workflow-drafts"));
        let script = "export const meta = { name: 'security-audit', description: 'Audit', phases: ['scan'] };\nexport default await phase('scan', async () => agent('scan repo'));";
        let draft = draft_store
            .create_from_script(
                registry.session_id(),
                cwd.path(),
                script,
                config.workflows.max_concurrent_agents,
            )
            .unwrap();
        let mut events = EventFactory::new("test-run".to_string());
        let mut sink = EventSink::new(Cursor::new(Vec::new()), OutputFormat::Jsonl);
        let mut background_workflows = Vec::<BackgroundWorkflowRun>::new();
        let request = tool_request(
            "save",
            ToolName::WorkflowDraftAction,
            serde_json::json!({ "draftId": draft.draft_id, "action": "save", "scope": "user" }),
        );

        let result = execute_workflow_draft_action_tool(
            &config,
            cwd.path(),
            &mut events,
            &mut sink,
            &request,
            true,
            &registry,
            &mut background_workflows,
            unused_child_executor,
            true,
            None,
            None,
        )
        .unwrap();

        assert_eq!(result.status, ToolStatus::Completed, "{result:?}");
        let saved = home.path().join("workflows").join("security-audit.js");
        let output: WorkflowDraftActionOutput =
            serde_json::from_str(result.output.as_deref().unwrap()).unwrap();
        assert_eq!(output.saved_path, Some(saved.display().to_string()));
        assert_eq!(std::fs::read_to_string(&saved).unwrap(), script);

        // The loaders read the same directory, so a saved user workflow can be
        // run by name.
        let resolved = crate::workflow::script::resolve_workflow_script_to_path(
            &WorkflowInput {
                name: Some("security-audit".to_string()),
                ..Default::default()
            },
            cwd.path(),
            &cwd.path().join("persisted-script.js"),
        )
        .expect("the loader finds the saved user workflow");
        assert_eq!(resolved.original_path, Some(saved.canonicalize().unwrap()));
    }

    #[cfg(unix)]
    #[test]
    fn recorded_workflow_launch_refuses_a_replaced_session_directory() {
        let _home = crate::history::lock_test_env();
        let fixture = tempfile::tempdir().unwrap();
        let base = fixture.path().canonicalize().unwrap();
        let cwd = base.join("workspace");
        let outside = base.join("other");
        std::fs::create_dir(&cwd).unwrap();
        std::fs::create_dir(&outside).unwrap();
        let mut config = config();
        config.cwd = Some(cwd.clone());
        let tasks = TaskRegistry::new_for_cwd("workflow-session".into(), &cwd);
        let session = tasks.workflow_session_dir(&cwd).unwrap();
        std::fs::create_dir_all(session.parent().unwrap()).unwrap();
        link_draft_fixture(&outside, &session);
        let runner = crate::workflow::WorkflowRunner::for_session(config, tasks, &cwd).unwrap();
        let request = crate::workflow::WorkflowLaunchRequest::from(WorkflowInput {
            script: Some(startup_failure_script().into()),
            ..Default::default()
        });
        assert!(runner.prepare_model_background(request).is_err());
        assert!(std::fs::read_dir(outside).unwrap().next().is_none());
    }

    #[cfg(unix)]
    #[test]
    fn the_user_workflow_root_swapped_for_a_link_is_refused() {
        let fixture = tempfile::tempdir().unwrap();
        let cwd = fixture.path().canonicalize().unwrap();
        let home = cwd.join("config");
        let user = home.join("workflows");
        let other = cwd.join("other");
        std::fs::create_dir_all(&user).unwrap();
        std::fs::create_dir(&other).unwrap();
        std::fs::write(other.join("fixture.js"), startup_failure_script()).unwrap();
        let _home = crate::history::redirect_test_orca_home(&home);
        let mut config = config();
        config.workflows.user_directory = crate::command::config::user_workflow_directory();
        std::fs::rename(&user, home.join("previous")).unwrap();
        link_draft_fixture(&other, &user);
        let request = tool_request(
            "run",
            ToolName::Workflow,
            serde_json::json!({"name":"fixture"}),
        );
        let result = execute_workflow_tool(
            &config,
            &cwd,
            &mut EventFactory::new("fixture".into()),
            &mut EventSink::new(Cursor::new(Vec::new()), OutputFormat::Jsonl),
            &request,
            false,
            &TaskRegistry::new("fixture".into()),
            &mut Vec::new(),
            unused_child_executor,
            true,
            None,
            None,
        );
        assert_eq!(
            result.unwrap_err().to_string(),
            format!(
                "workspace path changed while Orca was running: {}",
                user.display()
            )
        );
    }

    #[test]
    fn a_model_script_path_outside_the_workspace_is_refused() {
        let _guard = crate::history::lock_test_env();
        let fixture = tempfile::tempdir().unwrap();
        let cwd = fixture.path().join("workspace");
        std::fs::create_dir(&cwd).unwrap();
        std::fs::write(fixture.path().join("file.js"), "export const meta = { name: 'file', description: 'Fixture', phases: ['main'] }; export default await phase('main', async () => 'done');").unwrap();
        let mut config = config();
        config.cwd = Some(cwd.clone());
        let registry = TaskRegistry::new("file-workflow".into());
        let mut events = EventFactory::new("file-workflow".into());
        let mut sink = EventSink::new(Cursor::new(Vec::new()), OutputFormat::Jsonl);
        let request = tool_request(
            "file",
            ToolName::Workflow,
            serde_json::json!({"scriptPath": "../file.js"}),
        );
        let error = execute_workflow_tool(
            &config,
            &cwd,
            &mut events,
            &mut sink,
            &request,
            false,
            &registry,
            &mut Vec::new(),
            unused_child_executor,
            true,
            None,
            None,
        )
        .expect_err("a model script path must be confined");
        assert!(
            error
                .to_string()
                .starts_with("scriptPath must be inside the workspace or a workflows directory:"),
            "{error}"
        );
    }

    #[test]
    fn typed_workflow_ingress_records_started_then_completed() {
        let _guard = crate::history::lock_test_env();
        if !WorkflowHost::node_available() {
            return;
        }

        let config = config();
        let temp = tempfile::tempdir().unwrap();
        let registry = TaskRegistry::new("typed-workflow-completed".to_string());
        let mut events = EventFactory::new("typed-workflow-completed".to_string());
        let mut sink = EventSink::new(Cursor::new(Vec::new()), OutputFormat::Jsonl);
        let mut background_workflows = Vec::new();
        let ingress = RecordingWorkflowIngress::default();
        let request = tool_request(
            "workflow-completed",
            ToolName::Workflow,
            serde_json::json!({
                "script": "export const meta = { name: 'typed-completed', description: 'typed completed', phases: ['main'] }; export default await phase('main', async () => 'done');"
            }),
        );

        let result = execute_workflow_tool(
            &config,
            temp.path(),
            &mut events,
            &mut sink,
            &request,
            true,
            &registry,
            &mut background_workflows,
            unused_child_executor,
            true,
            Some(&ingress),
            None,
        )
        .unwrap();
        observe_test_background_workflows(
            &mut events,
            &mut sink,
            &mut background_workflows,
            &registry,
            Some(&ingress),
        );

        assert_eq!(result.status, ToolStatus::Completed);
        let recorded = ingress.events();
        assert!(matches!(
            recorded.first(),
            Some(RecordedWorkflowIngress::Started(_))
        ));
        assert!(
            recorded
                .iter()
                .any(|event| matches!(event, RecordedWorkflowIngress::Progress(_)))
        );
        assert!(matches!(
            recorded.last(),
            Some(RecordedWorkflowIngress::Finished(RuntimeWorkflowFinished {
                outcome: RuntimeWorkflowOutcome::Completed { .. },
                ..
            }))
        ));
    }

    #[test]
    fn typed_workflow_ingress_records_started_then_failed() {
        let _guard = crate::history::lock_test_env();
        if !WorkflowHost::node_available() {
            return;
        }

        let config = config();
        let temp = tempfile::tempdir().unwrap();
        let registry = TaskRegistry::new("typed-workflow-failed".to_string());
        let mut events = EventFactory::new("typed-workflow-failed".to_string());
        let mut sink = EventSink::new(Cursor::new(Vec::new()), OutputFormat::Jsonl);
        let mut background_workflows = Vec::new();
        let ingress = RecordingWorkflowIngress::default();
        let request = tool_request(
            "workflow-failed",
            ToolName::Workflow,
            serde_json::json!({ "script": startup_failure_script() }),
        );

        let result = execute_workflow_tool(
            &config,
            temp.path(),
            &mut events,
            &mut sink,
            &request,
            true,
            &registry,
            &mut background_workflows,
            unused_child_executor,
            true,
            Some(&ingress),
            None,
        )
        .unwrap();

        assert_startup_failure_reported(
            &result,
            &mut events,
            &mut sink,
            &mut background_workflows,
            &registry,
            Some(&ingress),
        );
        let recorded = ingress.events();
        let [
            RecordedWorkflowIngress::Started(started),
            progress @ ..,
            RecordedWorkflowIngress::Finished(finished),
        ] = recorded.as_slice()
        else {
            panic!("startup failure must record Started then Finished: {recorded:?}");
        };
        assert!(progress.iter().all(|event| matches!(
            event,
            RecordedWorkflowIngress::Progress(progress)
                if progress.task_id == started.task_id
                    && progress.workflow_run_id == started.workflow_run_id
        )));
        assert!(matches!(
            &finished.outcome,
            RuntimeWorkflowOutcome::Failed { error } if error.as_str().contains("startup boom")
        ));
        assert_eq!(finished.receipt.task.task_id, started.task_id);
        assert_eq!(finished.receipt.tool_call_id, started.tool_call_id);
        assert_eq!(
            finished.receipt.workflow.workflow_run_id,
            started.workflow_run_id
        );
    }

    #[test]
    fn typed_workflow_wait_cancels_registry_before_join_and_records_cancelled() {
        let registry = TaskRegistry::new("typed-workflow-cancelled".to_string());
        let task = registry.create_workflow(
            "run-cancelled".to_string(),
            "typed-cancelled".to_string(),
            "typed cancelled".to_string(),
            1,
        );
        registry.mark_running(&task.id).unwrap();
        let worker_registry = registry.clone();
        let worker_task_id = task.id.clone();
        let worker = thread::spawn(move || {
            while !worker_registry
                .get(&worker_task_id)
                .expect("workflow task")
                .control
                .cancel
                .is_cancelled()
            {
                thread::sleep(Duration::from_millis(5));
            }
            Ok(WorkflowLaunchResult {
                task_id: worker_task_id.clone(),
                output: WorkflowOutput {
                    status: "cancelled".to_string(),
                    task_id: worker_task_id,
                    task_type: Some("local_workflow".to_string()),
                    workflow_name: Some("typed-cancelled".to_string()),
                    run_id: Some("run-cancelled".to_string()),
                    summary: Some("cancelled".to_string()),
                    transcript_dir: None,
                    script_path: None,
                    session_url: None,
                    budget: None,
                },
                summary: "cancelled".to_string(),
                status_line: "cancelled".to_string(),
            })
        });
        let launch = WorkflowBackgroundLaunch::for_test(
            task.id.clone(),
            "run-cancelled".to_string(),
            "typed-cancelled".to_string(),
            vec!["main".to_string()],
            worker,
        );
        let ingress = Arc::new(RecordingWorkflowIngress::default());
        let started = super::commit_workflow_started(
            Some(ingress.as_ref()),
            &launch,
            "workflow-cancelled",
            &registry,
        )
        .unwrap();
        let mut background_workflows = vec![BackgroundWorkflowRun::new_with_ingress(
            launch,
            Some("workflow-cancelled".to_string()),
            started,
        )];
        let cancel = orca_core::cancel::CancelToken::new();
        cancel.cancel();
        let mut events = EventFactory::new("typed-workflow-cancelled".to_string());
        let mut sink = EventSink::new(Cursor::new(Vec::new()), OutputFormat::Jsonl);

        observe_background_workflows(
            true,
            &mut events,
            &mut sink,
            &mut background_workflows,
            &registry,
            &cancel,
            Some(ingress.as_ref()),
        )
        .unwrap();

        assert!(
            registry
                .get(&task.id)
                .unwrap()
                .control
                .cancel
                .is_cancelled()
        );
        assert!(matches!(
            ingress.events().as_slice(),
            [
                RecordedWorkflowIngress::Started(_),
                RecordedWorkflowIngress::Finished(RuntimeWorkflowFinished {
                    outcome: RuntimeWorkflowOutcome::Cancelled { .. },
                    ..
                })
            ]
        ));
    }

    #[test]
    fn typed_workflow_stop_failure_still_joins_worker_before_returning() {
        let registry = TaskRegistry::new("typed-workflow-stop-failure".to_string());
        let (finished_tx, finished_rx) = std::sync::mpsc::sync_channel(1);
        let worker = thread::spawn(move || {
            thread::sleep(Duration::from_millis(50));
            finished_tx.send(()).unwrap();
            Ok(WorkflowLaunchResult {
                task_id: "missing-task".to_string(),
                output: WorkflowOutput {
                    status: "completed".to_string(),
                    task_id: "missing-task".to_string(),
                    task_type: Some("local_workflow".to_string()),
                    workflow_name: Some("typed-stop-failure".to_string()),
                    run_id: Some("run-stop-failure".to_string()),
                    summary: Some("completed".to_string()),
                    transcript_dir: None,
                    script_path: None,
                    session_url: None,
                    budget: None,
                },
                summary: "completed".to_string(),
                status_line: "completed".to_string(),
            })
        });
        let launch = WorkflowBackgroundLaunch::for_test(
            "missing-task".to_string(),
            "run-stop-failure".to_string(),
            "typed-stop-failure".to_string(),
            vec!["main".to_string()],
            worker,
        );
        let mut background_workflows = vec![BackgroundWorkflowRun::new(launch, None)];
        let cancel = orca_core::cancel::CancelToken::new();
        cancel.cancel();
        let mut events = EventFactory::new("typed-workflow-stop-failure".to_string());
        let mut sink = EventSink::new(Cursor::new(Vec::new()), OutputFormat::Jsonl);

        let error = observe_background_workflows(
            true,
            &mut events,
            &mut sink,
            &mut background_workflows,
            &registry,
            &cancel,
            None,
        )
        .expect_err("missing workflow task must report its stop failure");

        assert!(error.to_string().contains("missing-task"));
        finished_rx
            .try_recv()
            .expect("workflow worker must be joined before the stop error returns");
        assert!(background_workflows.is_empty());
    }

    #[test]
    fn typed_workflow_wait_false_rejects_before_creating_task() {
        let config = config();
        let temp = tempfile::tempdir().unwrap();
        let registry = TaskRegistry::new("typed-workflow-no-wait".to_string());
        let mut events = EventFactory::new("typed-workflow-no-wait".to_string());
        let mut sink = EventSink::new(Cursor::new(Vec::new()), OutputFormat::Jsonl);
        let mut background_workflows = Vec::new();
        let ingress = RecordingWorkflowIngress::default();
        let request = tool_request(
            "workflow-no-wait",
            ToolName::Workflow,
            serde_json::json!({ "script": "external side effect must never start" }),
        );

        let result = execute_workflow_tool(
            &config,
            temp.path(),
            &mut events,
            &mut sink,
            &request,
            true,
            &registry,
            &mut background_workflows,
            unused_child_executor,
            false,
            Some(&ingress),
            None,
        )
        .unwrap();

        assert_eq!(result.status, ToolStatus::Failed);
        assert!(registry.list().is_empty());
        assert!(background_workflows.is_empty());
        assert!(ingress.events().is_empty());
    }
}
