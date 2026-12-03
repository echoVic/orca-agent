use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use chrono::{TimeZone, Utc};
use orca_core::approval_types::{ApprovalMode, ApprovalRequest, ApprovalResolution};
use orca_core::cancel::CancelToken;
use orca_core::capability::ExecutionProfile;
use orca_core::config::RunConfig;
use orca_core::cost_types::UsageTotals;
use orca_core::event_schema::RunStatus;
use orca_core::tool_types::ToolRequest;

use super::{DueRun, Outcome, RunEnd, ScheduleStore, Task, TaskMode};
use crate::child_refusal::{RefusingApprovalHandler, RefusingPermissionHandler};
use crate::runtime_approval::RuntimeApprovalHandler;
use crate::runtime_permission::{
    RuntimePermissionContext, RuntimePermissionRequest, RuntimePermissionRequestHandler,
    RuntimePermissionResponse,
};
use crate::surface::SurfacePermissionOrigin;

pub(crate) const PINNED_CONTEXT: &str = " You are running a recurring task with nobody watching. Your permissions were fixed when the person confirmed the task. A call that needs an approval ends the run, so do not attempt what the task's mode does not allow; say in your final message what you left undone.";

#[derive(Clone)]
pub(crate) struct Refusal {
    pub tool: String,
    pub target: Option<String>,
}

pub(crate) struct ScheduledRunContext {
    pub store: Arc<ScheduleStore>,
    pub task_id: String,
    pub run_id: String,
    cancel: CancelToken,
    nothing_to_report: AtomicBool,
    refusal: Mutex<Option<Refusal>>,
}

impl ScheduledRunContext {
    pub(crate) fn new(
        store: Arc<ScheduleStore>,
        task_id: String,
        run_id: String,
        cancel: CancelToken,
    ) -> Self {
        Self {
            store,
            task_id,
            run_id,
            cancel,
            nothing_to_report: AtomicBool::new(false),
            refusal: Mutex::new(None),
        }
    }

    pub(crate) fn cancel(&self) {
        self.cancel.cancel();
    }

    pub(crate) fn refuse(&self, refusal: Refusal) {
        self.refusal
            .lock()
            .expect("scheduled run refusal lock")
            .get_or_insert(refusal);
        self.cancel();
    }

    pub(crate) fn refusal(&self) -> Option<Refusal> {
        self.refusal
            .lock()
            .expect("scheduled run refusal lock")
            .clone()
    }

    pub(crate) fn mark_nothing_to_report(&self) {
        self.nothing_to_report.store(true, Ordering::Release);
    }

    pub(crate) fn nothing_to_report(&self) -> bool {
        self.nothing_to_report.load(Ordering::Acquire)
    }
}

pub(crate) struct RunApprovalHandler(pub Arc<ScheduledRunContext>);

impl RuntimeApprovalHandler for RunApprovalHandler {
    fn resolve_interactive(
        &self,
        approval: &ApprovalRequest,
        request: &ToolRequest,
    ) -> io::Result<ApprovalResolution> {
        self.0.refuse(Refusal {
            tool: approval
                .tool
                .clone()
                .unwrap_or_else(|| request.name.as_str().to_owned()),
            target: approval.target.clone().or_else(|| request.target.clone()),
        });
        RefusingApprovalHandler.resolve_interactive(approval, request)
    }
}

pub(crate) struct RunPermissionHandler(pub Arc<ScheduledRunContext>);

impl RuntimePermissionRequestHandler for RunPermissionHandler {
    fn request_permissions(
        &self,
        request: &RuntimePermissionRequest,
    ) -> io::Result<RuntimePermissionResponse> {
        let origin = match request.context {
            RuntimePermissionContext::Foreground { origin }
            | RuntimePermissionContext::Child { origin, .. } => origin,
        };
        let tool = match origin {
            SurfacePermissionOrigin::Bash => "bash",
            SurfacePermissionOrigin::CommandExec => "command/exec",
            _ => "request_permissions",
        };
        self.0.refuse(Refusal {
            tool: tool.into(),
            target: request.reason.clone(),
        });
        RefusingPermissionHandler.request_permissions(request)
    }
}

pub(crate) fn refusal_reason(tool: &str, target: Option<&str>) -> String {
    let target = target.map(|target| target.split_whitespace().collect::<Vec<_>>().join(" "));
    let suffix = target
        .as_deref()
        .filter(|target| !target.is_empty())
        .map_or_else(String::new, |target| {
            let mut chars = target.chars();
            let mut cut: String = chars.by_ref().take(200).collect();
            if chars.next().is_some() {
                cut.pop();
                cut.push('…');
            }
            format!(" ({cut})")
        });
    format!(
        "The run stopped at a call that needs approval, and a run has nobody to ask: {tool}{suffix}."
    )
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StopCause {
    TimeLimit,
    Person,
    Leaving,
    Refused {
        tool: String,
        target: Option<String>,
    },
}

#[derive(Clone)]
pub(crate) struct LaunchEnd {
    pub status: RunStatus,
    pub final_message: Option<String>,
    pub error: Option<String>,
    pub usage: UsageTotals,
    pub run_session: Option<String>,
}

pub(crate) fn run_end(
    launch: Result<LaunchEnd, String>,
    cause: Option<&StopCause>,
    nothing: bool,
    run_limit_secs: u64,
    ended_at_ms: i64,
) -> (RunEnd, Option<String>) {
    let failure = |reason: String| (Outcome::Failed, Some(reason.clone()), Some(reason));
    let interrupted = |reason: &str| (Outcome::Interrupted, Some(reason.to_owned()), None);
    let (outcome, reason, text) = match (cause, &launch) {
        (Some(StopCause::TimeLimit), _) => {
            let (limit, unit) = if run_limit_secs < 60 {
                (run_limit_secs, "second")
            } else {
                (run_limit_secs / 60, "minute")
            };
            let plural = if limit == 1 { "" } else { "s" };
            failure(format!(
                "The run passed its limit of {limit} {unit}{plural} and was stopped."
            ))
        }
        (Some(StopCause::Person), _) => interrupted("Stopped by you"),
        (Some(StopCause::Leaving), _) => interrupted("The conversation was closed during the run"),
        (Some(StopCause::Refused { tool, target }), _) => {
            failure(refusal_reason(tool, target.as_deref()))
        }
        (None, Err(error)) => failure(format!("The run could not start: {error}")),
        (None, Ok(end)) => match end.status {
            RunStatus::Success if nothing => (Outcome::Nothing, None, None),
            RunStatus::Success => {
                let text = end
                    .final_message
                    .as_deref()
                    .map(str::trim)
                    .filter(|text| !text.is_empty());
                (
                    Outcome::Report,
                    None,
                    Some(
                        text.unwrap_or("The run ended without a final message.")
                            .to_owned(),
                    ),
                )
            }
            RunStatus::Cancelled => interrupted("The run was stopped"),
            _ => failure(
                end.error
                    .clone()
                    .unwrap_or_else(|| "The run failed.".into()),
            ),
        },
    };
    let (tokens, cost, run_session) = launch.ok().map_or((0, 0.0, None), |end| {
        (
            end.usage.total_tokens(),
            end.usage.estimated_cost_usd,
            end.run_session,
        )
    });
    (
        RunEnd {
            outcome,
            reason,
            ended_at_ms,
            tokens,
            cost,
            run_session,
        },
        text,
    )
}

pub(crate) fn run_prompt<Tz: TimeZone>(run: &DueRun, notes: &str, tz: &Tz) -> String {
    let local_time = |ms| {
        chrono::DateTime::<Utc>::from_timestamp_millis(ms).map_or_else(
            || ms.to_string(),
            |time| {
                time.with_timezone(tz)
                    .naive_local()
                    .format("%Y-%m-%d %H:%M")
                    .to_string()
            },
        )
    };
    let task = &run.task;
    let due = local_time(run.due_at_ms);
    let makes_up = if run.makes_up {
        "This run makes up for one or more runs that were missed.\n"
    } else {
        ""
    };
    let last = task
        .in_flight
        .as_ref()
        .and_then(|flight| flight.previous_started_at_ms)
        .map_or_else(
            || "none".to_owned(),
            |ms| {
                let outcome = match task.last_outcome {
                    Some(Outcome::Report) => "report",
                    Some(Outcome::Nothing) => "nothing",
                    Some(Outcome::Failed) => "failed",
                    Some(Outcome::Skipped) => "skipped",
                    Some(Outcome::Interrupted) => "interrupted",
                    None => "unknown",
                };
                format!("{}, outcome: {outcome}", local_time(ms))
            },
        );
    let notes = if notes.is_empty() { "(empty)" } else { notes };
    let mode = match task.mode {
        TaskMode::AutoEdit => {
            "Mode: auto-edit. You can edit files in this project. Shell commands have no network access and cannot write to the repository's git metadata: do not commit, branch or stash. A call that asks for approval ends this run as failed."
        }
        TaskMode::FullAuto => {
            "Mode: full-auto. You have full access. A call that a rule sends to the person for approval ends this run as failed."
        }
    };
    format!(
        "<scheduled-run task=\"{}\" name=\"{}\">\n\
         This is a run of a recurring task the person scheduled. Nobody is watching it and nobody can answer a question.\n\
         Due: {due} (local time).\n\
         {makes_up}Last run: {last}.\n\
         {mode}\n\
         When the task is done:\n\
         - Keep the notes current with schedule_notes_write: what you found, what you already reported, what the next run should know. The notes are all the next run remembers. The text you write replaces them, at most 8 KiB.\n\
         - If there is something the person would want to read, end with it as your final message. It is shown in their conversation as this task's report.\n\
         - If there is nothing worth their attention, call schedule_nothing_to_report and end. Silence has to be asked for: a run that ends without that call is shown as a report.\n\
         </scheduled-run>\n\n<task-notes>\n{notes}\n</task-notes>\n\n<task>\n{}\n</task>",
        escape_attribute(&task.id),
        escape_attribute(&task.name),
        task.prompt,
    )
}

fn escape_attribute(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

pub(crate) fn run_config(base: &RunConfig, task: &Task) -> RunConfig {
    let mut config = base.clone();
    let mode = match task.mode {
        TaskMode::AutoEdit => ApprovalMode::AutoEdit,
        TaskMode::FullAuto => ApprovalMode::FullAuto,
    };
    config.approval_mode = mode;
    config.startup_approval_mode = Some(mode);
    if let Some(model) = &task.model {
        config.model = config.model.with_value_unchecked(Some(model.clone()));
    }
    config.execution_profile = ExecutionProfile::for_approval_mode(mode);
    config.active_permission_profile = None;
    config.runtime_workspace_roots = None;
    config.additional_working_directories.clear();
    config.subagents.effective_definition = None;
    config.subagents.inherited_tools = None;
    config.tools.shell_enforcement_decision = None;
    config.tools.workspace_read_root = None;
    config.tools.headless_exec = false;
    config.computer_use.interactive = false;
    config.alarms.interactive = false;
    config.alarms.scheduled_run = true;
    config.prompt.clear();
    config
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scheduled_refusal_reason_flattens_and_limits_the_target() {
        let prefix =
            "The run stopped at a call that needs approval, and a run has nobody to ask: bash";
        assert_eq!(refusal_reason("bash", None), format!("{prefix}."));
        let target = format!("git\n{}", "é".repeat(200));
        assert_eq!(
            refusal_reason("bash", Some(&target)),
            format!("{prefix} (git {}…).", "é".repeat(195))
        );
    }

    #[test]
    fn scheduled_permission_handler_keeps_the_first_refusal() {
        let cancel = CancelToken::new();
        let context = Arc::new(ScheduledRunContext::new(
            ScheduleStore::restore(None, None),
            "s1".into(),
            "run".into(),
            cancel.clone(),
        ));
        let handler = RunPermissionHandler(Arc::clone(&context));
        let mut request = RuntimePermissionRequest {
            id: "git".into(),
            reason: Some("git commit needs access".into()),
            permissions: Default::default(),
            context: RuntimePermissionContext::foreground(SurfacePermissionOrigin::Bash),
        };
        let expected = RefusingPermissionHandler
            .request_permissions(&request)
            .unwrap();
        assert_eq!(handler.request_permissions(&request).unwrap(), expected);
        assert!(cancel.is_cancelled());
        request.reason = Some("another request".into());
        handler.request_permissions(&request).unwrap();
        let refusal = context.refusal().unwrap();
        assert_eq!(refusal.tool, "bash");
        assert_eq!(refusal.target.as_deref(), Some("git commit needs access"));
    }

    fn due_run(mode: TaskMode, model: Option<&str>) -> DueRun {
        let store = super::super::ScheduleStore::restore(None, None);
        store.set_clock(std::sync::Arc::new(|| 0));
        let task = store
            .normalize(
                None,
                super::super::TaskDraft {
                    name: "Check & report".into(),
                    rule: super::super::Rule::Every {
                        n: 5,
                        unit: super::super::Unit::Minutes,
                    },
                    prompt: "Review changes".into(),
                    mode,
                    model: model.map(str::to_owned),
                    run_limit_secs: None,
                    failure_limit: None,
                },
                &Utc,
            )
            .unwrap();
        let task = store.commit(task).unwrap();
        store.run_now(&task.id, &Utc).unwrap()
    }

    #[test]
    fn scheduled_config_uses_its_own_sandbox_and_model() {
        use crate::shell_session::ShellSandboxMode;
        use orca_core::approval_rules::PermissionRule;
        use orca_core::approval_types::Decision;
        use orca_core::capability::ExecutionProfile;
        use orca_core::config::{
            ActivePermissionProfile, AdditionalWorkingDirectory, PermissionProfileConfig,
        };

        let home = tempfile::tempdir().unwrap();
        let _home = crate::history::redirect_test_orca_home(home.path());
        let cwd = tempfile::tempdir().unwrap();
        orca_core::config::folder_trust::set_trust(
            cwd.path(),
            orca_core::config::folder_trust::TrustLevel::Trusted,
        )
        .unwrap();
        let extra = tempfile::tempdir().unwrap();
        for owner_mode in [ApprovalMode::Plan, ApprovalMode::Suggest] {
            let mut base = RunConfig {
                approval_mode: owner_mode,
                cwd: Some(cwd.path().into()),
                active_permission_profile: Some(ActivePermissionProfile {
                    id: ":danger-full-access".into(),
                    extends: None,
                }),
                runtime_workspace_roots: Some(vec![extra.path().into()]),
                additional_working_directories: vec![AdditionalWorkingDirectory::new(
                    extra.path(),
                    "test",
                )],
                model: orca_core::model::ModelSelection::from_unchecked(Some(
                    "deepseek-chat".into(),
                )),
                ..RunConfig::default()
            };
            let mut network = PermissionProfileConfig::default();
            network.network.enabled = Some(true);
            base.permission_profiles
                .insert("with-network".into(), network);
            base.permission_rules
                .rules
                .push(PermissionRule::whole_tool("bash", Decision::Deny));
            for profile in [":danger-full-access", "with-network"] {
                base.active_permission_profile.as_mut().unwrap().id = profile.into();
                for (task_mode, mode, pin) in [
                    (TaskMode::AutoEdit, ApprovalMode::AutoEdit, None),
                    (
                        TaskMode::FullAuto,
                        ApprovalMode::FullAuto,
                        Some("deepseek-reasoner"),
                    ),
                ] {
                    let config = run_config(&base, &due_run(task_mode, pin).task);
                    assert_eq!(config.approval_mode, mode);
                    assert_eq!(config.startup_approval_mode, Some(mode));
                    assert_eq!(
                        config.execution_profile,
                        ExecutionProfile::for_approval_mode(mode)
                    );
                    assert!(config.active_permission_profile.is_none());
                    assert!(config.additional_working_directories.is_empty());
                    assert!(config.runtime_workspace_roots.is_none());
                    assert_eq!(config.permission_rules, base.permission_rules);
                    assert_eq!(config.permission_profiles, base.permission_profiles);
                    assert!(config.alarms.scheduled_run);
                    assert_eq!(
                        config.model.as_option().as_deref(),
                        pin.or(Some("deepseek-chat"))
                    );
                    let sandbox = crate::server::bash_sandbox_for_cwd(&config, cwd.path()).unwrap();
                    if mode == ApprovalMode::AutoEdit {
                        assert!(matches!(
                            sandbox.mode,
                            ShellSandboxMode::WorkspaceWrite {
                                network_access: false,
                                ..
                            }
                        ));
                    } else {
                        assert_eq!(sandbox.mode, ShellSandboxMode::DangerFullAccess);
                    }
                }
            }
        }
    }

    #[test]
    fn scheduled_prompt_pins_both_modes() {
        for (mode, line) in [
            (
                TaskMode::AutoEdit,
                "Mode: auto-edit. You can edit files in this project. Shell commands have no network access and cannot write to the repository's git metadata: do not commit, branch or stash. A call that asks for approval ends this run as failed.",
            ),
            (
                TaskMode::FullAuto,
                "Mode: full-auto. You have full access. A call that a rule sends to the person for approval ends this run as failed.",
            ),
        ] {
            assert_eq!(
                run_prompt(&due_run(mode, None), "Keep this", &Utc),
                format!(
                    "<scheduled-run task=\"s1\" name=\"Check &amp; report\">\n\
                     This is a run of a recurring task the person scheduled. Nobody is watching it and nobody can answer a question.\n\
                     Due: 1970-01-01 00:00 (local time).\nLast run: none.\n{line}\n\
                     When the task is done:\n\
                     - Keep the notes current with schedule_notes_write: what you found, what you already reported, what the next run should know. The notes are all the next run remembers. The text you write replaces them, at most 8 KiB.\n\
                     - If there is something the person would want to read, end with it as your final message. It is shown in their conversation as this task's report.\n\
                     - If there is nothing worth their attention, call schedule_nothing_to_report and end. Silence has to be asked for: a run that ends without that call is shown as a report.\n\
                     </scheduled-run>\n\n<task-notes>\nKeep this\n</task-notes>\n\n<task>\nReview changes\n</task>"
                )
            );
        }
    }

    #[test]
    fn end_table() {
        let launch = |status, message: Option<&str>, error: Option<&str>| {
            Ok(LaunchEnd {
                status,
                final_message: message.map(str::to_owned),
                error: error.map(str::to_owned),
                usage: UsageTotals {
                    input_tokens: 100,
                    output_tokens: 20,
                    cache_tokens: 40,
                    estimated_cost_usd: 0.25,
                    ..Default::default()
                },
                run_session: Some("child".into()),
            })
        };
        for (launch, cause, nothing, expected, reason, text) in [
            (
                launch(RunStatus::Success, Some("ignored"), None),
                Some(StopCause::TimeLimit),
                false,
                Outcome::Failed,
                Some("The run passed its limit of 30 minutes and was stopped."),
                Some("The run passed its limit of 30 minutes and was stopped."),
            ),
            (
                Err("ignored".into()),
                Some(StopCause::Person),
                false,
                Outcome::Interrupted,
                Some("Stopped by you"),
                None,
            ),
            (
                launch(RunStatus::Failed, None, None),
                Some(StopCause::Leaving),
                false,
                Outcome::Interrupted,
                Some("The conversation was closed during the run"),
                None,
            ),
            (
                Err("no thread".into()),
                None,
                false,
                Outcome::Failed,
                Some("The run could not start: no thread"),
                Some("The run could not start: no thread"),
            ),
            (
                launch(RunStatus::Success, Some(" Done \n"), None),
                None,
                false,
                Outcome::Report,
                None,
                Some("Done"),
            ),
            (
                launch(RunStatus::Success, Some(" \n"), None),
                None,
                false,
                Outcome::Report,
                None,
                Some("The run ended without a final message."),
            ),
            (
                launch(RunStatus::Cancelled, None, None),
                None,
                false,
                Outcome::Interrupted,
                Some("The run was stopped"),
                None,
            ),
            (
                launch(RunStatus::Failed, None, Some("provider error")),
                None,
                false,
                Outcome::Failed,
                Some("provider error"),
                Some("provider error"),
            ),
            (
                launch(RunStatus::Failed, None, None),
                None,
                false,
                Outcome::Failed,
                Some("The run failed."),
                Some("The run failed."),
            ),
            (
                launch(RunStatus::Success, Some("private reply"), None),
                None,
                true,
                Outcome::Nothing,
                None,
                None,
            ),
            (
                launch(RunStatus::Cancelled, None, None),
                Some(StopCause::Refused {
                    tool: "bash".into(),
                    target: Some("git commit".into()),
                }),
                true,
                Outcome::Failed,
                Some(
                    "The run stopped at a call that needs approval, and a run has nobody to ask: bash (git commit).",
                ),
                Some(
                    "The run stopped at a call that needs approval, and a run has nobody to ask: bash (git commit).",
                ),
            ),
        ] {
            let has_usage = launch.is_ok();
            let (end, report) = run_end(launch, cause.as_ref(), nothing, 1800, 42);
            assert_eq!(end.outcome, expected);
            assert_eq!(end.reason.as_deref(), reason);
            assert_eq!(report.as_deref(), text);
            assert_eq!(end.ended_at_ms, 42);
            assert_eq!(end.tokens, if has_usage { 120 } else { 0 });
            assert_eq!(end.cost, if has_usage { 0.25 } else { 0.0 });
            assert_eq!(end.run_session.as_deref(), has_usage.then_some("child"));
        }
    }
}
