use super::{RuntimeHostError, ScheduleControl, ThreadActor};
use crate::agent_controller::{AgentController, AgentLaunchRequest, AgentRunMode};
use crate::child_refusal::{RefusingApprovalHandler, RefusingPermissionHandler};
use crate::schedules::run::{LaunchEnd, StopCause, run_config, run_end, run_prompt};
use crate::schedules::{
    DueRun, LiveRun, RunEnd, RunRecord, ScheduleError, ScheduleStore, SchedulesView, Task,
};
use crate::tasks::TaskRegistry;
use chrono::{Local, Offset, TimeZone};
use orca_core::event_schema::RunStatus;
use orca_core::subagent_types::SubagentType;
use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

const MAX_SETTLED_RUNS: usize = 64;

#[allow(dead_code)] // Task 6 consumes the delivery queue.
pub(crate) struct SettledRun {
    pub task: Task,
    pub record: RunRecord,
    pub text: Option<String>,
}

struct RunningSchedule {
    view: LiveRun,
    run_limit_secs: u64,
    cancel: orca_core::cancel::CancelToken,
    started: Instant,
    cause: Option<StopCause>,
    pending_end: Option<(RunEnd, Option<String>)>,
    logged_settle_error: bool,
}

type WorkerEnd = (String, Result<LaunchEnd, String>);

pub(super) struct ScheduleRuns {
    live: HashMap<String, RunningSchedule>,
    ended_tx: mpsc::UnboundedSender<WorkerEnd>,
    ended_rx: mpsc::UnboundedReceiver<WorkerEnd>,
    settled: VecDeque<SettledRun>,
    ended_threads: HashMap<String, String>,
    closing_threads: Vec<JoinHandle<()>>,
    local_offset: Option<i32>,
    leaving: bool,
}

impl ScheduleRuns {
    pub(super) fn new() -> Self {
        let (ended_tx, ended_rx) = mpsc::unbounded_channel();
        Self {
            live: HashMap::new(),
            ended_tx,
            ended_rx,
            settled: VecDeque::new(),
            ended_threads: HashMap::new(),
            closing_threads: Vec::new(),
            local_offset: None,
            leaving: false,
        }
    }

    fn leave(&mut self) {
        self.leaving = true;
        for run in self
            .live
            .values_mut()
            .filter(|run| run.pending_end.is_none())
        {
            run.cause = Some(StopCause::Leaving);
            run.cancel.cancel();
        }
    }

    fn receive_end(&mut self, store: &ScheduleStore, (id, launch): WorkerEnd) {
        if let Some(run) = self.live.get_mut(&id)
            && run.pending_end.is_none()
        {
            if let Ok(end) = &launch
                && let Some(thread_id) = &end.run_session
            {
                self.ended_threads
                    .insert(run.view.task_id.clone(), thread_id.clone());
            }
            run.pending_end = Some(run_end(
                launch,
                run.cause.as_ref(),
                run.run_limit_secs,
                store.now_ms(),
            ));
        }
    }

    fn settle_ends(&mut self, store: &ScheduleStore) {
        while let Ok(end) = self.ended_rx.try_recv() {
            self.receive_end(store, end);
        }
        self.live.retain(|id, run| {
            let Some((end, text)) = &run.pending_end else {
                return true;
            };
            match store.settle_run(id, end.clone()) {
                Ok((task, record)) => {
                    if self.settled.len() == MAX_SETTLED_RUNS {
                        self.settled.pop_front();
                        eprintln!("orca: dropped the oldest settled recurring task run");
                    }
                    self.settled.push_back(SettledRun {
                        task,
                        record,
                        text: text.clone(),
                    });
                }
                Err(ScheduleError::NotFound(_)) => {}
                Err(error) => {
                    if !run.logged_settle_error {
                        eprintln!("orca: could not record the end of recurring run {id}: {error}");
                        run.logged_settle_error = true;
                    }
                    return true;
                }
            }
            store.clear_live(id);
            false
        });
    }

    fn close_ended_threads(&mut self, store: &ScheduleStore, controller: &AgentController) {
        self.closing_threads.retain(|close| !close.is_finished());
        if self.ended_threads.is_empty() {
            return;
        }
        let view = store.view();
        self.ended_threads.retain(|task_id, thread_id| {
            if !self.leaving && view.tasks.iter().any(|task| task.id == *task_id) {
                return true;
            }
            let controller = controller.clone();
            let thread_id = thread_id.clone();
            // The host may already be shutting down its actors. Keep the
            // lookup and shutdown acknowledgements off the owner actor.
            self.closing_threads
                .push(tokio::task::spawn_blocking(move || {
                    close_ended_thread(&controller, thread_id);
                }));
            false
        });
    }
}

impl ThreadActor {
    fn schedule_surface_ready(&self) -> bool {
        self.handle.parent_thread_id.is_none()
            && !self.schedule_runs.leaving
            && self
                .handle
                .prompt_queue_surface_attached
                .load(Ordering::Acquire)
            && self
                .handle
                .prompt_queue_dispatch_ready
                .load(Ordering::Acquire)
    }

    pub(super) fn poll_schedules(&mut self) {
        let Some(store) = self.handle.schedules() else {
            return;
        };
        let now = store.monotonic_now();
        for run in self.schedule_runs.live.values_mut() {
            if run.view.thread_id.is_none()
                && let Some(thread_id) = self
                    .handle
                    .task_registry
                    .get(&run.view.agent_task_id)
                    .and_then(|record| record.subagent_child_thread_id)
            {
                run.view.thread_id = Some(thread_id);
                store.set_live(run.view.clone());
            }
            if run.cause.is_none()
                && run.pending_end.is_none()
                && now.saturating_duration_since(run.started)
                    >= Duration::from_secs(run.run_limit_secs)
            {
                run.cause = Some(StopCause::TimeLimit);
                run.cancel.cancel();
            }
        }
        self.schedule_runs.settle_ends(&store);
        if let Some(controller) = &self.agent_controller {
            self.schedule_runs.close_ended_threads(&store, controller);
        }
        if let Some(now) = Local.timestamp_millis_opt(store.now_ms()).single() {
            let offset = now.offset().fix().local_minus_utc();
            if self
                .schedule_runs
                .local_offset
                .replace(offset)
                .is_some_and(|prior| prior != offset)
                && let Err(error) = store.recompute_at_rules(&Local)
                && error != ScheduleError::ReadOnly
            {
                eprintln!("orca: could not recompute recurring tasks: {error}");
            }
        }
        if self.schedule_surface_ready() {
            for run in store.take_due(&Local) {
                self.start_scheduled_run(&store, run);
            }
        }
    }

    fn start_scheduled_run(&mut self, store: &ScheduleStore, run: DueRun) {
        let prepare = || {
            let owner_session = self
                .handle
                .session_id()
                .ok_or_else(|| "the recurring task has no recorded owner session".to_string())?;
            let notes = store
                .notes(&run.task.id)
                .map_err(|error| error.to_string())?;
            let controller = self
                .agent_controller
                .clone()
                .ok_or_else(|| "the agent runtime is unavailable".to_string())?;
            Ok::<_, String>((owner_session.to_owned(), notes, controller))
        };
        let registry = &self.handle.task_registry;
        let description = format!("{} · scheduled", run.task.name);
        let scope = registry.execution_scope(&self.config.subagents.limits);
        let admitted = scope.admit_scheduled_run(description.clone());
        let (agent, prepared) = match admitted {
            Ok(None) => {
                if let Err(error) = store.skip(&run, "no agent slot was free", &Local) {
                    eprintln!("orca: could not skip recurring run {}: {error}", run.run_id);
                }
                return;
            }
            Ok(Some(agent)) => {
                let prepared = prepare();
                (Some(agent), prepared)
            }
            Err(error) => (None, Err(error)),
        };
        let view = LiveRun {
            task_id: run.task.id.clone(),
            run_id: run.run_id.clone(),
            agent_task_id: agent
                .as_ref()
                .map_or_else(String::new, |agent| agent.id.clone()),
            thread_id: None,
            started_at_ms: run
                .task
                .in_flight
                .as_ref()
                .expect("starting an in-flight run")
                .started_at_ms,
        };
        let cancel = agent
            .as_ref()
            .map_or_else(orca_core::cancel::CancelToken::new, |agent| {
                agent.control.cancel.clone()
            });
        // On admission errors there is no visible agent, but the end still
        // follows the same persistence and delivery path.
        if agent.is_some() {
            store.set_live(view.clone());
        }
        self.schedule_runs.live.insert(
            run.run_id.clone(),
            RunningSchedule {
                view,
                run_limit_secs: run.task.run_limit_secs,
                cancel: cancel.clone(),
                started: store.monotonic_now(),
                cause: None,
                pending_end: None,
                logged_settle_error: false,
            },
        );
        let previous_thread = self.schedule_runs.ended_threads.get(&run.task.id).cloned();
        let started = prepared.and_then(|(owner_session, notes, controller)| {
            let agent = agent.as_ref().expect("prepared admitted run");
            let launch = AgentLaunchRequest {
                agent_id: agent.id.clone(),
                task_registry: registry.clone(),
                description,
                prompt: run_prompt(&run, &notes, &Local),
                model: None,
                subagent_type: SubagentType::General,
                mode: AgentRunMode::Sync,
                config: run_config(&self.config, &run.task),
                cancel,
                approval_handler: Some(Arc::new(RefusingApprovalHandler)),
                permission_handler: Some(Arc::new(RefusingPermissionHandler)),
                surface_activity: None,
                scheduled_run_marker: Some(
                    crate::thread_store::SessionRecord::ScheduledRunMarker {
                        ignorable: true,
                        version: 1,
                        owner_session,
                        task_id: run.task.id.clone(),
                        run_id: run.run_id.clone(),
                        due_at_ms: run.due_at_ms,
                    },
                ),
                batch_id: run.run_id.clone(),
                batch_size: 1,
            };
            let ended = self.schedule_runs.ended_tx.clone();
            let run_id = run.run_id.clone();
            let control = agent.control.clone();
            std::thread::Builder::new()
                .name(format!("orca-scheduled-{}", run.task.id))
                .spawn(move || {
                    if let Some(thread_id) = previous_thread {
                        close_ended_thread(&controller, thread_id);
                    }
                    let registry = launch.task_registry.clone();
                    let task_id = launch.agent_id.clone();
                    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        controller.launch(launch)
                    }))
                    .map_err(|_| "scheduled agent worker panicked".to_string())
                    .and_then(|result| result.map_err(|error| error.to_string()))
                    .map(|end| LaunchEnd {
                        status: end.status,
                        final_message: end.final_message,
                        error: end.error,
                        usage: end.usage,
                        run_session: Some(end.thread_id),
                    });
                    settle_registry(&registry, &task_id, &result);
                    control.mark_end_reported();
                    let _ = ended.send((run_id, result));
                })
                .map_err(|error| error.to_string())?;
            Ok(())
        });
        if let Err(error) = started {
            let failed = Err(error);
            if let Some(agent) = agent {
                settle_registry(registry, &agent.id, &failed);
                agent.control.mark_end_reported();
            }
            self.schedule_runs.receive_end(store, (run.run_id, failed));
            self.schedule_runs.settle_ends(store);
        } else {
            self.schedule_runs.ended_threads.remove(&run.task.id);
        }
    }

    pub(super) fn apply_schedule_control(
        &mut self,
        action: ScheduleControl,
    ) -> Result<SchedulesView, ScheduleError> {
        let store = self.handle.schedules().ok_or(ScheduleError::NotAttached)?;
        match action {
            ScheduleControl::RunNow { id } => {
                if !self.schedule_surface_ready() {
                    return Err(ScheduleError::NotAttached);
                }
                let run = store.run_now(&id, &Local)?;
                self.start_scheduled_run(&store, run);
            }
            ScheduleControl::StopRun { run_id } => {
                if let Some(run) = self.schedule_runs.live.get_mut(&run_id)
                    && run.pending_end.is_none()
                    && run.cause.is_none()
                {
                    run.cause = Some(StopCause::Person);
                    run.cancel.cancel();
                }
            }
            ScheduleControl::Leave => {
                self.schedule_runs.leave();
                if let Some(controller) = &self.agent_controller {
                    self.schedule_runs.close_ended_threads(&store, controller);
                }
            }
        }
        Ok(store.view())
    }

    pub(super) async fn shutdown_scheduled_runs(&mut self) {
        let Some(store) = self.handle.schedules() else {
            return;
        };
        self.schedule_runs.leave();
        let _ = tokio::time::timeout(Duration::from_secs(2), async {
            self.schedule_runs.settle_ends(&store);
            if let Some(controller) = &self.agent_controller {
                self.schedule_runs.close_ended_threads(&store, controller);
            }
            while self
                .schedule_runs
                .live
                .values()
                .any(|run| run.pending_end.is_none())
            {
                let Some(end) = self.schedule_runs.ended_rx.recv().await else {
                    break;
                };
                self.schedule_runs.receive_end(&store, end);
                self.schedule_runs.settle_ends(&store);
                if let Some(controller) = &self.agent_controller {
                    self.schedule_runs.close_ended_threads(&store, controller);
                }
            }
            for close in self.schedule_runs.closing_threads.drain(..) {
                let _ = close.await;
            }
        })
        .await;
    }
}

fn close_ended_thread(controller: &AgentController, thread_id: String) {
    let result = controller
        .resolve_live_thread_from_worker(thread_id.clone())
        .and_then(|thread| thread.shutdown());
    match result {
        Ok(())
        | Err(RuntimeHostError::ThreadUnavailable | RuntimeHostError::HostUnavailable)
        | Err(RuntimeHostError::ResponseChannelClosed { .. }) => {}
        Err(error) => eprintln!("orca: could not close ended recurring run {thread_id}: {error}"),
    }
}

fn settle_registry(registry: &TaskRegistry, id: &str, result: &Result<LaunchEnd, String>) {
    let settled = match result {
        Ok(end) if end.status == RunStatus::Success => registry.complete_with_usage(
            id,
            end.final_message.clone().unwrap_or_default(),
            Some(end.usage),
        ),
        Ok(end) if end.status == RunStatus::Cancelled => {
            registry.stop_with_usage(id, "the run was stopped".into(), Some(end.usage))
        }
        Ok(end) => registry.fail_with_usage(
            id,
            end.error
                .clone()
                .unwrap_or_else(|| "The run failed.".into()),
            Some(end.usage),
        ),
        Err(error) => registry.fail_with_usage(id, error.clone(), Some(Default::default())),
    };
    if let Err(error) = settled {
        eprintln!("orca: could not settle recurring agent {id}: {error}");
    }
}
