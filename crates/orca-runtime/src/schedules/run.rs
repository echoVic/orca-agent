use chrono::{TimeZone, Utc};
use orca_core::approval_types::ApprovalMode;
use orca_core::config::RunConfig;
use orca_core::cost_types::UsageTotals;
use orca_core::event_schema::RunStatus;

use super::{DueRun, Outcome, RunEnd, Task, TaskMode};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StopCause {
    TimeLimit,
    Person,
    Leaving,
}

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
        (None, Err(error)) => failure(format!("The run could not start: {error}")),
        (None, Ok(end)) => match end.status {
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
    format!(
        "<scheduled-run task=\"{}\" name=\"{}\">\n\
         This is a run of a recurring task the person scheduled. Nobody is watching it and nobody can answer a question.\n\
         Due: {due} (local time).\n\
         {makes_up}Last run: {last}.\n\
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
    config.alarms.interactive = false;
    config.prompt.clear();
    config
}

#[cfg(test)]
mod tests {
    use super::*;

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
        for (launch, cause, expected, reason, text) in [
            (
                launch(RunStatus::Success, Some("ignored"), None),
                Some(StopCause::TimeLimit),
                Outcome::Failed,
                Some("The run passed its limit of 30 minutes and was stopped."),
                Some("The run passed its limit of 30 minutes and was stopped."),
            ),
            (
                Err("ignored".into()),
                Some(StopCause::Person),
                Outcome::Interrupted,
                Some("Stopped by you"),
                None,
            ),
            (
                launch(RunStatus::Failed, None, None),
                Some(StopCause::Leaving),
                Outcome::Interrupted,
                Some("The conversation was closed during the run"),
                None,
            ),
            (
                Err("no thread".into()),
                None,
                Outcome::Failed,
                Some("The run could not start: no thread"),
                Some("The run could not start: no thread"),
            ),
            (
                launch(RunStatus::Success, Some(" Done \n"), None),
                None,
                Outcome::Report,
                None,
                Some("Done"),
            ),
            (
                launch(RunStatus::Success, Some(" \n"), None),
                None,
                Outcome::Report,
                None,
                Some("The run ended without a final message."),
            ),
            (
                launch(RunStatus::Cancelled, None, None),
                None,
                Outcome::Interrupted,
                Some("The run was stopped"),
                None,
            ),
            (
                launch(RunStatus::Failed, None, Some("provider error")),
                None,
                Outcome::Failed,
                Some("provider error"),
                Some("provider error"),
            ),
            (
                launch(RunStatus::Failed, None, None),
                None,
                Outcome::Failed,
                Some("The run failed."),
                Some("The run failed."),
            ),
        ] {
            let has_usage = launch.is_ok();
            let (end, report) = run_end(launch, cause.as_ref(), 1800, 42);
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
