// Mechanical ThreadActor method boundary; state ownership lives in runtime_actor controllers.
use super::*;
use crate::subagent_event_relay::{RelayError, RelayRecord, SubagentEventRelayReader};

/// Why the actor could not commit a batch.
pub(super) enum ActorCommitFailure {
    /// A manual compaction holds the surface until it settles.
    ManualCompactionPending,
    Commit(surface::SurfaceCommitError),
}

impl std::fmt::Display for ActorCommitFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ManualCompactionPending => f.write_str("a manual compaction is pending"),
            Self::Commit(error) => write!(f, "{error:?}"),
        }
    }
}

fn validate_relay_activity_envelope(
    reader: &SubagentEventRelayReader,
    record: &RelayRecord,
    event: &SubagentActivityEvent,
    task_id: &str,
    attempt_id: &str,
    after_sequence: u64,
) -> io::Result<()> {
    let reason = if record.task_id != task_id
        || record.attempt_id != attempt_id
        || record.source_sequence <= after_sequence
    {
        Some("detached relay record identity or sequence is invalid")
    } else if event.surface_commit_id != record.surface_commit_id
        || event.source_sequence != record.source_sequence
        || event.task_id.as_str() != task_id
        || event.attempt_id.as_str() != attempt_id
    {
        Some("detached relay payload does not match its frame")
    } else if event.schema_version != SubagentActivityEvent::SCHEMA_VERSION
        || !event.verify_digest()
    {
        Some("subagent activity envelope failed schema or digest validation")
    } else {
        None
    };
    let Some(reason) = reason else {
        return Ok(());
    };
    let relay_error = RelayError::Corrupt {
        offset: 0,
        reason: reason.to_string(),
    };
    reader.quarantine_corrupt(&relay_error);
    Err(io::Error::new(io::ErrorKind::InvalidData, relay_error))
}

/// Whether a detached child's surface task can take the outcome the task
/// registry settled it with, along the transitions the reducer allows.
fn registry_outcome_settles(task_status: surface::SurfaceTaskStatus, outcome: TaskStatus) -> bool {
    match task_status {
        surface::SurfaceTaskStatus::Running => true,
        // A task waiting on an approval, paused, or stopping can still end
        // stopped, failed or cancelled, but not completed.
        surface::SurfaceTaskStatus::ApprovalRequired
        | surface::SurfaceTaskStatus::Paused
        | surface::SurfaceTaskStatus::Stopping => outcome != TaskStatus::Completed,
        _ => false,
    }
}

/// The task and subagent patches that settle a child the way the
/// task registry recorded its end. The registry's result is the payload the
/// worker handed its parent; the surface shows the text inside it.
/// `continuation` is the registry's as it stands after the child ended,
/// which resume and retry read.
fn settled_subagent_batch(
    task: &surface::SurfaceTask,
    subagent: &surface::SurfaceSubagent,
    record: Option<&crate::tasks::TaskRecord>,
    continuation: Option<surface::SurfaceSubagentContinuation>,
    settled_at: surface::UnixMillis,
) -> io::Result<Vec<(surface::SurfaceScope, surface::SurfaceEvent)>> {
    let kept = matches!(
        subagent.owner,
        surface::SurfaceSubagentOwner::Generation { .. }
    );
    let person_stopped = kept
        && record.is_some_and(|record| {
            record.status == TaskStatus::Stopped
                && match record.control.stopped_by_person() {
                    Some(origin) => {
                        crate::tasks::is_a_persons_stop(Some(origin), record.result.as_deref())
                    }
                    None => matches!(
                        record.result.as_deref(),
                        Some(
                            crate::tasks::SUBAGENT_STOPPED_BY_PERSON
                                | crate::tasks::SUBAGENT_STOPPED_BY_PERSON_IN_CONVERSATION
                        )
                    ),
                }
        });
    let (task_status, status, activity) =
        match record.map_or(TaskStatus::Failed, |record| record.status) {
            TaskStatus::Completed => (
                surface::SurfaceTaskStatus::Completed,
                surface::SurfaceSubagentTerminalStatus::Completed,
                "completed",
            ),
            TaskStatus::Blocked => (
                surface::SurfaceTaskStatus::Blocked,
                surface::SurfaceSubagentTerminalStatus::Blocked,
                "blocked",
            ),
            TaskStatus::Failed => (
                surface::SurfaceTaskStatus::Failed,
                surface::SurfaceSubagentTerminalStatus::Failed,
                "failed",
            ),
            TaskStatus::Cancelled => (
                surface::SurfaceTaskStatus::Cancelled,
                surface::SurfaceSubagentTerminalStatus::Cancelled,
                "cancelled",
            ),
            TaskStatus::Stopped if kept && !person_stopped => (
                surface::SurfaceTaskStatus::Cancelled,
                surface::SurfaceSubagentTerminalStatus::Cancelled,
                "cancelled",
            ),
            TaskStatus::Stopped => (
                surface::SurfaceTaskStatus::Stopped,
                surface::SurfaceSubagentTerminalStatus::Cancelled,
                if person_stopped {
                    "stopped by user"
                } else {
                    "stopped"
                },
            ),
            _ => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "only a settled task can settle its subagent",
                ));
            }
        };
    let revision_overflow = || io::Error::new(io::ErrorKind::InvalidData, "revision overflow");
    let next_task_revision = task
        .revision
        .get()
        .checked_add(1)
        .and_then(|revision| surface::TaskRevision::try_new(revision).ok())
        .ok_or_else(revision_overflow)?;
    let next_subagent_revision = subagent
        .revision
        .get()
        .checked_add(1)
        .and_then(|revision| surface::SubagentRevision::try_new(revision).ok())
        .ok_or_else(revision_overflow)?;
    let text = |value: &str| {
        surface::DisplayText::new(crate::subagent_async_worker::async_subagent_result_text(
            value,
        ))
    };
    let output = record.and_then(|record| record.result.as_deref()).map(text);
    let error = match record {
        Some(record) => record.error.as_deref().map(text),
        None => Some(surface::DisplayText::new(
            "subagent task record is missing; execution remains indeterminate",
        )),
    };
    let (output, error) = if person_stopped {
        (None, error_after_a_persons_stop(error))
    } else {
        (output, error)
    };
    let mut activity_history = subagent.subagent_activity_history.clone();
    orca_core::task_types::append_subagent_activity_history(
        &mut activity_history,
        activity.to_string(),
        subagent.turn,
        settled_at.get(),
    );
    Ok(vec![
        (
            surface::SurfaceScope::Thread,
            surface::SurfaceEvent::Task(surface::TaskPatch::StatusChanged {
                task_id: task.task_id.clone(),
                expected_revision: task.revision,
                next_revision: next_task_revision,
                status: task_status,
                completed_at: Some(settled_at),
                result: output.clone(),
                error: error.clone(),
            }),
        ),
        (
            match &subagent.owner {
                surface::SurfaceSubagentOwner::Generation { fence } => {
                    surface::SurfaceScope::Generation {
                        fence: fence.clone(),
                    }
                }
                surface::SurfaceSubagentOwner::DetachedTask { .. } => surface::SurfaceScope::Thread,
            },
            surface::SurfaceEvent::Subagent(surface::SubagentPatch::Settled {
                subagent_id: subagent.subagent_id.clone(),
                expected_revision: subagent.revision,
                next_revision: next_subagent_revision,
                owner: subagent.owner.clone(),
                status,
                output,
                error,
                usage: record
                    .and_then(|record| record.usage)
                    .map(surface_usage_totals)
                    .or_else(|| subagent.usage.clone()),
                subagent_activity_history: activity_history,
                continuation,
            }),
        ),
    ])
}

fn relay_health_issue_commit_id(task_id: &str, attempt_id: &str) -> surface::SurfaceCommitId {
    let mut hasher = Sha256::new();
    hasher.update(b"orca.subagent-relay.health.v1\0");
    hasher.update((task_id.len() as u64).to_be_bytes());
    hasher.update(task_id.as_bytes());
    hasher.update((attempt_id.len() as u64).to_be_bytes());
    hasher.update(attempt_id.as_bytes());
    let digest = hasher.finalize();
    let mut bytes = [0_u8; 16];
    bytes.copy_from_slice(&digest[..16]);
    bytes[6] = (bytes[6] & 0x0f) | 0x70;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    surface::SurfaceCommitId::try_from_bytes(bytes)
        .expect("domain-separated relay health identity is UUIDv7-shaped")
}

fn relay_lifecycle_surface_events(
    previous_revision: surface::SessionHealthRevision,
    issue_commit_id: surface::SurfaceCommitId,
    task_id: &str,
    attempt_id: &str,
    reason: &str,
    class: surface::FailureClass,
    causative_generation: Option<surface::SurfaceOperationFence>,
) -> io::Result<Vec<(surface::SurfaceScope, surface::SurfaceEvent)>> {
    let next_revision = surface::SessionHealthRevision::try_new(
        previous_revision
            .get()
            .checked_add(1)
            .ok_or_else(|| io::Error::other("session health revision exhausted"))?,
    )
    .map_err(|_| io::Error::other("session health revision is invalid"))?;
    let message = surface::DisplayText::new(format!(
        "subagent relay for task {task_id} attempt {attempt_id} stopped syncing: {reason}"
    ));
    Ok(vec![
        (
            surface::SurfaceScope::Thread,
            surface::SurfaceEvent::Session(surface::SessionPatch::HealthIssueAdded {
                previous_revision,
                next_revision,
                id: surface::SurfaceHealthIssueId::Projection(issue_commit_id.clone()),
                issue: surface::SurfaceHealthIssue::ProjectionDegraded {
                    commit_id: issue_commit_id,
                    fact_family: surface::SurfaceFactFamily::Subagent,
                },
            }),
        ),
        (
            surface::SurfaceScope::Thread,
            surface::SurfaceEvent::Session(surface::SessionPatch::RuntimeFault {
                class,
                message,
                causative_generation,
            }),
        ),
    ])
}

fn relay_error_is_corruption(error: &RelayError) -> bool {
    matches!(
        error,
        RelayError::Quarantined(_)
            | RelayError::Corrupt { .. }
            | RelayError::RecordTooLarge { .. }
            | RelayError::AttemptTooLarge { .. }
    )
}

fn relay_corruption_surface_events(
    previous_revision: surface::SessionHealthRevision,
    issue_commit_id: surface::SurfaceCommitId,
    task_id: &str,
    reason: &str,
    causative_generation: Option<surface::SurfaceOperationFence>,
) -> io::Result<Vec<(surface::SurfaceScope, surface::SurfaceEvent)>> {
    let next_revision = surface::SessionHealthRevision::try_new(
        previous_revision
            .get()
            .checked_add(1)
            .ok_or_else(|| io::Error::other("session health revision exhausted"))?,
    )
    .map_err(|_| io::Error::other("session health revision is invalid"))?;
    let message = surface::DisplayText::new(format!(
        "subagent relay for task {task_id} is quarantined: {reason}"
    ));
    Ok(vec![
        (
            surface::SurfaceScope::Thread,
            surface::SurfaceEvent::Session(surface::SessionPatch::HealthIssueAdded {
                previous_revision,
                next_revision,
                id: surface::SurfaceHealthIssueId::Projection(issue_commit_id.clone()),
                issue: surface::SurfaceHealthIssue::ProjectionDegraded {
                    commit_id: issue_commit_id,
                    fact_family: surface::SurfaceFactFamily::Subagent,
                },
            }),
        ),
        (
            surface::SurfaceScope::Thread,
            surface::SurfaceEvent::Session(surface::SessionPatch::RuntimeFault {
                class: surface::FailureClass::Persistence,
                message,
                causative_generation,
            }),
        ),
    ])
}

fn subagent_activity_projection(
    payload: &SubagentActivityPayload,
) -> (surface::DisplayText, Option<u32>, Option<UsageTotals>) {
    match payload {
        SubagentActivityPayload::Started { description, .. } => (description.clone(), None, None),
        SubagentActivityPayload::ChildThreadBound { thread_id } => (
            surface::DisplayText::new(format!(
                "child thread: {}",
                uuid::Uuid::from_bytes(*thread_id.as_bytes())
            )),
            None,
            None,
        ),
        SubagentActivityPayload::PhaseChanged { phase, turn } => (
            surface::DisplayText::new(match phase {
                surface::SurfaceSubagentPhase::Starting => "starting",
                surface::SurfaceSubagentPhase::Thinking => "thinking",
                surface::SurfaceSubagentPhase::Tool => "running a tool",
                surface::SurfaceSubagentPhase::Checkpointing => "saving a checkpoint",
                surface::SurfaceSubagentPhase::Completed => "completed",
                surface::SurfaceSubagentPhase::Failed => "failed",
                surface::SurfaceSubagentPhase::Cancelled => "cancelled",
            }),
            *turn,
            None,
        ),
        SubagentActivityPayload::ToolStarted { name, target, .. } => (
            target
                .as_ref()
                .map(|target| surface::DisplayText::new(format!("{name}: {}", target.as_str())))
                .unwrap_or_else(|| surface::DisplayText::new(name)),
            None,
            None,
        ),
        SubagentActivityPayload::ToolCompleted {
            status, summary, ..
        } => (
            summary.clone().unwrap_or_else(|| {
                surface::DisplayText::new(format!("tool completed: {status:?}"))
            }),
            None,
            None,
        ),
        SubagentActivityPayload::Usage { totals } => (
            surface::DisplayText::new("usage updated"),
            None,
            Some(totals.clone()),
        ),
        SubagentActivityPayload::CheckpointPublished {
            checkpoint_revision,
        } => (
            surface::DisplayText::new(format!("checkpoint {checkpoint_revision}")),
            None,
            None,
        ),
        SubagentActivityPayload::Completed { status, .. } => {
            use surface::SurfaceSubagentTerminalStatus as End;
            let word = match status {
                End::Completed => "completed",
                End::Failed => "failed",
                End::Cancelled => "cancelled",
                End::Blocked => "blocked",
            };
            (surface::DisplayText::new(word), None, None)
        }
    }
}

fn task_transcript_not_found(
    request_id: surface::SurfaceRequestId,
) -> surface::SurfaceReadResult<surface::TaskTranscriptSnapshot> {
    surface::SurfaceReadResult::NotFound {
        request_id,
        error: surface::SurfaceReadError {
            class: surface::SurfaceReadErrorClass::NotFound,
            code: surface::SurfaceReadErrorCode::NotFound,
            message: surface::DisplayText::new("task transcript was not found"),
            current_revision: None,
        },
    }
}

fn task_transcript_binding_error(
    request_id: surface::SurfaceRequestId,
    current_revision: Option<surface::SurfaceReadRevision>,
) -> surface::SurfaceReadResult<surface::TaskTranscriptSnapshot> {
    surface::SurfaceReadResult::Invalid {
        request_id,
        error: surface::SurfaceReadError {
            class: surface::SurfaceReadErrorClass::Invalid,
            code: surface::SurfaceReadErrorCode::BindingMismatch,
            message: surface::DisplayText::new("task transcript binding is invalid"),
            current_revision,
        },
    }
}

fn task_transcript_unavailable(
    request_id: surface::SurfaceRequestId,
) -> surface::SurfaceReadResult<surface::TaskTranscriptSnapshot> {
    surface::SurfaceReadResult::Unavailable {
        request_id,
        error: surface::SurfaceReadError {
            class: surface::SurfaceReadErrorClass::Unavailable,
            code: surface::SurfaceReadErrorCode::StoreUnavailable,
            message: surface::DisplayText::new("task transcript has no safe durable checkpoint"),
            current_revision: None,
        },
    }
}

fn surface_task_transcript_item(
    item: crate::agent_continuation::ChildTranscriptItem,
) -> Result<surface::TaskTranscriptItem, ()> {
    let item = match item {
        crate::agent_continuation::ChildTranscriptItem::User { content } => {
            surface::TaskTranscriptItem::User {
                content: surface_persisted_display_text(&content),
            }
        }
        crate::agent_continuation::ChildTranscriptItem::Assistant { content } => {
            surface::TaskTranscriptItem::Assistant {
                content: surface_persisted_display_text(&content),
            }
        }
        crate::agent_continuation::ChildTranscriptItem::ToolCall { id, name } => {
            surface::TaskTranscriptItem::ToolCall {
                id: surface::SurfaceHistoryId::try_new(id).map_err(|_| ())?,
                name: surface::NonEmptyText::try_new(name).map_err(|_| ())?,
            }
        }
        crate::agent_continuation::ChildTranscriptItem::ToolResult {
            id,
            content,
            status,
        } => surface::TaskTranscriptItem::ToolResult {
            id: surface::SurfaceHistoryId::try_new(id).map_err(|_| ())?,
            content: surface_persisted_display_text(&content),
            status: match status {
                // A tool call that returned while its side effect is still
                // running is presented like any other returned call; the
                // authoritative running state lives on the task record.
                orca_core::tool_types::ToolStatus::Running => {
                    surface::TaskTranscriptToolStatus::Completed
                }
                orca_core::tool_types::ToolStatus::Completed => {
                    surface::TaskTranscriptToolStatus::Completed
                }
                orca_core::tool_types::ToolStatus::Failed => {
                    surface::TaskTranscriptToolStatus::Failed
                }
                orca_core::tool_types::ToolStatus::Denied => {
                    surface::TaskTranscriptToolStatus::Denied
                }
                orca_core::tool_types::ToolStatus::NotImplemented => {
                    surface::TaskTranscriptToolStatus::NotImplemented
                }
                orca_core::tool_types::ToolStatus::Cancelled => {
                    surface::TaskTranscriptToolStatus::Cancelled
                }
                orca_core::tool_types::ToolStatus::Indeterminate => {
                    surface::TaskTranscriptToolStatus::Indeterminate
                }
            },
        },
    };
    Ok(item)
}

fn task_transcript_record_matches_surface_task(
    task_id: &surface::SurfaceTaskId,
    task: &surface::SurfaceTask,
    record: &crate::tasks::TaskTranscriptRecord,
) -> bool {
    // The surface task is the authority for the public fence.  The registry
    // publication revision is a separate repairable-mirror counter and is
    // intentionally not part of this comparison.  The surface leaves a child
    // un-nested while its parent is not one of its tasks (see
    // `resolve_subagent_parent_task_id`); a parent it does name must match.
    task.task_id == *task_id
        && record.task_id == task_id.as_str()
        && task
            .parent_task_id
            .as_ref()
            .is_none_or(|parent| record.parent_task_id.as_deref() == Some(parent.as_str()))
}

/// Resolves the child hierarchy from the repairable task mirror. A child may
/// publish its first activity before the parent task is materialized in the
/// current surface snapshot, so an absent parent is represented as an
/// un-nested task until a later projection can reconcile it.
fn resolve_subagent_parent_task_id(
    task_registry: &crate::tasks::TaskRegistry,
    task_id: &str,
    surface_tasks: &[surface::SurfaceTask],
) -> io::Result<Option<surface::SurfaceTaskId>> {
    let task = task_registry.get(task_id).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::PermissionDenied,
            "subagent activity task is missing from the task registry",
        )
    })?;
    let parent_task_id = task.parent_task_id.as_deref().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::PermissionDenied,
            "subagent activity task is missing its parent_task_id",
        )
    })?;
    let parent_task_id =
        surface::SurfaceTaskId::try_new(parent_task_id.to_string()).map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "subagent activity parent_task_id is invalid",
            )
        })?;
    Ok(surface_tasks
        .iter()
        .any(|task| task.task_id == parent_task_id)
        .then_some(parent_task_id))
}

impl ThreadActor {
    fn surface_subagent_relay_corruption(
        &mut self,
        task_id: &str,
        attempt_id: &str,
        error: impl fmt::Display,
        causative_generation: Option<surface::SurfaceOperationFence>,
    ) -> io::Result<()> {
        let reason = crate::thread_store::redact_sensitive_text(&error.to_string());
        let message = format!("subagent relay for task {task_id} is quarantined: {reason}");
        let issue_commit_id = relay_health_issue_commit_id(task_id, attempt_id);
        let issue_id = surface::SurfaceHealthIssueId::Projection(issue_commit_id.clone());
        let snapshot = self.resident_surface.coordinator.state().snapshot();
        let already_surfaced = snapshot
            .session_health
            .issues
            .iter()
            .any(|(current, _)| current == &issue_id);
        if !already_surfaced {
            let events = relay_corruption_surface_events(
                snapshot.session_health.revision,
                issue_commit_id.clone(),
                task_id,
                &reason,
                causative_generation,
            )?;
            let batch = self.surface_event_batch_with_commit_id(events, Some(issue_commit_id));
            self.commit_surface_actor_batch_with_retry(&batch)
                .map_err(|commit_error| {
                    io::Error::other(format!(
                        "failed to surface quarantined subagent relay: {commit_error:?}"
                    ))
                })?;
        }
        if already_surfaced {
            // A quarantined relay is sticky. Subsequent actor ticks should be
            // quiet no-ops once the typed health issue is already durable.
            return Ok(());
        }
        Err(io::Error::new(io::ErrorKind::InvalidData, message))
    }

    fn surface_subagent_relay_lifecycle_failure(
        &mut self,
        task_id: &str,
        attempt_id: &str,
        error: &io::Error,
        causative_generation: Option<surface::SurfaceOperationFence>,
    ) -> io::Result<bool> {
        let issue_commit_id = relay_health_issue_commit_id(task_id, attempt_id);
        let issue_id = surface::SurfaceHealthIssueId::Projection(issue_commit_id.clone());
        let Some(resident) = self.resident_surface.0.as_ref() else {
            return Err(io::Error::new(
                io::ErrorKind::NotConnected,
                "typed surface is unavailable while recording relay failure",
            ));
        };
        let snapshot = resident.coordinator.state().snapshot();
        if snapshot
            .session_health
            .issues
            .iter()
            .any(|(current, _)| current == &issue_id)
        {
            return Ok(false);
        }
        let reason = crate::thread_store::redact_sensitive_text(&error.to_string());
        let class = match error.kind() {
            io::ErrorKind::NotFound
            | io::ErrorKind::NotConnected
            | io::ErrorKind::PermissionDenied => surface::FailureClass::RuntimeInvariant,
            _ => surface::FailureClass::Persistence,
        };
        let events = relay_lifecycle_surface_events(
            snapshot.session_health.revision,
            issue_commit_id.clone(),
            task_id,
            attempt_id,
            &reason,
            class,
            causative_generation,
        )?;
        let batch = self.surface_event_batch_with_commit_id(events, Some(issue_commit_id));
        self.commit_surface_actor_batch_with_retry(&batch)
            .map_err(|commit_error| {
                io::Error::other(format!(
                    "failed to surface subagent relay lifecycle fault: {commit_error:?}"
                ))
            })?;
        Ok(true)
    }

    pub(super) fn record_subagent_relay_failure(
        &mut self,
        task_id: &str,
        attempt_id: &str,
        error: &io::Error,
        causative_generation: Option<surface::SurfaceOperationFence>,
    ) {
        match self.surface_subagent_relay_lifecycle_failure(
            task_id,
            attempt_id,
            error,
            causative_generation,
        ) {
            Ok(true) => eprintln!(
                "orca: subagent relay lifecycle fault recorded for {task_id} ({:?}): {error}",
                error.kind()
            ),
            Ok(false) => {}
            Err(record_error) => eprintln!(
                "orca: subagent relay lifecycle fault for {task_id} ({:?}): {error}; \
                 diagnostic persistence failed: {record_error}",
                error.kind()
            ),
        }
    }

    pub(super) fn record_subagent_relay_poll_failure(
        &mut self,
        task_id: &str,
        attempt_id: &str,
        error: &io::Error,
        causative_generation: Option<surface::SurfaceOperationFence>,
    ) {
        let (tracked_attempt, failures) = self
            .subagent_relay_failure_counts
            .entry(task_id.to_string())
            .or_insert_with(|| (attempt_id.to_string(), 0));
        if tracked_attempt != attempt_id {
            *tracked_attempt = attempt_id.to_string();
            *failures = 0;
        }
        *failures = failures.saturating_add(1);
        if *failures < SUBAGENT_RELAY_FAILURE_POLL_LIMIT {
            return;
        }
        self.record_subagent_relay_failure(task_id, attempt_id, error, causative_generation);
    }

    pub(super) fn clear_subagent_relay_poll_failure(&mut self, task_id: &str, attempt_id: &str) {
        if self
            .subagent_relay_failure_counts
            .get(task_id)
            .is_some_and(|(tracked_attempt, _)| tracked_attempt == attempt_id)
        {
            self.subagent_relay_failure_counts.remove(task_id);
        }
    }

    pub(super) fn admits_surface_client(
        &self,
        client: &surface::RuntimeSurfaceClientHandle,
        capability: surface::SurfaceCapability,
    ) -> bool {
        self.resident_surface.0.as_ref().is_some_and(|resident| {
            let admitted = resident.hub.admits_client(client);
            let capability_granted = client.grant().capabilities.as_set().contains(&capability);
            admitted && capability_granted
        })
    }

    /// `task_registry` is the session's: a running operation holds the
    /// thread state, so the caller passes the operation's handle to the same
    /// registry, and a transcript stays readable while its agent runs.
    pub(super) fn read_surface_task_transcript(
        &self,
        task_registry: Option<&crate::tasks::TaskRegistry>,
        request_id: surface::SurfaceRequestId,
        task_id: surface::SurfaceTaskId,
        expected_revision: surface::TaskRevision,
    ) -> Result<
        surface::SurfaceReadResult<surface::TaskTranscriptSnapshot>,
        surface::SurfaceClientCommandError,
    > {
        let Some(resident) = self.resident_surface.0.as_ref() else {
            return Err(surface::SurfaceClientCommandError::RuntimeUnavailable);
        };
        let snapshot = resident.coordinator.state().snapshot();
        let current_task = snapshot.tasks.iter().find(|task| task.task_id == task_id);
        let Some(current_task) = current_task else {
            return Ok(task_transcript_not_found(request_id));
        };
        let current_revision = surface::SurfaceReadRevision::Task {
            task_id: current_task.task_id.clone(),
            revision: current_task.revision,
        };
        if current_task.revision != expected_revision {
            return Ok(surface::SurfaceReadResult::Stale {
                request_id,
                error: surface::SurfaceReadError {
                    class: surface::SurfaceReadErrorClass::Stale,
                    code: surface::SurfaceReadErrorCode::StaleRevision,
                    message: surface::DisplayText::new("task transcript revision is stale"),
                    current_revision: Some(current_revision),
                },
            });
        }
        if current_task.task_type != surface::SurfaceTaskType::Subagent {
            return Ok(task_transcript_binding_error(
                request_id,
                Some(current_revision),
            ));
        }

        let Some(task_registry) = task_registry else {
            return Ok(task_transcript_unavailable(request_id));
        };
        let record = match task_registry.read_task_transcript(task_id.as_str()) {
            Ok(record) => record,
            Err(crate::tasks::TaskTranscriptReadError::NotFound) => {
                return Ok(task_transcript_not_found(request_id));
            }
            Err(crate::tasks::TaskTranscriptReadError::BindingMismatch) => {
                return Ok(task_transcript_binding_error(
                    request_id,
                    Some(current_revision),
                ));
            }
            Err(
                crate::tasks::TaskTranscriptReadError::Unavailable
                | crate::tasks::TaskTranscriptReadError::Corrupt,
            ) => return Ok(task_transcript_unavailable(request_id)),
        };
        if !task_transcript_record_matches_surface_task(&task_id, current_task, &record) {
            return Ok(task_transcript_binding_error(
                request_id,
                Some(current_revision),
            ));
        }
        let items = match record
            .items
            .into_iter()
            .map(surface_task_transcript_item)
            .collect::<Result<Vec<_>, _>>()
        {
            Ok(items) => items,
            Err(()) => return Ok(task_transcript_unavailable(request_id)),
        };

        Ok(surface::SurfaceReadResult::Found {
            request_id,
            revision: current_revision,
            value: surface::TaskTranscriptSnapshot {
                task_id,
                task_revision: expected_revision,
                checkpoint_revision: record.checkpoint_revision,
                turn: record.turn,
                usage: record.usage,
                complete: record.complete,
                items,
            },
        })
    }

    pub(super) fn surface_operation_batch(
        &self,
        operation_id: &surface::SurfaceOperationId,
        patches: Vec<surface::OperationPatch>,
    ) -> surface::SurfaceCommitBatch {
        self.surface_operation_batch_with_commit_id(operation_id, patches, None)
    }

    pub(super) fn surface_operation_batch_with_commit_id(
        &self,
        operation_id: &surface::SurfaceOperationId,
        patches: Vec<surface::OperationPatch>,
        commit_id: Option<surface::SurfaceCommitId>,
    ) -> surface::SurfaceCommitBatch {
        let generation_scope = patches.iter().find_map(|patch| match patch {
            surface::OperationPatch::GenerationReserved { generation } => {
                Some(generation.fence.clone())
            }
            surface::OperationPatch::GenerationStarted { fence, .. }
            | surface::OperationPatch::InputBindingsResolved { fence, .. }
            | surface::OperationPatch::InputBindingsFailed { fence, .. }
            | surface::OperationPatch::AgentLoopTurnStarted {
                turn: surface::SurfaceAgentLoopTurn { fence, .. },
            }
            | surface::OperationPatch::ModelRouteSelected { fence, .. }
            | surface::OperationPatch::GenerationStopped { fence, .. }
            | surface::OperationPatch::GenerationTransferred { fence, .. } => Some(fence.clone()),
            _ => None,
        });
        let events = patches
            .into_iter()
            .map(|patch| {
                let scope = match &patch {
                    surface::OperationPatch::GenerationReserved { generation } => {
                        surface::SurfaceScope::Generation {
                            fence: generation.fence.clone(),
                        }
                    }
                    surface::OperationPatch::GenerationStarted { fence, .. }
                    | surface::OperationPatch::InputBindingsResolved { fence, .. }
                    | surface::OperationPatch::InputBindingsFailed { fence, .. }
                    | surface::OperationPatch::ModelRouteSelected { fence, .. }
                    | surface::OperationPatch::GenerationStopped { fence, .. }
                    | surface::OperationPatch::GenerationTransferred { fence, .. } => {
                        surface::SurfaceScope::Generation {
                            fence: fence.clone(),
                        }
                    }
                    surface::OperationPatch::AgentLoopTurnStarted { turn } => {
                        surface::SurfaceScope::Generation {
                            fence: turn.fence.clone(),
                        }
                    }
                    surface::OperationPatch::FinalizationStarted { .. }
                        if generation_scope.is_some() =>
                    {
                        surface::SurfaceScope::Generation {
                            fence: generation_scope.clone().unwrap(),
                        }
                    }
                    _ => surface::SurfaceScope::Operation {
                        operation_id: operation_id.clone(),
                    },
                };
                (scope, surface::SurfaceEvent::Operation(patch))
            })
            .collect();
        self.surface_event_batch_with_commit_id(events, commit_id)
    }

    pub(super) fn surface_event_batch_with_commit_id(
        &self,
        events: Vec<(surface::SurfaceScope, surface::SurfaceEvent)>,
        commit_id: Option<surface::SurfaceCommitId>,
    ) -> surface::SurfaceCommitBatch {
        runtime_surface_event_batch(
            self.resident_surface.coordinator.state().snapshot(),
            events,
            commit_id,
        )
    }

    pub(super) fn commit_surface_generation_batch_with_retry(
        &mut self,
        fence: surface::SurfaceOperationFence,
        batch: &surface::SurfaceCommitBatch,
    ) -> io::Result<()> {
        for attempt in 0..SURFACE_SEMANTIC_COMMIT_RETRY_ATTEMPTS {
            match self
                .resident_surface
                .coordinator
                .commit_generation_batch(fence.clone(), batch)
            {
                Ok(_) => return Ok(()),
                Err(surface::SurfaceCommitError::Ledger(error))
                    if attempt + 1 < SURFACE_SEMANTIC_COMMIT_RETRY_ATTEMPTS
                        && matches!(
                            error,
                            surface::SurfaceLedgerError::AppendFailed
                                | surface::SurfaceLedgerError::PartialAppend
                                | surface::SurfaceLedgerError::CheckpointFailed
                        ) => {}
                Err(error) => {
                    return Err(io::Error::other(format!(
                        "failed to commit provider semantic batch: {error:?}"
                    )));
                }
            }
        }
        Err(io::Error::other(
            "provider semantic batch did not commit after bounded retries",
        ))
    }

    pub(super) fn prepare_queued_jsonl_resume(
        &mut self,
        active: &ActiveOperation,
        usage_delta: UsageTotals,
    ) -> Result<QueuedJsonlResumePreparation, RuntimeHostError> {
        let interrupted = active.surface_operation.clone().ok_or_else(|| {
            RuntimeHostError::ThreadStartFailed {
                message: "queued JSONL resume lost its interrupted generation fence".to_string(),
            }
        })?;
        let snapshot = self.resident_surface.coordinator.state().snapshot().clone();
        let operation = snapshot
            .foreground_operation
            .as_ref()
            .filter(|operation| operation.operation_id == interrupted.operation_id)
            .cloned()
            .ok_or_else(|| RuntimeHostError::ThreadStartFailed {
                message: "queued JSONL resume lost its foreground operation".to_string(),
            })?;
        if !matches!(
            &operation.pending_control,
            Some(surface::PendingControlIntent::ResumeAfterInterruptedStop {
                generation_fence,
            }) if generation_fence == &interrupted
        ) {
            return Err(RuntimeHostError::ThreadStartFailed {
                message: "queued JSONL resume lacks its durable control intent".to_string(),
            });
        }
        let generation_id = surface::SurfaceGenerationId::new(
            interrupted
                .generation_id
                .get()
                .checked_add(1)
                .ok_or_else(|| RuntimeHostError::ThreadStartFailed {
                    message: "queued JSONL resume generation id exhausted".to_string(),
                })?,
        );
        let successor_fence = surface::SurfaceOperationFence {
            thread_id: interrupted.thread_id.clone(),
            thread_owner_epoch: interrupted.thread_owner_epoch,
            operation_id: interrupted.operation_id.clone(),
            generation_id,
        };
        let previous = operation
            .generations
            .last()
            .filter(|generation| generation.fence == interrupted)
            .ok_or_else(|| RuntimeHostError::ThreadStartFailed {
                message: "queued JSONL resume predecessor disappeared".to_string(),
            })?;
        let successor = surface::GenerationRecord {
            fence: successor_fence.clone(),
            logical_turn_id: previous.logical_turn_id.clone(),
            input: previous.input.clone(),
            predecessor: Some(interrupted.clone()),
            attempt: surface::GenerationAttempt::RecoveryReplacement,
            goal_identity: None,
            replayability: previous.replayability.clone(),
            required_capabilities: previous.required_capabilities.clone(),
            capability_fingerprint: previous.capability_fingerprint.clone(),
            phase: surface::GenerationPhase::Reserved,
            started_witness: None,
            stop_reason: None,
        };
        let generation_scope = surface::SurfaceScope::Generation {
            fence: interrupted.clone(),
        };
        let mut suspend_events = snapshot
            .assistant_streams
            .iter()
            .filter(|stream| {
                stream.fence == interrupted
                    && stream.state == surface::SurfaceAssistantStreamState::Open
            })
            .map(|stream| {
                (
                    generation_scope.clone(),
                    surface::SurfaceEvent::Assistant(surface::AssistantPatch::StreamDiscarded {
                        stream_id: stream.stream_id.clone(),
                        reason: surface::AssistantDiscardReason::GenerationInterrupted,
                    }),
                )
            })
            .collect::<Vec<_>>();
        suspend_events.extend([
            (
                generation_scope,
                surface::SurfaceEvent::Operation(surface::OperationPatch::GenerationStopped {
                    fence: interrupted.clone(),
                    reason: surface::GenerationStopReason::InterruptedResumable,
                    usage_delta: surface_usage_totals(usage_delta),
                }),
            ),
            (
                surface::SurfaceScope::Operation {
                    operation_id: interrupted.operation_id.clone(),
                },
                surface::SurfaceEvent::Operation(surface::OperationPatch::Suspended {
                    operation_id: interrupted.operation_id.clone(),
                    cause: surface::SuspensionCause::Interrupted {
                        generation_id: interrupted.generation_id,
                    },
                }),
            ),
            (
                surface::SurfaceScope::Generation {
                    fence: successor_fence.clone(),
                },
                surface::SurfaceEvent::Operation(surface::OperationPatch::GenerationReserved {
                    generation: successor.clone(),
                }),
            ),
            (
                surface::SurfaceScope::Operation {
                    operation_id: interrupted.operation_id.clone(),
                },
                surface::SurfaceEvent::Operation(surface::OperationPatch::ControlIntentCommitted {
                    operation_id: interrupted.operation_id.clone(),
                    request_id: operation.request_id.clone(),
                    intent: surface::PendingControlIntent::ResumeStarting {
                        generation_fence: successor_fence.clone(),
                    },
                }),
            ),
        ]);
        let suspend_batch = self.surface_event_batch_with_commit_id(suspend_events, None);
        self.resident_surface
            .coordinator
            .commit_live_generation_suspend_batch(interrupted.clone(), &suspend_batch)
            .map_err(|error| RuntimeHostError::ThreadStartFailed {
                message: format!("queued JSONL resume suspension commit failed: {error:?}"),
            })?;

        let started_commit_id =
            surface::SurfaceCommitId::try_from_bytes(*uuid::Uuid::now_v7().as_bytes())
                .expect("generated UUID is v7");
        let started_batch = self.surface_operation_batch_with_commit_id(
            &interrupted.operation_id,
            vec![surface::OperationPatch::GenerationStarted {
                fence: successor_fence.clone(),
                witness: surface::GenerationStartedWitness {
                    started_commit_id: started_commit_id.clone(),
                    settings_revision: operation.intent.settings_revision,
                    policy_epoch: operation.intent.policy_epoch,
                    durable_replayability_digest: surface::canonical_replayability_digest(
                        &successor.replayability,
                    ),
                    capability_fingerprint: successor.capability_fingerprint.clone(),
                },
            }],
            Some(started_commit_id),
        );
        if let Err(error) =
            self.commit_surface_generation_batch_with_retry(successor_fence.clone(), &started_batch)
        {
            let message =
                format!("queued JSONL resume failed after durable successor reservation: {error}");
            let _ = self.repair_surface_resume_failure(
                &successor_fence,
                "queued JSONL resume start repair",
            );
            self.operation_recovery.terminal_blocked = Some(message.clone());
            return Ok(QueuedJsonlResumePreparation::RecoveryRequired { message });
        }

        let task_id = format!("typed-jsonl-resume-{}", uuid::Uuid::now_v7());
        let loop_batch = self.surface_operation_batch(
            &interrupted.operation_id,
            vec![surface::OperationPatch::AgentLoopTurnStarted {
                turn: surface::SurfaceAgentLoopTurn {
                    turn_id: successor.logical_turn_id,
                    fence: successor_fence.clone(),
                    ordinal: 0,
                    task_id: surface::SurfaceTaskId::try_new(task_id.clone())
                        .expect("generated task id is non-empty"),
                    admitted_main_task_id: None,
                    task_status: surface::SurfaceTaskRunningStatus::Running,
                },
            }],
        );
        if let Err(error) =
            self.commit_surface_generation_batch_with_retry(successor_fence.clone(), &loop_batch)
        {
            let message =
                format!("queued JSONL resume failed after durable successor start: {error}");
            let _ = self
                .repair_surface_resume_failure(&successor_fence, "queued JSONL resume loop repair");
            self.operation_recovery.terminal_blocked = Some(message.clone());
            return Ok(QueuedJsonlResumePreparation::RecoveryRequired { message });
        }
        Ok(QueuedJsonlResumePreparation::Started {
            successor_fence,
            task_id,
        })
    }

    pub(super) fn commit_surface_background_batch_with_retry(
        &mut self,
        fence: surface::SurfaceBackgroundFence,
        batch: &surface::SurfaceCommitBatch,
    ) -> io::Result<()> {
        for attempt in 0..SURFACE_SEMANTIC_COMMIT_RETRY_ATTEMPTS {
            match self
                .resident_surface
                .coordinator
                .commit_background_batch(fence.clone(), batch)
            {
                Ok(_) => return Ok(()),
                Err(surface::SurfaceCommitError::Ledger(error))
                    if attempt + 1 < SURFACE_SEMANTIC_COMMIT_RETRY_ATTEMPTS
                        && matches!(
                            error,
                            surface::SurfaceLedgerError::AppendFailed
                                | surface::SurfaceLedgerError::PartialAppend
                                | surface::SurfaceLedgerError::CheckpointFailed
                        ) => {}
                Err(error) => {
                    return Err(io::Error::other(format!(
                        "failed to commit background provider semantic batch: {error:?}"
                    )));
                }
            }
        }
        Err(io::Error::other(
            "background provider semantic batch did not commit after bounded retries",
        ))
    }

    pub(super) fn commit_surface_actor_batch_with_retry(
        &mut self,
        batch: &surface::SurfaceCommitBatch,
    ) -> Result<(), surface::SurfaceClientCommandError> {
        self.commit_surface_actor_batch_naming_failure(batch)
            .map_err(|_| surface::SurfaceClientCommandError::RuntimeUnavailable)
    }

    /// Like [`Self::commit_surface_actor_batch_with_retry`], keeping why the
    /// batch did not commit.
    pub(super) fn commit_surface_actor_batch_naming_failure(
        &mut self,
        batch: &surface::SurfaceCommitBatch,
    ) -> Result<(), ActorCommitFailure> {
        if self.operation_recovery.pending_manual_compaction.is_some() {
            return Err(ActorCommitFailure::ManualCompactionPending);
        }
        let mut attempts = 0;
        loop {
            attempts += 1;
            match self.resident_surface.coordinator.commit_actor_batch(batch) {
                Ok(_) => return Ok(()),
                Err(surface::SurfaceCommitError::Ledger(
                    surface::SurfaceLedgerError::AppendFailed
                    | surface::SurfaceLedgerError::PartialAppend
                    | surface::SurfaceLedgerError::CheckpointFailed,
                )) if attempts < SURFACE_SEMANTIC_COMMIT_RETRY_ATTEMPTS => {}
                Err(error) => return Err(ActorCommitFailure::Commit(error)),
            }
        }
    }

    pub(super) fn commit_surface_provider_steps(
        &mut self,
        active: Option<&ActiveOperation>,
        fence: surface::SurfaceOperationFence,
        identity: &orca_core::thread_item_projection::ModelResponseIdentity,
        steps: &[ProviderStep],
    ) -> io::Result<()> {
        let active_generation = active.is_some_and(|active| {
            active.surface_operation.as_ref() == Some(&fence)
                && !Self::surface_interaction_admission_closed(active)
        });
        if active_generation
            && self.resident_surface.coordinator.has_incomplete_batch()
            && self.has_pending_surface_transition_retry()
        {
            // Defer before projection consumes redaction or plan-parser state.
            // The pending transition owns the next surface cursor range.
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "provider stream is waiting for an earlier surface commit",
            ));
        }
        let snapshot = self.resident_surface.coordinator.state().snapshot().clone();
        let Some(projection) = self.generation_context_controller.provider_steps_events(
            &snapshot,
            active_generation,
            fence.clone(),
            identity,
            steps,
        )?
        else {
            return Ok(());
        };
        if !projection.events.is_empty() {
            let batch = self.surface_event_batch_with_commit_id(projection.events, None);
            match projection.background_fence {
                Some(background_fence) => {
                    self.commit_surface_background_batch_with_retry(background_fence, &batch)?;
                }
                None => self.commit_surface_generation_batch_with_retry(fence.clone(), &batch)?,
            }
        }
        for retry in projection.retries {
            self.resident_surface
                .hub
                .publish_provider_retry(&fence.operation_id, retry);
        }
        Ok(())
    }

    pub(super) fn commit_surface_subagent_activity(
        &mut self,
        active: &ActiveOperation,
        fence: surface::SurfaceOperationFence,
        event: SubagentActivityEvent,
    ) -> io::Result<SubagentActivityReceipt> {
        let phase = self.surface_generation_phase(&fence);
        if (active.surface_operation.as_ref() != Some(&fence)
            || phase == Some(surface::GenerationPhase::Stopped))
            && self.keeps_children_in_process()
            && matches!(event.owner, SubagentActivityOwner::Generation { .. })
        {
            return self.receive_late_kept_subagent_activity(&fence, &active.task_registry, event);
        }
        // The running turn's own generation, should its surface already show
        // it stopped, takes a child's end only from a host that keeps the
        // child, as the idle and later-turn routes do. The actor does not
        // hold a generation its surface shows stopped today; this keeps the
        // gate from relying on that.
        if !own_generation_takes(phase, &event, self.keeps_children_in_process()) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "subagent activity generation fence is stale or terminalizing",
            ));
        }
        self.commit_subagent_activity_checked(
            Some(active),
            Some(&fence),
            &active.task_registry,
            event,
        )
    }

    pub(super) fn keeps_children_in_process(&self) -> bool {
        self.agent_controller
            .as_ref()
            .is_some_and(|controller| controller.keeps_subagents_in_process())
    }

    /// The phase this thread's surface shows for the generation `fence`.
    fn surface_generation_phase(
        &self,
        fence: &surface::SurfaceOperationFence,
    ) -> Option<surface::GenerationPhase> {
        surface::generation_phase(self.resident_surface.coordinator.state().snapshot(), fence)
    }

    /// A kept child's end is committed under the generation that started it.
    /// Progress from that child is dropped once the generation has stopped.
    pub(super) fn receive_late_kept_subagent_activity(
        &mut self,
        fence: &surface::SurfaceOperationFence,
        task_registry: &crate::tasks::TaskRegistry,
        event: SubagentActivityEvent,
    ) -> io::Result<SubagentActivityReceipt> {
        self.commit_subagent_activity_checked(None, Some(fence), task_registry, event)
    }

    /// Commits a detached child event after the parent generation has ended.
    /// The durable task binding, rather than a stale generation fence, is the
    /// authority for this path.
    pub(super) fn commit_detached_subagent_activity(
        &mut self,
        task_registry: &crate::tasks::TaskRegistry,
        event: SubagentActivityEvent,
    ) -> io::Result<SubagentActivityReceipt> {
        self.commit_subagent_activity_checked(None, None, task_registry, event)
    }

    fn commit_subagent_activity_checked(
        &mut self,
        active: Option<&ActiveOperation>,
        fence: Option<&surface::SurfaceOperationFence>,
        task_registry: &crate::tasks::TaskRegistry,
        event: SubagentActivityEvent,
    ) -> io::Result<SubagentActivityReceipt> {
        // A generation that is ending admits no new child, but a child it
        // already started still reports, up to how it ended: refused, it
        // would stay running after the operation, and a cancelled turn would
        // fail on its refused end.
        if let (Some(active), Some(fence)) = (active, fence)
            && (active.surface_operation.as_ref() != Some(fence)
                || (Self::surface_interaction_admission_closed(active)
                    && matches!(event.payload, SubagentActivityPayload::Started { .. })))
        {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "subagent activity generation fence is stale or terminalizing",
            ));
        }
        if event.schema_version != SubagentActivityEvent::SCHEMA_VERSION || !event.verify_digest() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "subagent activity envelope failed schema or digest validation",
            ));
        }
        let detached_binding = match &event.owner {
            SubagentActivityOwner::Generation { operation_id } => {
                let Some(fence) = fence else {
                    return Err(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        "generation-owned subagent activity requires an active generation",
                    ));
                };
                if operation_id != &fence.operation_id {
                    return Err(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        "subagent activity owner does not match the active generation",
                    ));
                }
                None
            }
            SubagentActivityOwner::DetachedTask {
                task_id,
                task_revision,
                authority_digest,
            } => {
                if task_id != &event.task_id {
                    return Err(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        "detached subagent activity task identity is invalid",
                    ));
                }
                let binding = task_registry
                    .detached_subagent_binding(event.task_id.as_str())
                    .map_err(io::Error::other)?
                    .ok_or_else(|| {
                        io::Error::new(
                            io::ErrorKind::PermissionDenied,
                            "detached subagent owner binding is missing or stale",
                        )
                    })?;
                if binding.subagent_id != event.subagent_id.as_str()
                    || binding.task_revision != *task_revision
                    || binding.attempt_id != event.attempt_id
                    || binding.authority_digest != *authority_digest
                {
                    return Err(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        "detached subagent activity owner binding is invalid",
                    ));
                }
                Some(binding)
            }
        };
        let surface_attempt_id = surface::SurfaceTaskAttemptId::try_new(event.attempt_id.as_str())
            .map_err(|_| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    "invalid subagent attempt identity",
                )
            })?;
        let projection_owner = match (&event.owner, fence, detached_binding.as_ref()) {
            (SubagentActivityOwner::Generation { .. }, Some(fence), _) => {
                surface::SurfaceSubagentOwner::Generation {
                    fence: fence.clone(),
                }
            }
            (SubagentActivityOwner::DetachedTask { .. }, _, Some(binding)) => {
                surface::SurfaceSubagentOwner::DetachedTask {
                    owner: surface::SurfaceTaskOwnerRef::new(
                        event.task_id.clone(),
                        binding.task_revision,
                        surface_attempt_id.clone(),
                        binding.authority_digest,
                    ),
                }
            }
            _ => {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "subagent activity owner context is unavailable",
                ));
            }
        };

        let snapshot = self.resident_surface.coordinator.state().snapshot().clone();
        let late_fence = fence.filter(|_| active.is_none());
        if let Some(fence) = late_fence
            && (fence.thread_id != snapshot.thread.thread_id
                || fence.thread_owner_epoch != snapshot.thread.owner_epoch
                || surface::generation_phase(&snapshot, fence)
                    != Some(surface::GenerationPhase::Stopped))
        {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "subagent activity generation fence is stale or terminalizing",
            ));
        }
        if let Some(binding) = detached_binding.as_ref() {
            let Some(parent_fence) = binding.parent_fence.as_ref() else {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "detached subagent activity is missing its parent operation fence",
                ));
            };
            if parent_fence.thread_id != snapshot.thread.thread_id
                || !snapshot
                    .foreground_operation
                    .iter()
                    .chain(snapshot.queued_operations.iter())
                    .map(|operation| &operation.operation_id)
                    .chain(
                        snapshot
                            .background_operations
                            .iter()
                            .map(|operation| &operation.operation_id),
                    )
                    .chain(
                        snapshot
                            .operation_history
                            .iter()
                            .map(|operation| &operation.operation_id),
                    )
                    .any(|operation_id| *operation_id == parent_fence.operation_id)
            {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "detached subagent parent operation fence is not owned by this thread",
                ));
            }
        }
        let durable_receipt = self
            .resident_surface
            .coordinator
            .lookup_commit(&event.surface_commit_id);
        if let Some(stored_source_digest) = self
            .resident_surface
            .coordinator
            .lookup_subagent_source_digest(&event.surface_commit_id)
        {
            if stored_source_digest != event.digest {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "subagent activity commit id was reused with a conflicting source digest",
                ));
            }
            // The surface ledger is durable and therefore takes precedence
            // over the bounded in-memory cache. A committed event can be
            // retried after a lost reply; its sequence is already reflected
            // in the projection, so acknowledge it without applying a second
            // patch. A future sequence under the same id is a conflict.
            let current_sequence = snapshot
                .subagents
                .iter()
                .find(|subagent| subagent.subagent_id == event.subagent_id)
                .map_or(0, |subagent| subagent.revision.get());
            if event.source_sequence <= current_sequence {
                return Ok(SubagentActivityReceipt::Committed);
            }
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "subagent activity commit id was reused for a future sequence",
            ));
        }
        if durable_receipt.is_some()
            && self
                .resident_surface
                .coordinator
                .lookup_subagent_source_digest(&event.surface_commit_id)
                .is_none()
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "subagent activity commit id belongs to a different surface event",
            ));
        }

        // A command sender can lose the reply after the surface batch has
        // committed. Treat an exact retry as a no-op before validating the
        // next projection revision; otherwise the already-applied sequence
        // would be rejected as non-contiguous. Keep this cache bounded: the
        // durable surface ledger remains the recovery authority and detached
        // relay replay resumes from the projected revision after restart.
        if let Some((_, digest)) = self
            .subagent_activity_dedupe
            .iter()
            .find(|(commit_id, _)| *commit_id == event.surface_commit_id)
        {
            if *digest == event.digest {
                return Ok(SubagentActivityReceipt::Committed);
            }
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "subagent activity commit id was reused with a conflicting digest",
            ));
        }

        let existing_subagent = snapshot
            .subagents
            .iter()
            .find(|subagent| subagent.subagent_id == event.subagent_id);
        if late_fence.is_some()
            && !matches!(event.payload, SubagentActivityPayload::Completed { .. })
        {
            let record = task_registry.get(event.task_id.as_str());
            if !matches!(event.payload, SubagentActivityPayload::Started { .. })
                && existing_subagent.is_some_and(|subagent| {
                    subagent.task_id == event.task_id
                        && subagent.owner == projection_owner
                        && subagent.source.attempt_id == surface_attempt_id
                        && subagent.source.turn_id == event.turn_id
                        && subagent.source.source_sequence.checked_add(1)
                            == Some(event.source_sequence)
                        && super::thread_actor_operation::is_local_kept_subagent(
                            subagent,
                            self.keeps_children_in_process(),
                            record.as_ref(),
                        )
                })
            {
                return Ok(SubagentActivityReceipt::Dropped);
            }
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "subagent activity generation fence is stale or terminalizing",
            ));
        }
        let existing_task = snapshot
            .tasks
            .iter()
            .find(|task| task.task_id == event.task_id);
        let (activity, turn, usage) = subagent_activity_projection(&event.payload);
        // A kept child a person stopped ends as cancelled, from inside its
        // own turn; that end is the stop, and is shown as one.
        let stopped_by_person = matches!(
            &event.payload,
            SubagentActivityPayload::Completed {
                status: surface::SurfaceSubagentTerminalStatus::Cancelled,
                ..
            }
        ) && task_registry.get(event.task_id.as_str()).is_some_and(
            |record| {
                record.status == TaskStatus::Stopped
                    && crate::tasks::is_a_persons_stop(
                        record.control.stopped_by_person(),
                        record.result.as_deref(),
                    )
            },
        );
        let activity = if stopped_by_person {
            surface::DisplayText::new("stopped by user")
        } else {
            activity
        };
        let terminal = match &event.payload {
            SubagentActivityPayload::Completed {
                status,
                output,
                error,
                usage,
            } => Some((status.clone(), output.clone(), error.clone(), usage.clone())),
            _ => None,
        };

        let (task_patch, subagent_patch) = match (existing_task, existing_subagent, terminal) {
            (None, None, None) if event.source_sequence == 1 => {
                let SubagentActivityPayload::Started {
                    description,
                    batch_id,
                    batch_size,
                } = &event.payload
                else {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "first subagent activity must be started",
                    ));
                };
                let parent_task_id = resolve_subagent_parent_task_id(
                    task_registry,
                    event.task_id.as_str(),
                    snapshot.tasks.as_slice(),
                )?;
                let task = surface::SurfaceTask {
                    task_id: event.task_id.clone(),
                    revision: surface::TaskRevision::try_new(1)
                        .expect("one is a valid task revision"),
                    task_type: surface::SurfaceTaskType::Subagent,
                    status: surface::SurfaceTaskStatus::Running,
                    backgrounded: false,
                    description: description.clone(),
                    created_at: event.occurred_at,
                    started_at: Some(event.occurred_at),
                    completed_at: None,
                    parent_operation: fence.map(|fence| fence.operation_id.clone()).or_else(|| {
                        detached_binding.as_ref().and_then(|binding| {
                            binding
                                .parent_fence
                                .as_ref()
                                .map(|fence| fence.operation_id.clone())
                        })
                    }),
                    parent_task_id,
                    background_fence: None,
                    workflow_run_id: None,
                    subagent_id: Some(event.subagent_id.clone()),
                    pending_interaction_id: None,
                    usage: None,
                    result: None,
                    error: None,
                    retry_count: 0,
                    output_truncated: false,
                };
                let mut activity_history = Vec::new();
                orca_core::task_types::append_subagent_activity_history(
                    &mut activity_history,
                    description.as_str().to_string(),
                    None,
                    event.occurred_at.get(),
                );
                let subagent = surface::RunningSurfaceSubagent::try_new(surface::SurfaceSubagent {
                    subagent_id: event.subagent_id.clone(),
                    task_id: event.task_id.clone(),
                    revision: surface::SubagentRevision::try_new(1)
                        .expect("one is a valid subagent revision"),
                    description: description.clone(),
                    child_thread_id: None,
                    batch_id: surface::NonEmptyText::try_new(batch_id.clone()).map_err(|_| {
                        io::Error::new(io::ErrorKind::InvalidData, "invalid subagent batch id")
                    })?,
                    batch_size: (*batch_size).max(1),
                    status: surface::SurfaceSubagentStatus::Running,
                    activity: Some(description.clone()),
                    subagent_activity_history: activity_history,
                    turn: None,
                    usage: None,
                    output: None,
                    error: None,
                    continuation: task_registry
                        .continuation_projection(event.task_id.as_str())
                        .map_err(io::Error::other)?
                        .map(surface_subagent_continuation),
                    owner: projection_owner.clone(),
                    source: surface::SurfaceSubagentSource::new(
                        surface_attempt_id.clone(),
                        event.turn_id.clone(),
                        event.source_sequence,
                        event.occurred_at,
                        event.surface_commit_id.clone(),
                        event.digest.clone(),
                    ),
                })
                .map_err(|_| {
                    io::Error::new(io::ErrorKind::InvalidData, "invalid subagent start")
                })?;
                (
                    surface::TaskPatch::Upserted {
                        expected_revision: None,
                        task,
                    },
                    surface::SubagentPatch::Started {
                        expected_revision: surface::ExpectedAbsentSubagentRevision,
                        subagent,
                    },
                )
            }
            (Some(task), Some(subagent), terminal) => {
                if subagent.task_id != event.task_id || subagent.owner != projection_owner {
                    return Err(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        "subagent activity identity is not owned by this generation",
                    ));
                }
                let expected_sequence =
                    subagent.revision.get().checked_add(1).ok_or_else(|| {
                        io::Error::new(io::ErrorKind::InvalidData, "subagent revision overflow")
                    })?;
                if event.source_sequence != expected_sequence {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "subagent activity source sequence is not contiguous",
                    ));
                }
                let next_task_revision =
                    surface::TaskRevision::try_new(task.revision.get().checked_add(1).ok_or_else(
                        || io::Error::new(io::ErrorKind::InvalidData, "task revision overflow"),
                    )?)
                    .map_err(|_| {
                        io::Error::new(io::ErrorKind::InvalidData, "task revision overflow")
                    })?;
                let next_subagent_revision = surface::SubagentRevision::try_new(expected_sequence)
                    .map_err(|_| {
                        io::Error::new(io::ErrorKind::InvalidData, "subagent revision overflow")
                    })?;
                let mut next_task = task.clone();
                next_task.revision = next_task_revision;
                next_task.usage = usage
                    .clone()
                    .map(surface_usage_totals)
                    .or_else(|| task.usage.clone());
                // The surface projection is the authoritative history. The
                // registry mirror is repairable and may lag during relay
                // replay or actor recovery, so it must not be used to build
                // the next durable patch.
                let mut activity_history = existing_subagent
                    .map(|subagent| subagent.subagent_activity_history.clone())
                    .unwrap_or_default();
                let next_turn = turn.or(subagent.turn);
                let next_activity = activity.clone();
                orca_core::task_types::append_subagent_activity_history(
                    &mut activity_history,
                    next_activity.as_str().to_string(),
                    next_turn,
                    event.occurred_at.get(),
                );
                let subagent_patch = match terminal {
                    Some((status, output, error, terminal_usage)) => {
                        let error = if stopped_by_person {
                            error_after_a_persons_stop(error)
                        } else {
                            error
                        };
                        next_task.status = match status {
                            surface::SurfaceSubagentTerminalStatus::Completed => {
                                surface::SurfaceTaskStatus::Completed
                            }
                            surface::SurfaceSubagentTerminalStatus::Failed => {
                                surface::SurfaceTaskStatus::Failed
                            }
                            surface::SurfaceSubagentTerminalStatus::Blocked => {
                                surface::SurfaceTaskStatus::Blocked
                            }
                            surface::SurfaceSubagentTerminalStatus::Cancelled
                                if stopped_by_person =>
                            {
                                surface::SurfaceTaskStatus::Stopped
                            }
                            surface::SurfaceSubagentTerminalStatus::Cancelled => {
                                surface::SurfaceTaskStatus::Cancelled
                            }
                        };
                        next_task.completed_at = Some(event.occurred_at);
                        // A terminal child cannot leave an actionable
                        // approval marker behind. The detached mailbox is
                        // terminalized separately and the task projection
                        // must converge to the same state.
                        next_task.pending_interaction_id = None;
                        next_task.result = output.clone();
                        next_task.error = error.clone();
                        next_task.usage = terminal_usage
                            .clone()
                            .map(surface_usage_totals)
                            .or(next_task.usage.clone());
                        surface::SubagentPatch::Completed {
                            subagent_id: event.subagent_id.clone(),
                            expected_revision: subagent.revision,
                            next_revision: next_subagent_revision,
                            owner: projection_owner.clone(),
                            source: surface::SurfaceSubagentSource::new(
                                surface_attempt_id.clone(),
                                event.turn_id.clone(),
                                event.source_sequence,
                                event.occurred_at,
                                event.surface_commit_id.clone(),
                                event.digest.clone(),
                            ),
                            status,
                            output,
                            error,
                            usage: terminal_usage
                                .map(surface_usage_totals)
                                .or_else(|| subagent.usage.clone()),
                            subagent_activity_history: activity_history.clone(),
                            continuation: task_registry
                                .continuation_projection(event.task_id.as_str())
                                .map_err(io::Error::other)?
                                .map(surface_subagent_continuation),
                        }
                    }
                    None => match &event.payload {
                        SubagentActivityPayload::ChildThreadBound { thread_id } => {
                            surface::SubagentPatch::ChildThreadBound {
                                subagent_id: event.subagent_id.clone(),
                                expected_revision: subagent.revision,
                                next_revision: next_subagent_revision,
                                owner: projection_owner.clone(),
                                source: surface::SurfaceSubagentSource::new(
                                    surface_attempt_id.clone(),
                                    event.turn_id.clone(),
                                    event.source_sequence,
                                    event.occurred_at,
                                    event.surface_commit_id.clone(),
                                    event.digest.clone(),
                                ),
                                thread_id: thread_id.clone(),
                            }
                        }
                        _ => surface::SubagentPatch::Progress {
                            subagent_id: event.subagent_id.clone(),
                            expected_revision: subagent.revision,
                            next_revision: next_subagent_revision,
                            owner: projection_owner.clone(),
                            source: surface::SurfaceSubagentSource::new(
                                surface_attempt_id.clone(),
                                event.turn_id.clone(),
                                event.source_sequence,
                                event.occurred_at,
                                event.surface_commit_id.clone(),
                                event.digest.clone(),
                            ),
                            activity: activity.clone(),
                            turn: turn.or(subagent.turn),
                            usage: usage
                                .map(surface_usage_totals)
                                .or_else(|| subagent.usage.clone()),
                            subagent_activity_history: activity_history,
                            continuation: task_registry
                                .continuation_projection(event.task_id.as_str())
                                .map_err(io::Error::other)?
                                .map(surface_subagent_continuation),
                        },
                    },
                };
                (
                    surface::TaskPatch::StatusChanged {
                        task_id: next_task.task_id.clone(),
                        expected_revision: task.revision,
                        next_revision: next_task.revision,
                        status: next_task.status,
                        completed_at: next_task.completed_at,
                        result: next_task.result.clone(),
                        error: next_task.error.clone(),
                    },
                    subagent_patch,
                )
            }
            _ => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "subagent activity start/progress state is inconsistent",
                ));
            }
        };
        let batch = self.surface_event_batch_with_commit_id(
            vec![
                (
                    surface::SurfaceScope::Thread,
                    surface::SurfaceEvent::Task(task_patch),
                ),
                (
                    match &projection_owner {
                        surface::SurfaceSubagentOwner::Generation { fence } => {
                            surface::SurfaceScope::Generation {
                                fence: fence.clone(),
                            }
                        }
                        surface::SurfaceSubagentOwner::DetachedTask { .. } => {
                            surface::SurfaceScope::Thread
                        }
                    },
                    surface::SurfaceEvent::Subagent(subagent_patch),
                ),
            ],
            Some(event.surface_commit_id.clone()),
        );
        if let Some(receipt) = durable_receipt {
            let stored_batch_digest = match receipt {
                surface::SurfaceBatchReceipt::Recorded(receipt) => receipt.batch_digest,
                surface::SurfaceBatchReceipt::Ephemeral(receipt) => receipt.batch_digest,
            };
            if stored_batch_digest != batch.batch_digest {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "subagent activity commit id was reused with a conflicting batch digest",
                ));
            }
        }
        self.commit_surface_actor_batch_with_retry(&batch)
            .map_err(|error| {
                io::Error::other(format!("failed to commit subagent activity: {error:?}"))
            })?;

        if self.subagent_activity_dedupe.len() >= super::SUBAGENT_ACTIVITY_DEDUPE_CAPACITY {
            self.subagent_activity_dedupe.pop_front();
        }
        self.subagent_activity_dedupe
            .push_back((event.surface_commit_id.clone(), event.digest.clone()));

        // This is deliberately a repairable latest-state mirror. The source
        // event reached the surface ledger before the registry is touched.
        let _ = task_registry.update_subagent_activity_at(
            event.task_id.as_str(),
            activity.as_str().to_string(),
            turn,
            usage,
            event.occurred_at.get(),
        );
        Ok(SubagentActivityReceipt::Committed)
    }

    /// Replays detached child events through the same actor-owned commit path.
    /// Relay frames are never acknowledged by mutating the task mirror; the
    /// surface ledger's commit id is the replay cursor and deduplication key.
    pub(super) fn drain_subagent_relay(
        &mut self,
        active: &ActiveOperation,
        fence: surface::SurfaceOperationFence,
        task_id: &str,
        attempt_id: &str,
    ) -> io::Result<()> {
        // Cancellation is authoritative over late worker activity. Detached
        // workers may append a frame after the parent has requested stop; do
        // not feed that frame into a terminal surface task or retry it on
        // every actor tick.
        let replay_allowed = active
            .task_registry
            .subagent_relay_replay_allowed(task_id)
            .map_err(io::Error::other)?;
        if !replay_allowed {
            return Ok(());
        }
        let reader = active
            .task_registry
            .open_subagent_event_relay_reader(task_id, attempt_id)
            .map_err(io::Error::other)?;
        let mut after_sequence = self
            .resident_surface
            .coordinator
            .state()
            .snapshot()
            .subagents
            .iter()
            .find(|subagent| subagent.task_id.as_str() == task_id)
            .map_or(0, |subagent| subagent.revision.get());
        loop {
            let page = match reader.read_page_for_drain(after_sequence) {
                Ok(page) => page,
                Err(error) if relay_error_is_corruption(&error) => {
                    return self.surface_subagent_relay_corruption(
                        task_id,
                        attempt_id,
                        error,
                        Some(fence.clone()),
                    );
                }
                Err(error) => return Err(io::Error::other(error)),
            };
            if page.records.is_empty() {
                return Ok(());
            }
            for record in &page.records {
                let event: SubagentActivityEvent = match serde_json::from_slice(&record.payload) {
                    Ok(event) => event,
                    Err(error) => {
                        let relay_error = RelayError::Corrupt {
                            offset: 0,
                            reason: format!("invalid typed subagent activity payload: {error}"),
                        };
                        reader.quarantine_corrupt(&relay_error);
                        return self.surface_subagent_relay_corruption(
                            task_id,
                            attempt_id,
                            relay_error,
                            Some(fence.clone()),
                        );
                    }
                };
                if let Err(error) = validate_relay_activity_envelope(
                    &reader,
                    record,
                    &event,
                    task_id,
                    attempt_id,
                    after_sequence,
                ) {
                    return self.surface_subagent_relay_corruption(
                        task_id,
                        attempt_id,
                        error,
                        Some(fence.clone()),
                    );
                }
                if matches!(event.owner, SubagentActivityOwner::DetachedTask { .. }) {
                    self.commit_detached_subagent_activity(&active.task_registry, event)?;
                } else {
                    self.commit_surface_subagent_activity(active, fence.clone(), event)?;
                }
                after_sequence = record.source_sequence;
            }
            if !page.has_more {
                return Ok(());
            }
        }
    }

    /// Settles the detached children the surface still shows running although
    /// the task registry says they finished. A healthy relay delivers its
    /// Completed frame before the worker settles the registry, so a child that
    /// stays running past `SUBAGENT_SETTLE_GRACE` lost its relay: it was
    /// quarantined, another agent resumed the continuation, or the worker
    /// exited without a terminal frame. Without this the child showed as
    /// running for the rest of the session, restarts included.
    pub(super) fn settle_stranded_detached_subagents(
        &mut self,
        task_registry: &crate::tasks::TaskRegistry,
    ) {
        let snapshot = self.resident_surface.coordinator.state().snapshot().clone();
        let now_ms = chrono::Utc::now().timestamp_millis();
        let grace_ms = i64::try_from(SUBAGENT_SETTLE_GRACE.as_millis()).unwrap_or(i64::MAX);
        for subagent in snapshot.subagents.iter().filter(|subagent| {
            subagent.status == surface::SurfaceSubagentStatus::Running
                && matches!(
                    subagent.owner,
                    surface::SurfaceSubagentOwner::DetachedTask { .. }
                )
        }) {
            let Some(task) = snapshot
                .tasks
                .iter()
                .find(|task| task.task_id == subagent.task_id)
            else {
                continue;
            };
            let Ok(Some(record)) = task_registry.settled_subagent_record(task.task_id.as_str())
            else {
                continue;
            };
            if !registry_outcome_settles(task.status, record.status) {
                continue;
            }
            let settled_at_ms = record.completed_at_ms.or(record.last_activity_at_ms);
            if settled_at_ms.is_some_and(|at| now_ms.saturating_sub(at) < grace_ms) {
                continue;
            }
            let settled_at = surface::UnixMillis::new(settled_at_ms.unwrap_or(now_ms));
            let continuation = record
                .continuation_projection()
                .map(surface_subagent_continuation)
                .or_else(|| subagent.continuation.clone());
            let Ok(batch) =
                settled_subagent_batch(task, subagent, Some(&record), continuation, settled_at)
            else {
                continue;
            };
            let batch = self.surface_event_batch_with_commit_id(batch, None);
            // A failed commit leaves the child running; the next poll retries.
            let _ = self.commit_surface_actor_batch_with_retry(&batch);
        }
    }

    pub(super) fn settle_stranded_kept_subagents(&mut self, registry: &crate::tasks::TaskRegistry) {
        let Some(resident) = self.resident_surface.0.as_ref() else {
            return;
        };
        if !self.keeps_children_in_process() || registry.persistence_unavailable() {
            return;
        }
        let snapshot = resident.coordinator.state().snapshot();
        let candidates: Vec<_> = snapshot
            .subagents
            .iter()
            .filter_map(|row| {
                let surface::SurfaceSubagentOwner::Generation { fence } = &row.owner else {
                    return None;
                };
                if row.status != surface::SurfaceSubagentStatus::Running
                    || (row.child_thread_id.is_none() && row.continuation.is_some())
                    || surface::generation_phase(snapshot, fence)
                        != Some(surface::GenerationPhase::Stopped)
                {
                    return None;
                }
                let task = snapshot
                    .tasks
                    .iter()
                    .find(|task| task.task_id == row.task_id)?;
                Some((
                    task.clone(),
                    row.clone(),
                    fence.thread_owner_epoch < snapshot.thread.owner_epoch,
                ))
            })
            .collect();
        let now = chrono::Utc::now().timestamp_millis();
        for (task, row, previous_owner) in candidates {
            if !previous_owner && registry.local_subagent_end_pending(task.task_id.as_str()) {
                continue;
            }
            let Ok(record) = registry.refresh_task_from_persistence(task.task_id.as_str()) else {
                continue;
            };
            if record
                .as_ref()
                .is_some_and(|record| !record.is_settled_subagent() || record.worker_pid.is_some())
            {
                continue;
            }
            let outcome = record
                .as_ref()
                .map_or(TaskStatus::Failed, |record| record.status);
            let ended = record
                .as_ref()
                .and_then(|record| record.completed_at_ms.or(record.last_activity_at_ms));
            if !registry_outcome_settles(task.status, outcome)
                || (!previous_owner
                    && now.saturating_sub(ended.unwrap_or(row.source.occurred_at.get()))
                        < SUBAGENT_SETTLE_GRACE.as_millis() as i64)
            {
                continue;
            }
            let continuation = record
                .as_ref()
                .and_then(|record| record.continuation_projection())
                .map(surface_subagent_continuation)
                .or_else(|| row.continuation.clone());
            let Ok(events) = settled_subagent_batch(
                &task,
                &row,
                record.as_ref(),
                continuation,
                surface::UnixMillis::new(ended.unwrap_or(now)),
            ) else {
                continue;
            };
            let batch = self.surface_event_batch_with_commit_id(events, None);
            let _ = self.commit_surface_actor_batch_with_retry(&batch);
        }
    }

    /// Drains a relay whose parent generation is no longer resident.  The
    /// detached binding is checked by `commit_detached_subagent_activity` for
    /// every frame; no terminal generation fence is resurrected.
    pub(super) fn drain_detached_subagent_relay(
        &mut self,
        task_registry: &crate::tasks::TaskRegistry,
        binding: &crate::tasks::DetachedSubagentBinding,
    ) -> io::Result<()> {
        // See the active-generation drainer above. A stopped/cancelled child
        // is no longer an admissible recipient for progress, and its worker
        // can race one final relay append after cancellation.
        let replay_allowed = task_registry
            .subagent_relay_replay_allowed(&binding.task_id)
            .map_err(io::Error::other)?;
        if !replay_allowed {
            return Ok(());
        }
        let reader = task_registry
            .open_subagent_event_relay_reader(&binding.task_id, binding.attempt_id.as_str())
            .map_err(io::Error::other)?;
        let mut after_sequence = self
            .resident_surface
            .coordinator
            .state()
            .snapshot()
            .subagents
            .iter()
            .find(|subagent| subagent.task_id.as_str() == binding.task_id)
            .map_or(0, |subagent| subagent.source.source_sequence);
        loop {
            let page = match reader.read_page_for_drain(after_sequence) {
                Ok(page) => page,
                Err(error) if relay_error_is_corruption(&error) => {
                    return self.surface_subagent_relay_corruption(
                        &binding.task_id,
                        binding.attempt_id.as_str(),
                        error,
                        None,
                    );
                }
                Err(error) => return Err(io::Error::other(error)),
            };
            if page.records.is_empty() {
                return Ok(());
            }
            for record in &page.records {
                let event: SubagentActivityEvent = match serde_json::from_slice(&record.payload) {
                    Ok(event) => event,
                    Err(error) => {
                        let relay_error = RelayError::Corrupt {
                            offset: 0,
                            reason: format!("invalid typed subagent activity payload: {error}"),
                        };
                        reader.quarantine_corrupt(&relay_error);
                        return self.surface_subagent_relay_corruption(
                            &binding.task_id,
                            binding.attempt_id.as_str(),
                            relay_error,
                            None,
                        );
                    }
                };
                if let Err(error) = validate_relay_activity_envelope(
                    &reader,
                    record,
                    &event,
                    &binding.task_id,
                    binding.attempt_id.as_str(),
                    after_sequence,
                ) {
                    return self.surface_subagent_relay_corruption(
                        &binding.task_id,
                        binding.attempt_id.as_str(),
                        error,
                        None,
                    );
                }
                self.commit_detached_subagent_activity(task_registry, event)?;
                after_sequence = record.source_sequence;
            }
            if !page.has_more {
                return Ok(());
            }
        }
    }

    pub(super) fn commit_surface_provider_failure(
        &mut self,
        active: &mut ActiveOperation,
        fence: surface::SurfaceOperationFence,
        identity: &orca_core::thread_item_projection::ModelResponseIdentity,
        message: &str,
    ) -> io::Result<()> {
        self.commit_surface_provider_attempt_failure(active, fence, identity, None)?;
        active.surface_execution_failure = Some(surface::GenerationExecutionFailureClass::Provider);
        active.surface_execution_failure_diagnostic = Some(
            surface::SafeDiagnosticText::try_new(message).unwrap_or_else(|_| {
                surface::SafeDiagnosticText::try_new(
                    "provider execution failed with an invalid diagnostic",
                )
                .expect("fixed diagnostic is bounded")
            }),
        );
        Ok(())
    }

    pub(super) fn commit_surface_provider_attempt_failure(
        &mut self,
        active: &ActiveOperation,
        fence: surface::SurfaceOperationFence,
        identity: &orca_core::thread_item_projection::ModelResponseIdentity,
        retry: Option<orca_core::provider_types::ProviderRetry>,
    ) -> io::Result<()> {
        if active.surface_operation.as_ref() != Some(&fence) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "provider attempt failure generation fence is stale",
            ));
        }
        if Self::surface_interaction_admission_closed(active) {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "runtime generation is terminalizing",
            ));
        }
        let snapshot = self.resident_surface.coordinator.state().snapshot().clone();
        let events = self
            .generation_context_controller
            .provider_attempt_failure_events(&snapshot, &fence, identity)?;
        if !events.is_empty() {
            let batch = self.surface_event_batch_with_commit_id(events, None);
            self.commit_surface_generation_batch_with_retry(fence.clone(), &batch)?;
        }
        if let Some(retry) = retry {
            self.resident_surface
                .hub
                .publish_provider_retry(&fence.operation_id, Some(retry));
        }
        Ok(())
    }

    pub(super) fn commit_surface_provider_response(
        &mut self,
        active: &mut ActiveOperation,
        fence: surface::SurfaceOperationFence,
        response: &crate::model_response::RuntimeModelResponse,
    ) -> io::Result<crate::model_response::RuntimeModelResponse> {
        if active.surface_operation.as_ref() != Some(&fence) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "provider response generation fence is stale",
            ));
        }
        if !Self::surface_provider_response_admitted(active, response.cut_short) {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "runtime generation is terminalizing",
            ));
        }
        let snapshot = self.resident_surface.coordinator.state().snapshot().clone();
        let mut response =
            if response.cut_short == Some(orca_core::conversation::CutShort::Interrupted) {
                let partial = published_reply_prefix(
                    &snapshot,
                    &fence,
                    &response.identity,
                    response
                        .response
                        .assistant_content
                        .as_deref()
                        .unwrap_or_default(),
                );
                crate::provider_turn::cut_short_response(
                    partial,
                    &response.identity,
                    orca_core::conversation::CutShort::Interrupted,
                )
                .ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::Interrupted,
                        "cancelled before publishing assistant text",
                    )
                })?
            } else {
                response.clone()
            };
        // A tool-call id only has to be unique inside one response, but the
        // surface keys a tool by its id for the whole session. Rename the calls
        // that reuse an id from an *earlier* response (a provider deriving ids
        // deterministically, a relay, or a replayed turn) before they reach the
        // reducer, and hand the renamed response back so the conversation and
        // the tool results use the same names (issue #67).
        rename_tool_calls_held_by_earlier_responses(&snapshot, &mut response)?;
        let events = self
            .generation_context_controller
            .provider_response_events(
                &snapshot,
                &fence,
                &response,
                &orca_tools::registry::tool_registry_for_session(
                    Some(&self.handle.mcp_registry),
                    &active.config.external_tools,
                    active.config.tools.apply_patch,
                    active.config.alarms.interactive,
                ),
            )?;
        if events.is_empty() {
            return Ok(response);
        }
        let batch = self.surface_event_batch_with_commit_id(events, None);
        self.commit_surface_generation_batch_with_retry(fence, &batch)?;
        Ok(response)
    }

    pub(super) fn commit_surface_plan_update(
        &mut self,
        active: &ActiveOperation,
        fence: surface::SurfaceOperationFence,
        update: &orca_core::plan_types::UpdatePlanArgs,
    ) -> io::Result<()> {
        if active.surface_operation.as_ref() != Some(&fence)
            || Self::surface_interaction_admission_closed(active)
        {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "plan update generation fence is stale or terminalizing",
            ));
        }
        let snapshot = self.resident_surface.coordinator.state().snapshot().clone();
        let operation = Self::surface_operation_record(&snapshot, &fence.operation_id)
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "surface operation missing"))?;
        if !operation
            .generations
            .iter()
            .any(|generation| generation.fence == fence)
        {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "surface generation missing",
            ));
        }
        let revision =
            snapshot.plan.revision.get().checked_add(1).ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidData, "plan revision overflow")
            })?;
        let items = update
            .plan
            .iter()
            .map(|item| {
                Ok(surface::SurfacePlanItem {
                    step: surface::NonEmptyText::try_new(item.step.clone()).map_err(|_| {
                        io::Error::new(io::ErrorKind::InvalidInput, "plan step is empty")
                    })?,
                    priority: surface::SurfacePlanPriority::Medium,
                    status: match item.status {
                        orca_core::plan_types::PlanStatus::Pending => {
                            surface::SurfacePlanStatus::Pending
                        }
                        orca_core::plan_types::PlanStatus::InProgress => {
                            surface::SurfacePlanStatus::InProgress
                        }
                        orca_core::plan_types::PlanStatus::Completed => {
                            surface::SurfacePlanStatus::Completed
                        }
                    },
                })
            })
            .collect::<io::Result<Vec<_>>>()?;
        let plan = surface::SurfacePlanSnapshot {
            revision: surface::PlanRevision::try_new(revision).map_err(|_| {
                io::Error::new(io::ErrorKind::InvalidData, "plan revision is invalid")
            })?,
            explanation: update
                .explanation
                .as_deref()
                .map(surface_persisted_display_text),
            items,
            causative_generation: Some(fence.clone()),
        };
        let batch = self.surface_event_batch_with_commit_id(
            vec![(
                surface::SurfaceScope::Thread,
                surface::SurfaceEvent::Plan(plan),
            )],
            None,
        );
        self.commit_surface_actor_batch_with_retry(&batch)
            .map_err(|_| io::Error::other("failed to commit plan update facts"))
    }

    pub(super) fn surface_completed_tool_result(
        tool: &surface::SurfaceToolView,
        result: &orca_core::tool_types::ToolResult,
        cwd: &surface::CanonicalPath,
    ) -> io::Result<(surface::SurfaceToolResult, surface::DisplayText)> {
        if tool.request.name.as_str() != result.name.as_str() {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "tool completion name differs from the committed provider tool",
            ));
        }
        let kind = match result.kind {
            orca_core::tool_types::ToolResultKind::Success
            | orca_core::tool_types::ToolResultKind::Empty
            | orca_core::tool_types::ToolResultKind::NoMatches
            | orca_core::tool_types::ToolResultKind::Truncated => {
                surface::SurfaceToolResultKind::Success
            }
            orca_core::tool_types::ToolResultKind::Running => {
                surface::SurfaceToolResultKind::Success
            }
            orca_core::tool_types::ToolResultKind::PermissionDenied => {
                surface::SurfaceToolResultKind::Denied
            }
            orca_core::tool_types::ToolResultKind::InvalidInput => {
                surface::SurfaceToolResultKind::InvalidArguments
            }
            orca_core::tool_types::ToolResultKind::RuntimeError => {
                surface::SurfaceToolResultKind::Failed
            }
            orca_core::tool_types::ToolResultKind::Cancelled => {
                surface::SurfaceToolResultKind::Cancelled
            }
            orca_core::tool_types::ToolResultKind::Indeterminate => {
                surface::SurfaceToolResultKind::ExternalEffectAmbiguous
            }
        };
        let source = match result.source {
            orca_core::tool_types::ToolTerminalSource::Observed => {
                surface::ToolTerminalSource::Observed
            }
            orca_core::tool_types::ToolTerminalSource::CompatibilityRepair => {
                surface::ToolTerminalSource::CompatibilityRepair
            }
        };
        let invocation_started = match result.started {
            orca_core::tool_types::ToolInvocationStarted::Yes => {
                surface::ToolInvocationStarted::Yes
            }
            orca_core::tool_types::ToolInvocationStarted::No => surface::ToolInvocationStarted::No,
            orca_core::tool_types::ToolInvocationStarted::Unknown => {
                surface::ToolInvocationStarted::Unknown
            }
        };
        let terminal = surface::SurfaceToolTerminal {
            kind,
            source,
            invocation_started,
        };
        let output = result.output_preview().map(surface_persisted_display_text);
        let error = result.error.as_deref().map(surface_persisted_display_text);
        let content = output
            .clone()
            .or_else(|| error.clone())
            .unwrap_or_else(|| surface::DisplayText::new("(no output)"));
        let (output, error) = if output.is_none() && error.is_none() {
            if matches!(terminal.kind, surface::SurfaceToolResultKind::Success) {
                (Some(content.clone()), None)
            } else {
                (None, Some(content.clone()))
            }
        } else {
            (output, error)
        };
        Ok((
            surface::SurfaceToolResult {
                tool_call_id: tool.request.tool_call_id.clone(),
                name: tool.request.name.clone(),
                terminal,
                output,
                error,
                exit_code: if matches!(tool.request.action, surface::SurfaceToolAction::Shell) {
                    result.exit_code
                } else {
                    None
                },
                truncated: result.truncated,
                // The reducer takes a diff only from a write. Sessions from
                // older builds recorded DeepSeek edits as reads; theirs is lost
                // rather than failing the turn after the edit has landed.
                file_change: if matches!(tool.request.action, surface::SurfaceToolAction::Write) {
                    result.file_change_preview.as_deref().and_then(|preview| {
                        surface_file_change(
                            preview,
                            tool.request.target.as_ref().map(|target| target.as_str()),
                            cwd,
                        )
                    })
                } else {
                    None
                },
            },
            content,
        ))
    }

    pub(super) fn commit_surface_tool_results(
        &mut self,
        active: &mut ActiveOperation,
        fence: surface::SurfaceOperationFence,
        results: &[orca_core::tool_types::ToolResult],
    ) -> io::Result<()> {
        if active.surface_operation.as_ref() != Some(&fence) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "tool result generation fence is stale",
            ));
        }
        if results.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "tool completion batch is empty",
            ));
        }
        let snapshot = self.resident_surface.coordinator.state().snapshot();
        let operation = Self::surface_operation_record(&snapshot, &fence.operation_id)
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "surface operation missing"))?;
        let generation = operation
            .generations
            .iter()
            .find(|generation| generation.fence == fence)
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "surface generation missing"))?;
        let scope = surface::SurfaceScope::Generation {
            fence: fence.clone(),
        };
        let mut seen = BTreeSet::new();
        let mut events = Vec::with_capacity(results.len() * 2);
        for result in results {
            let tool_call_id = surface::SurfaceToolCallId::try_new(result.id.clone())
                .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "empty tool call id"))?;
            if !seen.insert(tool_call_id.clone()) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "tool completion batch repeats a tool call id",
                ));
            }
            let tool = snapshot
                .tools
                .iter()
                .find(|tool| tool.request.tool_call_id == tool_call_id)
                .ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "tool completion lacks a committed provider tool identity",
                    )
                })?;
            if tool.request.turn_id != generation.logical_turn_id || tool.result.is_some() {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "tool completion differs from the active committed provider tool",
                ));
            }
            let (completed, content) =
                Self::surface_completed_tool_result(tool, result, &snapshot.thread.cwd)?;
            let terminal = completed.terminal.clone();
            // What the tool wrote while it ran is recorded with its result,
            // so the conversation still holds it when it is read back: all
            // of it, or what follows the part recorded while the tool ran.
            // Output the view holds that is not the start of it came some
            // other way, and nothing recorded after it could be replayed.
            if let Some(chunk) = result.streamed_output.as_deref().and_then(|streamed| {
                unrecorded_tool_output(tool.streamed_output.as_str(), streamed)
            }) {
                events.push((
                    scope.clone(),
                    surface::SurfaceEvent::Tool(surface::ToolPatch::OutputDelta {
                        tool_call_id: tool_call_id.clone(),
                        offset: surface::ByteOffset::new(tool.output_bytes.get()),
                        chunk,
                    }),
                ));
            }
            events.push((
                scope.clone(),
                surface::SurfaceEvent::Tool(surface::ToolPatch::Completed { result: completed }),
            ));
            events.push((
                scope.clone(),
                surface::SurfaceEvent::Item(surface::ItemPatch::Added {
                    item: surface::SurfaceItem::ToolResultMessage {
                        id: surface::SurfaceItemId::new(),
                        turn_id: tool.request.turn_id.clone(),
                        tool_call_id,
                        content,
                        terminal,
                        pinned: false,
                    },
                }),
            ));
        }
        let batch = self.surface_event_batch_with_commit_id(events, None);
        self.commit_surface_generation_batch_with_retry(fence, &batch)
    }

    /// Records what a running tool wrote, after what is already recorded for
    /// it, so a surface shows it before the tool ends.
    pub(super) fn commit_surface_tool_output(
        &mut self,
        active: &mut ActiveOperation,
        fence: surface::SurfaceOperationFence,
        tool_call_id: &str,
        chunk: &str,
    ) -> io::Result<()> {
        if active.surface_operation.as_ref() != Some(&fence) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "tool output generation fence is stale",
            ));
        }
        let tool_call_id = surface::SurfaceToolCallId::try_new(tool_call_id.to_string())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "empty tool call id"))?;
        let snapshot = self.resident_surface.coordinator.state().snapshot();
        let tool = snapshot
            .tools
            .iter()
            .find(|tool| tool.request.tool_call_id == tool_call_id)
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "tool output lacks a committed provider tool identity",
                )
            })?;
        if tool.result.is_some() {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "tool output follows the tool's result",
            ));
        }
        let chunk = surface_persisted_display_text(chunk);
        if chunk.as_str().is_empty() {
            return Ok(());
        }
        let events = vec![(
            surface::SurfaceScope::Generation {
                fence: fence.clone(),
            },
            surface::SurfaceEvent::Tool(surface::ToolPatch::OutputDelta {
                tool_call_id,
                offset: surface::ByteOffset::new(tool.output_bytes.get()),
                chunk,
            }),
        )];
        let batch = self.surface_event_batch_with_commit_id(events, None);
        self.commit_surface_generation_batch_with_retry(fence, &batch)
    }

    /// Function intent contract:
    ///
    /// - Input: a previously validated durable tool intent, its historical
    ///   generation fence, matching recovered execution fingerprint, approved
    ///   interaction receipt, and complete execution dependencies.
    /// - Output: dispatches through the normal tool execution stack while
    ///   skipping only the completed approval gate, then commits the result to
    ///   the historical generation.
    /// - Errors: rejects missing/mismatched projected tools, stale fences,
    ///   non-requested state, existing start receipts, or any start/result
    ///   commit failure before exposing success.
    /// - State changes and external calls: commits durable InvocationStarted
    ///   before tool dispatch and never creates or mutates `ActiveOperation`.
    #[allow(dead_code, clippy::too_many_arguments)]
    pub(super) fn dispatch_recovered_tool_intent<W: io::Write>(
        &mut self,
        config: &RunConfig,
        events: &mut EventFactory,
        sink: &mut EventSink<W>,
        intent: &surface::ToolInvocationIntent,
        fence: &surface::SurfaceOperationFence,
        expected_execution_context_fingerprint: &surface::Sha256Digest,
        observed_execution_context_fingerprint: &surface::Sha256Digest,
        approval_receipt: &surface::SurfaceInteractionResolutionReceipt,
        dependencies: RecoveredToolExecutionDependencies<'_>,
        subagent_child_executor: crate::agent_child::ChildAgentExecutor<io::Sink>,
        workflow_child_executor: crate::agent_child::ChildAgentExecutor<
            crate::workflow::runner::SharedEventBuffer,
        >,
    ) -> io::Result<ToolExecutionCompletion> {
        let snapshot = self.resident_surface.coordinator.state().snapshot().clone();
        let operation = Self::surface_operation_record(&snapshot, &fence.operation_id)
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "surface operation missing"))?;
        let generation = operation
            .generations
            .iter()
            .find(|generation| generation.fence == *fence)
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "surface generation missing"))?;
        let tool = snapshot
            .tools
            .iter()
            .find(|tool| tool.request.tool_call_id == *intent.invocation_id())
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "recovered tool intent lacks a committed provider tool",
                )
            })?;
        if tool.request != *intent.request()
            || tool.request.turn_id != generation.logical_turn_id
            || tool.state != surface::SurfaceToolViewState::Requested
        {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "recovered tool intent does not match its requested historical projection",
            ));
        }
        let existing_started_receipt = tool.invocation_started.clone();
        let mut committer = RuntimeOwnedRecoveredToolCommitter { actor: self };
        execute_recovered_tool_intent(
            config,
            events,
            sink,
            intent,
            RecoveredToolInvocationAuthorization {
                fence,
                expected_execution_context_fingerprint,
                observed_execution_context_fingerprint,
                approval_receipt,
                existing_started_receipt: existing_started_receipt.as_ref(),
            },
            dependencies,
            subagent_child_executor,
            workflow_child_executor,
            &mut committer,
        )
    }

    /// Function intent contract:
    ///
    /// - Input: a validated durable pre-side-effect permission retry intent,
    ///   its historical fence/fingerprint, durable allow receipt and exact
    ///   permission response, plus rebuilt execution dependencies.
    /// - Output: re-dispatches the bound tool once without repeating approval,
    ///   consuming only the persisted permission answer.
    /// - Errors: rejects stale tools/fences, started projections, fingerprint
    ///   mismatch, non-allow receipts, or start/result commit failures.
    /// - State changes and external calls: commits `InvocationStarted` before
    ///   hooks/router/tool execution and never recreates an active operation.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn dispatch_recovered_permission_retry<W: io::Write>(
        &mut self,
        config: &RunConfig,
        events: &mut EventFactory,
        sink: &mut EventSink<W>,
        intent: &surface::PermissionRetryIntent,
        fence: &surface::SurfaceOperationFence,
        expected_execution_context_fingerprint: &surface::Sha256Digest,
        observed_execution_context_fingerprint: &surface::Sha256Digest,
        permission_receipt: &surface::SurfaceInteractionResolutionReceipt,
        permission_response: &crate::runtime_permission::RuntimePermissionResponse,
        dependencies: RecoveredToolExecutionDependencies<'_>,
        subagent_child_executor: crate::agent_child::ChildAgentExecutor<io::Sink>,
        workflow_child_executor: crate::agent_child::ChildAgentExecutor<
            crate::workflow::runner::SharedEventBuffer,
        >,
    ) -> io::Result<ToolExecutionCompletion> {
        let snapshot = self.resident_surface.coordinator.state().snapshot().clone();
        let operation = Self::surface_operation_record(&snapshot, &fence.operation_id)
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "surface operation missing"))?;
        let generation = operation
            .generations
            .iter()
            .find(|generation| generation.fence == *fence)
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "surface generation missing"))?;
        let tool = snapshot
            .tools
            .iter()
            .find(|tool| tool.request.tool_call_id == *intent.invocation_id())
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "recovered permission intent lacks a committed provider tool",
                )
            })?;
        if tool.request != *intent.tool()
            || tool.request.turn_id != generation.logical_turn_id
            || tool.state != surface::SurfaceToolViewState::Requested
            || tool.result.is_some()
        {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "recovered permission intent does not match its not-started historical tool",
            ));
        }
        let existing_started_receipt = tool.invocation_started.clone();
        let mut committer = RuntimeOwnedRecoveredToolCommitter { actor: self };
        execute_recovered_permission_retry_intent(
            config,
            events,
            sink,
            intent,
            RecoveredPermissionRetryAuthorization {
                fence,
                expected_execution_context_fingerprint,
                observed_execution_context_fingerprint,
                permission_receipt,
                permission_response,
                existing_started_receipt: existing_started_receipt.as_ref(),
            },
            dependencies,
            subagent_child_executor,
            workflow_child_executor,
            &mut committer,
        )
    }

    /// Function intent contract:
    ///
    /// - Input: a cold-recovery authority bound to one historical generation,
    ///   invocation id, durable `InvocationStarted` receipt revision, and one
    ///   completed observed tool result.
    /// - Output: commits only that tool terminal result and its paired durable
    ///   result item; an identical already-committed result succeeds
    ///   idempotently.
    /// - Errors: rejects stale fences/revisions, wrong invocation identities,
    ///   missing start receipts, non-observed/non-started terminals, and
    ///   conflicting repeated results without changing durable state.
    /// - State changes and external calls: may append one recorded historical
    ///   result batch; it does not create or mutate `ActiveOperation`, dispatch
    ///   a tool, or replay a provider response.
    #[allow(dead_code)]
    pub(super) fn commit_recovery_authorized_historical_tool_result(
        &mut self,
        authority: &surface::HistoricalToolResultCommitAuthority,
        result: &orca_core::tool_types::ToolResult,
    ) -> io::Result<()> {
        let fence = authority.historical_fence();
        let invocation_id = authority.invocation_id();
        let result_invocation_id = surface::SurfaceToolCallId::try_new(result.id.clone())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "empty tool call id"))?;
        if &result_invocation_id != invocation_id {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "recovered tool result invocation id differs from its authority",
            ));
        }
        let snapshot = self.resident_surface.coordinator.state().snapshot().clone();
        let operation = Self::surface_operation_record(&snapshot, &fence.operation_id)
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "surface operation missing"))?;
        let generation = operation
            .generations
            .iter()
            .find(|generation| generation.fence == *fence)
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "surface generation missing"))?;
        let tool = snapshot
            .tools
            .iter()
            .find(|tool| tool.request.tool_call_id == *invocation_id)
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "recovered tool completion lacks a committed provider tool identity",
                )
            })?;
        let receipt_matches = tool.invocation_started.as_ref().is_some_and(|receipt| {
            receipt.invocation_id() == invocation_id
                && receipt.fence() == fence
                && receipt.revision() == authority.expected_projection_revision()
        });
        if tool.request.turn_id != generation.logical_turn_id || !receipt_matches {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "recovered tool completion has a stale fence or invocation projection revision",
            ));
        }
        let (completed, content) =
            Self::surface_completed_tool_result(tool, result, &snapshot.thread.cwd)?;
        if !matches!(
            &completed.terminal,
            surface::SurfaceToolTerminal {
                source: surface::ToolTerminalSource::Observed,
                invocation_started: surface::ToolInvocationStarted::Yes,
                ..
            }
        ) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "recovered tool completion must be observed after a durable invocation start",
            ));
        }
        if let Some(existing) = &tool.result {
            return if existing == &completed {
                Ok(())
            } else {
                Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    "recovered tool completion conflicts with the durable terminal result",
                ))
            };
        }
        if tool.state != surface::SurfaceToolViewState::Running {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "recovered tool completion is stale for the projected invocation state",
            ));
        }
        let terminal = completed.terminal.clone();
        let scope = surface::SurfaceScope::Generation {
            fence: fence.clone(),
        };
        let batch = self.surface_event_batch_with_commit_id(
            vec![
                (
                    scope.clone(),
                    surface::SurfaceEvent::Tool(surface::ToolPatch::Completed {
                        result: completed,
                    }),
                ),
                (
                    scope,
                    surface::SurfaceEvent::Item(surface::ItemPatch::Added {
                        item: surface::SurfaceItem::ToolResultMessage {
                            id: surface::SurfaceItemId::new(),
                            turn_id: tool.request.turn_id.clone(),
                            tool_call_id: invocation_id.clone(),
                            content,
                            terminal,
                            pinned: false,
                        },
                    }),
                ),
            ],
            None,
        );
        for attempt in 0..SURFACE_SEMANTIC_COMMIT_RETRY_ATTEMPTS {
            match self
                .resident_surface
                .coordinator
                .commit_historical_tool_result_batch(authority, &batch)
            {
                Ok(_) => return Ok(()),
                Err(surface::SurfaceCommitError::Ledger(error))
                    if attempt + 1 < SURFACE_SEMANTIC_COMMIT_RETRY_ATTEMPTS
                        && matches!(
                            error,
                            surface::SurfaceLedgerError::AppendFailed
                                | surface::SurfaceLedgerError::PartialAppend
                                | surface::SurfaceLedgerError::CheckpointFailed
                        ) => {}
                Err(error) => {
                    return Err(io::Error::other(format!(
                        "failed to commit recovered historical tool result: {error:?}"
                    )));
                }
            }
        }
        Err(io::Error::other(
            "recovered historical tool result did not commit after bounded retries",
        ))
    }

    pub(super) fn commit_surface_workflow_started(
        &mut self,
        active: &ActiveOperation,
        fence: surface::SurfaceOperationFence,
        started: &surface::RuntimeWorkflowStarted,
    ) -> io::Result<surface::RuntimeWorkflowIngressReceipt> {
        if active.surface_operation.as_ref() != Some(&fence)
            || Self::surface_interaction_admission_closed(active)
        {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "workflow start generation fence is stale or terminalizing",
            ));
        }
        let snapshot = self.resident_surface.coordinator.state().snapshot();
        let operation = Self::surface_operation_record(snapshot, &fence.operation_id)
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "surface operation missing"))?;
        let generation = operation
            .generations
            .iter()
            .find(|generation| generation.fence == fence)
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "surface generation missing"))?;
        let tool = snapshot
            .tools
            .iter()
            .find(|tool| tool.request.tool_call_id == started.tool_call_id)
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "workflow start lacks a committed provider tool identity",
                )
            })?;
        if tool.request.turn_id != generation.logical_turn_id
            || !matches!(
                tool.request.name.as_str(),
                "Workflow" | "WorkflowDraftAction"
            )
            || tool.result.is_some()
            || snapshot
                .tasks
                .iter()
                .any(|task| task.task_id == started.task_id)
            || snapshot
                .workflows
                .iter()
                .any(|workflow| workflow.workflow_run_id == started.workflow_run_id)
        {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "workflow start differs from the active committed provider tool",
            ));
        }

        let task_revision = surface::TaskRevision::try_new(1).expect("one is valid");
        let workflow_revision = surface::WorkflowRevision::try_new(1).expect("one is valid");
        let task = surface::SurfaceTask {
            task_id: started.task_id.clone(),
            revision: task_revision,
            task_type: surface::SurfaceTaskType::Workflow,
            status: surface::SurfaceTaskStatus::Running,
            backgrounded: false,
            description: surface::DisplayText::new(started.name.as_str()),
            created_at: started.created_at,
            started_at: Some(started.created_at),
            completed_at: None,
            parent_operation: Some(fence.operation_id.clone()),
            parent_task_id: None,
            background_fence: None,
            workflow_run_id: Some(started.workflow_run_id.clone()),
            subagent_id: None,
            pending_interaction_id: None,
            usage: None,
            result: None,
            error: None,
            retry_count: 0,
            output_truncated: false,
        };
        let workflow = surface::SurfaceWorkflow {
            workflow_run_id: started.workflow_run_id.clone(),
            task_id: started.task_id.clone(),
            revision: workflow_revision,
            name: started.name.clone(),
            status: surface::SurfaceWorkflowStatus::Running,
            phases: started
                .phases
                .iter()
                .cloned()
                .map(|name| surface::SurfaceWorkflowPhase {
                    name,
                    status: surface::SurfaceWorkflowStatus::Queued,
                    started_at: None,
                    completed_at: None,
                    agent_count: 0,
                    summary: None,
                    error: None,
                })
                .collect(),
            agents: Vec::new(),
            result: None,
            error: None,
            parent: Some(fence.clone()),
        };
        let receipt = surface::RuntimeWorkflowIngressReceipt {
            workflow: surface::SurfaceWorkflowFence {
                workflow_run_id: started.workflow_run_id.clone(),
                workflow_revision,
                parent: Some(fence.clone()),
            },
            task: surface::SurfaceTaskFence {
                task_id: started.task_id.clone(),
                task_revision,
                background_owner: None,
            },
            tool_call_id: started.tool_call_id.clone(),
        };
        let batch = self.surface_event_batch_with_commit_id(
            vec![
                (
                    surface::SurfaceScope::Thread,
                    surface::SurfaceEvent::Task(surface::TaskPatch::Upserted {
                        expected_revision: None,
                        task,
                    }),
                ),
                (
                    surface::SurfaceScope::Thread,
                    surface::SurfaceEvent::Workflow(surface::WorkflowPatch::Started { workflow }),
                ),
            ],
            None,
        );
        self.commit_surface_actor_batch_with_retry(&batch)
            .map_err(|_| io::Error::other("failed to commit workflow start facts"))?;
        Ok(receipt)
    }

    pub(super) fn commit_surface_workflow_progress(
        &mut self,
        fence: surface::SurfaceOperationFence,
        progress: &surface::RuntimeWorkflowProgress,
    ) -> io::Result<()> {
        let snapshot = self.resident_surface.coordinator.state().snapshot();
        let task = snapshot
            .tasks
            .iter()
            .find(|task| task.task_id == progress.task_id)
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "workflow task missing"))?;
        let workflow = snapshot
            .workflows
            .iter()
            .find(|workflow| workflow.workflow_run_id == progress.workflow_run_id)
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "workflow missing"))?;
        if task.workflow_run_id.as_ref() != Some(&progress.workflow_run_id)
            || workflow.task_id != progress.task_id
            || workflow.parent.as_ref() != Some(&fence)
        {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "workflow progress identity is stale",
            ));
        }
        if !matches!(
            workflow.status,
            surface::SurfaceWorkflowStatus::Running | surface::SurfaceWorkflowStatus::AsyncLaunched
        ) {
            return Ok(());
        }

        let occurred_at = surface::UnixMillis::new(chrono::Utc::now().timestamp_millis());
        let mut phases = workflow.phases.clone();
        for phase in &progress.phases {
            let status = match phase.status {
                orca_core::workflow_types::WorkflowRunStatus::Queued => {
                    surface::SurfaceWorkflowStatus::Queued
                }
                orca_core::workflow_types::WorkflowRunStatus::Running => {
                    surface::SurfaceWorkflowStatus::Running
                }
                orca_core::workflow_types::WorkflowRunStatus::Paused => {
                    surface::SurfaceWorkflowStatus::Paused
                }
                orca_core::workflow_types::WorkflowRunStatus::Stopping => {
                    surface::SurfaceWorkflowStatus::Stopping
                }
                orca_core::workflow_types::WorkflowRunStatus::Stopped => {
                    surface::SurfaceWorkflowStatus::Stopped
                }
                orca_core::workflow_types::WorkflowRunStatus::Completed => {
                    surface::SurfaceWorkflowStatus::Completed
                }
                orca_core::workflow_types::WorkflowRunStatus::Failed => {
                    surface::SurfaceWorkflowStatus::Failed
                }
                orca_core::workflow_types::WorkflowRunStatus::Cancelled => {
                    surface::SurfaceWorkflowStatus::Cancelled
                }
                orca_core::workflow_types::WorkflowRunStatus::AsyncLaunched => {
                    surface::SurfaceWorkflowStatus::AsyncLaunched
                }
            };
            let existing = workflow
                .phases
                .iter()
                .find(|candidate| candidate.name.as_str() == phase.name);
            let started_at = existing.and_then(|phase| phase.started_at).or_else(|| {
                (status != surface::SurfaceWorkflowStatus::Queued).then_some(occurred_at)
            });
            let completed_at = existing.and_then(|phase| phase.completed_at).or_else(|| {
                matches!(
                    status,
                    surface::SurfaceWorkflowStatus::Stopped
                        | surface::SurfaceWorkflowStatus::Completed
                        | surface::SurfaceWorkflowStatus::Failed
                        | surface::SurfaceWorkflowStatus::Cancelled
                )
                .then_some(occurred_at)
            });
            let projected = surface::SurfaceWorkflowPhase {
                name: surface::NonEmptyText::try_new(phase.name.clone())
                    .map_err(|_| io::Error::other("workflow phase name is empty"))?,
                status,
                started_at,
                completed_at,
                agent_count: phase.agent_count,
                summary: phase.fallback.clone().map(surface::DisplayText::new),
                error: phase.error.clone().map(surface::DisplayText::new),
            };
            if let Some(existing) = phases
                .iter_mut()
                .find(|candidate| candidate.name == projected.name)
            {
                *existing = projected;
            } else {
                phases.push(projected);
            }
        }
        let updated_agents = progress
            .agents
            .iter()
            .map(|agent| {
                let phase = progress
                    .phases
                    .iter()
                    .find(|phase| agent.phase.as_deref() == Some(phase.name.as_str()))
                    .or_else(|| {
                        progress.phases.iter().find(|phase| {
                            agent.call_path == phase.name
                                || agent.call_path.starts_with(&format!("{}.", phase.name))
                                || agent.call_path.starts_with(&format!("{}/", phase.name))
                        })
                    })
                    .or_else(|| {
                        progress.phases.iter().find(|phase| {
                            phase.status == orca_core::workflow_types::WorkflowRunStatus::Running
                        })
                    })
                    .or_else(|| progress.phases.first())
                    .map(|phase| phase.name.clone())
                    .unwrap_or_else(|| "workflow".to_string());
                Ok(surface::SurfaceWorkflowAgent {
                    agent_id: surface::SurfaceSubagentId::try_new(agent.call_id.clone())
                        .map_err(|_| io::Error::other("workflow agent id is empty"))?,
                    phase: surface::NonEmptyText::try_new(phase)
                        .map_err(|_| io::Error::other("workflow agent phase is empty"))?,
                    status: match agent.status {
                        orca_core::workflow_types::WorkflowAgentStatus::Pending => {
                            surface::SurfaceWorkflowAgentStatus::Pending
                        }
                        orca_core::workflow_types::WorkflowAgentStatus::Running => {
                            surface::SurfaceWorkflowAgentStatus::Running
                        }
                        orca_core::workflow_types::WorkflowAgentStatus::Cached => {
                            surface::SurfaceWorkflowAgentStatus::Cached
                        }
                        orca_core::workflow_types::WorkflowAgentStatus::Completed => {
                            surface::SurfaceWorkflowAgentStatus::Completed
                        }
                        orca_core::workflow_types::WorkflowAgentStatus::Failed => {
                            surface::SurfaceWorkflowAgentStatus::Failed
                        }
                        orca_core::workflow_types::WorkflowAgentStatus::Cancelled => {
                            surface::SurfaceWorkflowAgentStatus::Cancelled
                        }
                    },
                    attempt: agent.attempt,
                    output: agent.output.clone().map(surface::DisplayText::new),
                    error: agent.error.clone().map(surface::DisplayText::new),
                    usage: agent.usage.map(surface_usage_totals),
                })
            })
            .collect::<io::Result<Vec<_>>>()?;
        let mut agents = workflow.agents.clone();
        for agent in updated_agents {
            if let Some(existing) = agents.iter_mut().find(|existing| {
                existing.agent_id == agent.agent_id && existing.attempt == agent.attempt
            }) {
                *existing = agent;
            } else {
                agents.push(agent);
            }
        }
        let next_revision = surface::WorkflowRevision::try_new(
            workflow
                .revision
                .get()
                .checked_add(1)
                .ok_or_else(|| io::Error::other("workflow revision exhausted"))?,
        )
        .map_err(|_| io::Error::other("workflow revision is invalid"))?;
        let batch = self.surface_event_batch_with_commit_id(
            vec![(
                surface::SurfaceScope::Thread,
                surface::SurfaceEvent::Workflow(surface::WorkflowPatch::ProgressUpdated {
                    fence: surface::SurfaceWorkflowFence {
                        workflow_run_id: workflow.workflow_run_id.clone(),
                        workflow_revision: workflow.revision,
                        parent: workflow.parent.clone(),
                    },
                    next_revision,
                    phases,
                    agents,
                }),
            )],
            None,
        );
        self.commit_surface_actor_batch_with_retry(&batch)
            .map_err(|error| {
                io::Error::other(format!("failed to commit workflow progress: {error:?}"))
            })
    }

    pub(super) fn commit_surface_workflow_finished(
        &mut self,
        active: &ActiveOperation,
        fence: surface::SurfaceOperationFence,
        finished: &surface::RuntimeWorkflowFinished,
    ) -> io::Result<()> {
        if active.surface_operation.as_ref() != Some(&fence) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "workflow finish generation fence is stale",
            ));
        }
        let snapshot = self.resident_surface.coordinator.state().snapshot();
        let operation = Self::surface_operation_record(snapshot, &fence.operation_id)
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "surface operation missing"))?;
        let generation = operation
            .generations
            .iter()
            .find(|generation| generation.fence == fence)
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "surface generation missing"))?;
        let tool = snapshot
            .tools
            .iter()
            .find(|tool| tool.request.tool_call_id == finished.receipt.tool_call_id)
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "workflow finish lacks its committed provider tool identity",
                )
            })?;
        let task = snapshot
            .tasks
            .iter()
            .find(|task| task.task_id == finished.receipt.task.task_id)
            .ok_or_else(|| {
                io::Error::new(io::ErrorKind::NotFound, "surface workflow task missing")
            })?;
        let workflow = snapshot
            .workflows
            .iter()
            .find(|workflow| workflow.workflow_run_id == finished.receipt.workflow.workflow_run_id)
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "surface workflow missing"))?;
        if tool.request.turn_id != generation.logical_turn_id
            || !matches!(
                tool.request.name.as_str(),
                "Workflow" | "WorkflowDraftAction"
            )
            || finished.receipt.workflow.parent.as_ref() != Some(&fence)
            || workflow.parent.as_ref() != Some(&fence)
            || task.revision != finished.receipt.task.task_revision
            || task.parent_operation.as_ref() != Some(&fence.operation_id)
            || task.workflow_run_id.as_ref() != Some(&workflow.workflow_run_id)
            || workflow.task_id != task.task_id
            || task.status != surface::SurfaceTaskStatus::Running
            || workflow.status != surface::SurfaceWorkflowStatus::Running
        {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "workflow finish receipt is stale or belongs to another generation",
            ));
        }

        let next_task_revision = surface::TaskRevision::try_new(
            task.revision
                .get()
                .checked_add(1)
                .ok_or_else(|| io::Error::other("workflow task revision exhausted"))?,
        )
        .map_err(|_| io::Error::other("workflow task revision is invalid"))?;
        let terminal_workflow_revision = surface::WorkflowRevision::try_new(
            workflow
                .revision
                .get()
                .checked_add(1)
                .ok_or_else(|| io::Error::other("workflow revision exhausted"))?,
        )
        .map_err(|_| io::Error::other("workflow revision is invalid"))?;
        let result_workflow_revision = surface::WorkflowRevision::try_new(
            terminal_workflow_revision
                .get()
                .checked_add(1)
                .ok_or_else(|| io::Error::other("workflow result revision exhausted"))?,
        )
        .map_err(|_| io::Error::other("workflow result revision is invalid"))?;
        let workflow_fence = surface::SurfaceWorkflowFence {
            workflow_run_id: workflow.workflow_run_id.clone(),
            workflow_revision: workflow.revision,
            parent: workflow.parent.clone(),
        };
        let (task_status, task_result, task_error, workflow_terminal, result_status, content) =
            match &finished.outcome {
                surface::RuntimeWorkflowOutcome::Completed { status_line } => (
                    surface::SurfaceTaskStatus::Completed,
                    Some(status_line.clone()),
                    None,
                    surface::WorkflowPatch::Completed {
                        fence: workflow_fence.clone(),
                        next_revision: terminal_workflow_revision,
                    },
                    surface::SurfaceWorkflowResultStatus::Success,
                    status_line.clone(),
                ),
                surface::RuntimeWorkflowOutcome::Failed { error } => (
                    surface::SurfaceTaskStatus::Failed,
                    None,
                    Some(error.clone()),
                    surface::WorkflowPatch::Failed {
                        fence: workflow_fence.clone(),
                        next_revision: terminal_workflow_revision,
                        error: error.clone(),
                    },
                    surface::SurfaceWorkflowResultStatus::Failed,
                    error.clone(),
                ),
                surface::RuntimeWorkflowOutcome::Cancelled { reason } => (
                    surface::SurfaceTaskStatus::Cancelled,
                    None,
                    Some(reason.clone()),
                    surface::WorkflowPatch::Cancelled {
                        fence: workflow_fence.clone(),
                        next_revision: terminal_workflow_revision,
                        reason: reason.clone(),
                    },
                    surface::SurfaceWorkflowResultStatus::Failed,
                    reason.clone(),
                ),
            };
        let result = surface::SurfaceWorkflowResult {
            result_id: surface::SurfaceWorkflowResultId::try_new(format!(
                "workflow-result-{}",
                workflow.workflow_run_id.as_str()
            ))
            .map_err(|_| io::Error::other("workflow result identity is invalid"))?,
            tool_use_id: Some(finished.receipt.tool_call_id.clone()),
            status: result_status,
            content,
            acknowledged_by_operation: None,
        };
        let batch = self.surface_event_batch_with_commit_id(
            vec![
                (
                    surface::SurfaceScope::Thread,
                    surface::SurfaceEvent::Task(surface::TaskPatch::StatusChanged {
                        task_id: task.task_id.clone(),
                        expected_revision: task.revision,
                        next_revision: next_task_revision,
                        status: task_status,
                        completed_at: Some(finished.completed_at),
                        result: task_result,
                        error: task_error,
                    }),
                ),
                (
                    surface::SurfaceScope::Thread,
                    surface::SurfaceEvent::Workflow(workflow_terminal),
                ),
                (
                    surface::SurfaceScope::Thread,
                    surface::SurfaceEvent::Workflow(surface::WorkflowPatch::ResultReady {
                        fence: surface::SurfaceWorkflowFence {
                            workflow_run_id: workflow.workflow_run_id.clone(),
                            workflow_revision: terminal_workflow_revision,
                            parent: Some(fence),
                        },
                        next_revision: result_workflow_revision,
                        result,
                    }),
                ),
            ],
            None,
        );
        self.commit_surface_actor_batch_with_retry(&batch)
            .map_err(|_| io::Error::other("failed to commit workflow completion facts"))
    }

    pub(super) fn committed_surface_mutation<T>(
        request_id: surface::SurfaceRequestId,
        operation_id: surface::SurfaceOperationId,
        batch: &surface::SurfaceCommitBatch,
        value: T,
    ) -> surface::MutationReply<T> {
        let event = &batch.events.as_slice()[0];
        surface::MutationReply::Committed {
            mutation: surface::CommittedMutation {
                request_id,
                target: surface::MutationTarget::Operation {
                    thread_id: batch.cursor_after.thread_id.clone(),
                    operation_id,
                },
                disposition: surface::MutationDisposition::Accepted,
                acknowledgements: surface::NonEmptyVec::try_new(vec![
                    surface::MutationCommitAck::ThreadLocalCursor {
                        cursor: batch.cursor_after.clone(),
                        family: surface::SurfaceFactFamily::Operation,
                        event_id: event.event_id.clone(),
                        commit_class: batch.commit_class.clone(),
                    },
                ])
                .expect("operation commit has one acknowledgement"),
            },
            value,
        }
    }

    pub(super) fn committed_surface_resume_mutation(
        request_id: surface::SurfaceRequestId,
        operation_id: surface::SurfaceOperationId,
        generation: surface::SurfaceOperationFence,
        resume_batch: &surface::SurfaceCommitBatch,
        started_batch: &surface::SurfaceCommitBatch,
    ) -> surface::MutationReply<surface::ResumeOperationOutput> {
        let reserved_event = &resume_batch.events.as_slice()[0];
        let resume_event = &resume_batch.events.as_slice()[1];
        let started_event = &started_batch.events.as_slice()[0];
        let receipt =
            |role, event: &surface::SurfaceEventEnvelope, batch: &surface::SurfaceCommitBatch| {
                surface::ResumeTransitionReceipt {
                    role,
                    event_id: event.event_id.clone(),
                    cursor: batch.cursor_after.clone(),
                    commit_class: batch.commit_class.clone(),
                }
            };
        let resume_starting = receipt(
            surface::ResumeTransitionRole::ResumeStarting,
            resume_event,
            resume_batch,
        );
        let generation_reserved = receipt(
            surface::ResumeTransitionRole::GenerationReserved,
            reserved_event,
            resume_batch,
        );
        let generation_started = receipt(
            surface::ResumeTransitionRole::GenerationStarted,
            started_event,
            started_batch,
        );
        let acknowledgement = |receipt: &surface::ResumeTransitionReceipt| {
            surface::MutationCommitAck::ThreadLocalCursor {
                cursor: receipt.cursor.clone(),
                family: surface::SurfaceFactFamily::Operation,
                event_id: receipt.event_id.clone(),
                commit_class: receipt.commit_class.clone(),
            }
        };
        surface::MutationReply::Committed {
            mutation: surface::CommittedMutation {
                request_id,
                target: surface::MutationTarget::Operation {
                    thread_id: generation.thread_id.clone(),
                    operation_id: operation_id.clone(),
                },
                disposition: surface::MutationDisposition::Accepted,
                acknowledgements: surface::NonEmptyVec::try_new(vec![
                    acknowledgement(&resume_starting),
                    acknowledgement(&generation_reserved),
                    acknowledgement(&generation_started),
                ])
                .expect("resume commit has three acknowledgements"),
            },
            value: surface::ResumeOperationOutput {
                operation_id,
                generation,
                resume_starting,
                generation_reserved,
                generation_started,
                waiter: surface::OperationWaiterHandle::new(),
            },
        }
    }

    pub(super) fn committed_settings_mutation<T>(
        &self,
        request_id: surface::SurfaceRequestId,
        batch: &surface::SurfaceCommitBatch,
        value: T,
    ) -> surface::MutationReply<T> {
        let event = &batch.events.as_slice()[0];
        surface::MutationReply::Committed {
            mutation: surface::CommittedMutation {
                request_id,
                target: surface::MutationTarget::RuntimeSettings {
                    host_incarnation: self
                        .resident_surface
                        .hub
                        .authority()
                        .host_incarnation()
                        .clone(),
                    thread_id: Some(batch.cursor_after.thread_id.clone()),
                },
                disposition: surface::MutationDisposition::Accepted,
                acknowledgements: surface::NonEmptyVec::try_new(vec![
                    surface::MutationCommitAck::ThreadLocalCursor {
                        cursor: batch.cursor_after.clone(),
                        family: surface::SurfaceFactFamily::Settings,
                        event_id: event.event_id.clone(),
                        commit_class: batch.commit_class.clone(),
                    },
                ])
                .expect("settings commit has one acknowledgement"),
            },
            value,
        }
    }

    pub(super) fn committed_pinned_context_mutation<T>(
        &self,
        request_id: surface::SurfaceRequestId,
        batch: &surface::SurfaceCommitBatch,
        value: T,
    ) -> surface::MutationReply<T> {
        let event = &batch.events.as_slice()[0];
        surface::MutationReply::Committed {
            mutation: surface::CommittedMutation {
                request_id,
                target: surface::MutationTarget::Thread {
                    thread_id: batch.cursor_after.thread_id.clone(),
                },
                disposition: surface::MutationDisposition::Accepted,
                acknowledgements: surface::NonEmptyVec::try_new(vec![
                    surface::MutationCommitAck::ThreadLocalCursor {
                        cursor: batch.cursor_after.clone(),
                        family: surface::SurfaceFactFamily::PinnedContext,
                        event_id: event.event_id.clone(),
                        commit_class: batch.commit_class.clone(),
                    },
                ])
                .expect("pinned context commit has one acknowledgement"),
            },
            value,
        }
    }

    pub(super) fn committed_interaction_mutation<T>(
        request_id: surface::SurfaceRequestId,
        interaction_id: surface::SurfaceInteractionId,
        batch: &surface::SurfaceCommitBatch,
        value: T,
    ) -> surface::MutationReply<T> {
        let event = &batch.events.as_slice()[0];
        surface::MutationReply::Committed {
            mutation: surface::CommittedMutation {
                request_id,
                target: surface::MutationTarget::Interaction {
                    thread_id: batch.cursor_after.thread_id.clone(),
                    interaction_id,
                },
                disposition: surface::MutationDisposition::Accepted,
                acknowledgements: surface::NonEmptyVec::try_new(vec![
                    surface::MutationCommitAck::ThreadLocalCursor {
                        cursor: batch.cursor_after.clone(),
                        family: surface::SurfaceFactFamily::Interaction,
                        event_id: event.event_id.clone(),
                        commit_class: batch.commit_class.clone(),
                    },
                ])
                .expect("interaction commit has one acknowledgement"),
            },
            value,
        }
    }

    pub(super) fn surface_operation_record<'a>(
        snapshot: &'a surface::SurfaceSnapshot,
        operation_id: &surface::SurfaceOperationId,
    ) -> Option<&'a surface::OperationRecord> {
        snapshot
            .foreground_operation
            .iter()
            .chain(snapshot.queued_operations.iter())
            .chain(snapshot.operation_history.iter())
            .find(|operation| operation.operation_id == *operation_id)
    }

    pub(super) fn surface_tool_for_runtime_request(
        &self,
        snapshot: &surface::SurfaceSnapshot,
        fence: &surface::SurfaceOperationFence,
        request: &orca_core::tool_types::ToolRequest,
        config: &orca_core::config::RunConfig,
    ) -> io::Result<surface::SurfaceToolRequest> {
        let tool_call_id = surface::SurfaceToolCallId::try_new(request.id.clone())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "empty tool call id"))?;
        let operation = Self::surface_operation_record(snapshot, &fence.operation_id)
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "surface operation missing"))?;
        let generation = operation
            .generations
            .iter()
            .find(|generation| generation.fence == *fence)
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "surface generation missing"))?;
        let tool = snapshot
            .tools
            .iter()
            .find(|tool| tool.request.tool_call_id == tool_call_id)
            .map(|tool| tool.request.clone())
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "tool interaction lacks a committed provider tool identity",
                )
            })?;
        let raw_arguments = request.raw_arguments.clone().unwrap_or_default();
        if tool.source_response_id.is_none()
            || tool.turn_id != generation.logical_turn_id
            || tool.name.as_str() != request.name.as_str()
            || !records_request_action_and_target(
                &tool,
                request,
                &orca_tools::registry::tool_registry_for_session(
                    Some(&self.handle.mcp_registry),
                    &config.external_tools,
                    config.tools.apply_patch,
                    config.alarms.interactive,
                ),
            )
            || tool.raw_arguments.as_str() != raw_arguments
            || tool.arguments_digest != surface_sha256(raw_arguments.as_bytes())
        {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "tool interaction differs from the committed provider request",
            ));
        }
        Ok(tool)
    }

    pub(super) fn capability_call_batch(
        &self,
        call: surface::SurfaceCapabilityCall,
    ) -> surface::SurfaceCommitBatch {
        crate::runtime_actor::capability::capability_call_batch(
            &self.resident_surface.coordinator.state().snapshot(),
            call,
        )
    }

    pub(super) fn capability_call_transition_batch(
        &self,
        calls: Vec<surface::SurfaceCapabilityCall>,
    ) -> surface::SurfaceCommitBatch {
        crate::runtime_actor::capability::capability_call_transition_batch(
            &self.resident_surface.coordinator.state().snapshot(),
            calls,
        )
    }

    pub(super) fn ambiguous_capability_tool_events(
        &self,
        call: &surface::SurfaceCapabilityCall,
    ) -> Result<
        Vec<(surface::SurfaceScope, surface::SurfaceEvent)>,
        surface::SurfaceClientCommandError,
    > {
        crate::runtime_actor::capability::ambiguous_capability_tool_events(
            &self.resident_surface.coordinator.state().snapshot(),
            call,
        )
    }

    pub(super) fn ambiguous_write_capability_batch(
        &self,
        call: surface::SurfaceCapabilityCall,
    ) -> Result<surface::SurfaceCommitBatch, surface::SurfaceClientCommandError> {
        crate::runtime_actor::capability::ambiguous_write_capability_batch(
            &self.resident_surface.coordinator.state().snapshot(),
            call,
        )
    }

    pub(super) fn terminal_create_completed_batch(
        &self,
        call: surface::SurfaceCapabilityCall,
        terminal_id: surface::SurfaceRemoteTerminalId,
    ) -> surface::SurfaceCommitBatch {
        crate::runtime_actor::capability::terminal_create_completed_batch(
            &self.resident_surface.coordinator.state().snapshot(),
            call,
            terminal_id,
        )
    }

    pub(super) fn ambiguous_terminal_create_capability_batch(
        &self,
        call: surface::SurfaceCapabilityCall,
    ) -> Result<surface::SurfaceCommitBatch, surface::SurfaceClientCommandError> {
        crate::runtime_actor::capability::ambiguous_terminal_create_capability_batch(
            &self.resident_surface.coordinator.state().snapshot(),
            call,
        )
    }

    pub(super) fn terminal_cleanup_started_batch(
        &self,
        call: surface::SurfaceCapabilityCall,
        lease: surface::SurfaceRemoteTerminalLease,
    ) -> surface::SurfaceCommitBatch {
        crate::runtime_actor::capability::terminal_cleanup_started_batch(
            &self.resident_surface.coordinator.state().snapshot(),
            call,
            lease,
        )
    }

    pub(super) fn terminal_release_started_batch(
        &self,
        call: surface::SurfaceCapabilityCall,
    ) -> surface::SurfaceCommitBatch {
        crate::runtime_actor::capability::terminal_release_started_batch(
            &self.resident_surface.coordinator.state().snapshot(),
            call,
        )
    }

    pub(super) fn terminal_cleanup_completed_batch(
        &self,
        call: surface::SurfaceCapabilityCall,
        lease: surface::SurfaceRemoteTerminalLease,
    ) -> surface::SurfaceCommitBatch {
        crate::runtime_actor::capability::terminal_cleanup_completed_batch(
            &self.resident_surface.coordinator.state().snapshot(),
            call,
            lease,
        )
    }

    pub(super) fn ambiguous_terminal_cleanup_capability_batch(
        &self,
        call: surface::SurfaceCapabilityCall,
        lease_id: surface::UuidV7,
        terminal_id: surface::SurfaceRemoteTerminalId,
    ) -> Result<surface::SurfaceCommitBatch, surface::SurfaceClientCommandError> {
        crate::runtime_actor::capability::ambiguous_terminal_cleanup_capability_batch(
            &self.resident_surface.coordinator.state().snapshot(),
            call,
            lease_id,
            terminal_id,
        )
    }
    pub(super) fn retry_surface_capability_transition(
        &mut self,
        call_id: &surface::SurfaceCapabilityCallId,
        physical_write_confirmed: bool,
    ) -> bool {
        let Some(RuntimeActorEffect::CommitCapability(effect)) = self
            .resident_surface
            .capability
            .retry_transition_effect(call_id, physical_write_confirmed)
        else {
            return true;
        };
        self.apply_surface_capability_commit(effect)
    }

    pub(super) fn apply_surface_capability_commit(
        &mut self,
        effect: CapabilityCommitEffect,
    ) -> bool {
        let committed = self
            .resident_surface
            .coordinator
            .commit_generation_batch(effect.fence().clone(), effect.batch())
            .is_ok();
        let step = crate::runtime_actor::capability::resolve_capability_commit(
            &mut self.resident_surface.capability,
            effect,
            committed,
        );
        match step {
            CapabilityCommitStep::Retained { reply } => {
                apply_optional_runtime_actor_reply_effect(reply);
                false
            }
            CapabilityCommitStep::Deferred {
                call_id,
                deferred_settlement,
                reply,
            } => {
                apply_optional_runtime_actor_reply_effect(reply);
                self.apply_deferred_surface_capability_settlement(&call_id, deferred_settlement);
                !self.resident_surface.capability.has_transition(&call_id)
            }
            CapabilityCommitStep::Finished { reply } => {
                apply_optional_runtime_actor_reply_effect(reply);
                true
            }
        }
    }

    pub(super) fn apply_deferred_surface_capability_settlement(
        &mut self,
        call_id: &surface::SurfaceCapabilityCallId,
        deferred_settlement: PendingSurfaceCapabilitySettlement,
    ) {
        match deferred_settlement {
            PendingSurfaceCapabilitySettlement::ReadTextFile {
                client,
                capability_revision,
                settlement,
            } => {
                let _ = self.settle_surface_acp_read_text_file(
                    &client,
                    call_id.clone(),
                    capability_revision,
                    settlement,
                );
            }
            PendingSurfaceCapabilitySettlement::WriteTextFile {
                client,
                capability_revision,
                settlement,
            } => {
                let _ = self.settle_surface_acp_write_text_file(
                    &client,
                    call_id.clone(),
                    capability_revision,
                    settlement,
                );
            }
            PendingSurfaceCapabilitySettlement::TerminalCreate {
                client,
                capability_revision,
                settlement,
            } => {
                let _ = self.settle_surface_acp_terminal_create(
                    &client,
                    call_id.clone(),
                    capability_revision,
                    settlement,
                );
            }
            PendingSurfaceCapabilitySettlement::TerminalObservation {
                client,
                capability_revision,
                settlement,
            } => {
                let _ = self.settle_surface_acp_terminal_observation(
                    &client,
                    call_id.clone(),
                    capability_revision,
                    settlement,
                );
            }
            PendingSurfaceCapabilitySettlement::TerminalCleanup {
                client,
                capability_revision,
                settlement,
            } => {
                let _ = self.settle_surface_acp_terminal_cleanup(
                    &client,
                    call_id.clone(),
                    capability_revision,
                    settlement,
                );
            }
            PendingSurfaceCapabilitySettlement::DispatchTerminalCleanup { route, dispatch } => {
                #[cfg(test)]
                crate::acp_stall_trace::record("actor_dispatch", &format!("{:?}", call_id));
                self.resident_surface.capability.try_claim_write(call_id);
                if let Err(error) = self
                    .resident_surface
                    .hub
                    .dispatch_acp_terminal_cleanup(&route, dispatch)
                {
                    #[cfg(test)]
                    crate::acp_stall_trace::record("actor_dispatch_err", &format!("{:?}", call_id));
                    let _ = self.settle_surface_terminal_cleanup_ambiguous(
                        call_id,
                        format!(
                            "ACP terminal cleanup dispatch failed after durable retry: {error:?}"
                        ),
                    );
                }
                #[cfg(test)]
                crate::acp_stall_trace::record("actor_dispatch_ok", &format!("{:?}", call_id));
            }
            PendingSurfaceCapabilitySettlement::BeginTerminalRelease {
                kill_call,
                lease_id,
                terminal_id,
            } => {
                if let Some((resident, waiter)) = self
                    .resident_surface
                    .capability
                    .take_call_with_waiter(call_id)
                {
                    let _ = self.begin_surface_terminal_release(
                        kill_call,
                        lease_id,
                        terminal_id,
                        resident,
                        waiter,
                    );
                }
            }
        }
    }

    pub(super) fn settle_surface_capability_transitions_for_shutdown(&mut self) -> bool {
        for _ in 0..SURFACE_SEMANTIC_COMMIT_RETRY_ATTEMPTS {
            if self.resident_surface.capability.transitions_empty() {
                return true;
            }
            let mut call_ids = self
                .resident_surface
                .capability
                .pending_transition_ids()
                .cloned()
                .collect::<Vec<_>>();
            call_ids.sort();
            for call_id in call_ids {
                self.retry_surface_capability_transition(&call_id, false);
            }
        }
        self.resident_surface.capability.transitions_empty()
    }

    pub(super) fn request_surface_acp_read_text_file(
        &mut self,
        active: &mut ActiveOperation,
        fence: surface::SurfaceOperationFence,
        request: orca_core::tool_types::ToolRequest,
        path: PathBuf,
        line: Option<u32>,
        limit: Option<u32>,
        reply: SyncSender<io::Result<String>>,
    ) {
        let result = (|| -> io::Result<()> {
            if active.surface_operation.as_ref() != Some(&fence)
                || Self::surface_interaction_admission_closed(active)
            {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "runtime capability generation fence is stale",
                ));
            }
            let snapshot = self.resident_surface.coordinator.state().snapshot().clone();
            let tool =
                self.surface_tool_for_runtime_request(&snapshot, &fence, &request, &active.config)?;
            let operation = Self::surface_operation_record(&snapshot, &fence.operation_id)
                .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "operation missing"))?;
            let surface::OperationOrigin::AcpPrompt { session_id, .. } = &operation.intent.origin
            else {
                return Err(io::Error::new(
                    io::ErrorKind::Unsupported,
                    "ACP client read requires an ACP prompt operation",
                ));
            };
            let origin_attachment = self
                .resident_surface
                .interactions
                .operation_origin_attachments
                .get(&fence.operation_id)
                .ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::NotConnected,
                        "ACP operation origin attachment is unavailable",
                    )
                })?;
            let route = self
                .resident_surface
                .hub
                .select_acp_capability_attachment(
                    surface::SurfaceCapabilityCallKind::ReadTextFile,
                    origin_attachment,
                )
                .ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::NotConnected,
                        "ACP read capability route is unavailable",
                    )
                })?;
            let path = surface::CanonicalPath::try_new(path).map_err(|error| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("invalid ACP read path: {error:?}"),
                )
            })?;
            let arguments = serde_json::to_vec(&(
                path.as_path()
                    .to_str()
                    .expect("canonical ACP path is valid UTF-8"),
                line,
                limit,
            ))
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
            let call_id =
                surface::SurfaceCapabilityCallId::try_from_bytes(*uuid::Uuid::now_v7().as_bytes())
                    .expect("generated UUID is v7");
            let call = surface::SurfaceCapabilityCall {
                call_id: call_id.clone(),
                acp_session_id: session_id.clone(),
                fence: fence.clone(),
                capability_revision: route.capability_revision,
                policy_epoch: operation.intent.policy_epoch,
                kind: surface::SurfaceCapabilityCallKind::ReadTextFile,
                arguments_digest: surface_sha256(&arguments),
                owning_tool_call_id: tool.tool_call_id,
                state: surface::SurfaceCapabilityCallState::Prepared,
            };
            let batch = self.capability_call_batch(call.clone());
            self.commit_surface_generation_batch_with_retry(fence.clone(), &batch)?;
            self.resident_surface.capability.register_call(
                call_id.clone(),
                ResidentSurfaceCapabilityCall::new(
                    route.attachment_id.clone(),
                    route.capability_revision,
                    false,
                    None,
                    Some(ResidentSurfaceCapabilityWaiter::ReadTextFile(reply.clone())),
                ),
            );
            let dispatch = surface::AcpReadTextFileDispatch {
                call_id: call_id.clone(),
                acp_session_id: session_id.clone(),
                capability_revision: route.capability_revision,
                path,
                line,
                limit,
            };
            if let Err(error) = self
                .resident_surface
                .hub
                .dispatch_acp_read_text_file(&route, dispatch)
            {
                let diagnostic = surface::SafeDiagnosticText::try_new(format!(
                    "ACP read dispatch failed: {error:?}"
                ))
                .expect("bounded fixed capability diagnostic");
                let mut failed = call;
                failed.state =
                    surface::SurfaceCapabilityCallState::FailedBeforeWrite { error: diagnostic };
                let failed_batch = self.capability_call_batch(failed);
                let waiter_error = io::Error::new(
                    io::ErrorKind::NotConnected,
                    "ACP read dispatch failed before write",
                );
                if self
                    .commit_surface_generation_batch_with_retry(fence.clone(), &failed_batch)
                    .is_err()
                {
                    self.resident_surface.capability.retain_transition(
                        call_id,
                        fence,
                        failed_batch,
                        Some(ResidentCapabilityController::read_waiter_outcome(Err(
                            waiter_error,
                        ))),
                    );
                    return Ok(());
                }
                self.resident_surface.capability.discard_call(&call_id);
                return Err(waiter_error);
            }
            Ok(())
        })();
        if let Err(error) = result {
            let _ = reply.send(Err(error));
        }
    }

    pub(super) fn authorize_surface_capability_settlement(
        &self,
        client: &surface::RuntimeSurfaceClientHandle,
        call_id: &surface::SurfaceCapabilityCallId,
        capability_revision: surface::CapabilityRevision,
    ) -> Result<surface::SurfaceCapabilityCall, surface::SurfaceClientCommandError> {
        if !self.resident_surface.capability.authorize_call(
            call_id,
            client.attachment_id(),
            capability_revision,
        ) {
            return Err(surface::SurfaceClientCommandError::Unauthorized);
        }
        let call = ResidentCapabilityController::surface_call(
            self.resident_surface.coordinator.state().snapshot(),
            call_id,
        )
        .ok_or(surface::SurfaceClientCommandError::Unauthorized)?;
        if call.capability_revision != capability_revision {
            return Err(surface::SurfaceClientCommandError::Unauthorized);
        }
        Ok(call)
    }

    pub(super) fn claim_surface_acp_read_text_file_write(
        &mut self,
        client: &surface::RuntimeSurfaceClientHandle,
        call_id: surface::SurfaceCapabilityCallId,
        capability_revision: surface::CapabilityRevision,
    ) -> Result<(), surface::SurfaceClientCommandError> {
        let mut call =
            self.authorize_surface_capability_settlement(client, &call_id, capability_revision)?;
        if call.kind != surface::SurfaceCapabilityCallKind::ReadTextFile
            || call.state != surface::SurfaceCapabilityCallState::Prepared
            || self.resident_surface.capability.has_transition(&call_id)
        {
            return Err(surface::SurfaceClientCommandError::Unauthorized);
        }
        if !self.resident_surface.capability.try_claim_write(&call_id) {
            return Err(surface::SurfaceClientCommandError::Unauthorized);
        }
        call.state = surface::SurfaceCapabilityCallState::WrittenAwaitingResponse;
        let fence = call.fence.clone();
        let batch = self.capability_call_batch(call);
        if self
            .commit_surface_generation_batch_with_retry(fence.clone(), &batch)
            .is_err()
        {
            self.resident_surface
                .capability
                .retain_transition(call_id, fence, batch, None);
            return Err(surface::SurfaceClientCommandError::RuntimeUnavailable);
        }
        Ok(())
    }

    pub(super) fn mark_surface_acp_read_text_file_written(
        &mut self,
        client: &surface::RuntimeSurfaceClientHandle,
        call_id: surface::SurfaceCapabilityCallId,
        capability_revision: surface::CapabilityRevision,
    ) -> Result<(), surface::SurfaceClientCommandError> {
        let call =
            self.authorize_surface_capability_settlement(client, &call_id, capability_revision)?;
        if call.kind != surface::SurfaceCapabilityCallKind::ReadTextFile {
            return Err(surface::SurfaceClientCommandError::Unauthorized);
        }
        if self.resident_surface.capability.has_transition(&call_id) {
            let is_written_transition = self
                .resident_surface
                .capability
                .transition_waits_for_written(&call_id);
            if !is_written_transition {
                return Err(surface::SurfaceClientCommandError::Unauthorized);
            }
            return self
                .retry_surface_capability_transition(&call_id, true)
                .then_some(())
                .ok_or(surface::SurfaceClientCommandError::RuntimeUnavailable);
        }
        if call.state != surface::SurfaceCapabilityCallState::WrittenAwaitingResponse {
            return Err(surface::SurfaceClientCommandError::Unauthorized);
        }
        if !self
            .resident_surface
            .capability
            .call_write_claimed(&call_id)
        {
            return Err(surface::SurfaceClientCommandError::Unauthorized);
        }
        self.resident_surface.capability.release_write(&call_id);
        Ok(())
    }

    pub(super) fn settle_surface_acp_read_text_file(
        &mut self,
        client: &surface::RuntimeSurfaceClientHandle,
        call_id: surface::SurfaceCapabilityCallId,
        capability_revision: surface::CapabilityRevision,
        settlement: surface::AcpReadTextFileSettlement,
    ) -> Result<(), surface::SurfaceClientCommandError> {
        let mut call =
            self.authorize_surface_capability_settlement(client, &call_id, capability_revision)?;
        if call.kind != surface::SurfaceCapabilityCallKind::ReadTextFile {
            return Err(surface::SurfaceClientCommandError::Unauthorized);
        }
        if self.resident_surface.capability.has_transition(&call_id) {
            let waits_for_written = self
                .resident_surface
                .capability
                .transition_waits_for_written(&call_id);
            if waits_for_written {
                if self
                    .resident_surface
                    .capability
                    .set_deferred_settlement(
                        &call_id,
                        PendingSurfaceCapabilitySettlement::ReadTextFile {
                            client: client.clone(),
                            capability_revision,
                            settlement,
                        },
                    )
                    .is_err()
                {
                    return Err(surface::SurfaceClientCommandError::Unauthorized);
                }
            }
            return self
                .retry_surface_capability_transition(&call_id, false)
                .then_some(())
                .ok_or(surface::SurfaceClientCommandError::RuntimeUnavailable);
        }
        let outcome = crate::runtime_actor::capability::settle_acp_read_text_file_call(
            &mut call, settlement,
        )?;
        let waiter_result = outcome.waiter_result;
        let physically_written_transition = outcome.physically_written;
        let fence = call.fence.clone();
        let mut transitions = physically_written_transition
            .into_iter()
            .collect::<Vec<_>>();
        transitions.push(call);
        let batch = self.capability_call_transition_batch(transitions);
        if self
            .commit_surface_generation_batch_with_retry(fence.clone(), &batch)
            .is_err()
        {
            self.resident_surface.capability.retain_transition(
                call_id,
                fence,
                batch,
                Some(ResidentCapabilityController::read_waiter_outcome(
                    waiter_result,
                )),
            );
            return Err(surface::SurfaceClientCommandError::RuntimeUnavailable);
        }
        apply_optional_runtime_actor_reply_effect(
            self.resident_surface.capability.apply_committed_transition(
                &call_id,
                Some(ResidentCapabilityController::read_waiter_outcome(
                    waiter_result,
                )),
                false,
            ),
        );
        Ok(())
    }

    pub(super) fn request_surface_acp_write_text_file(
        &mut self,
        active: &mut ActiveOperation,
        fence: surface::SurfaceOperationFence,
        request: orca_core::tool_types::ToolRequest,
        path: PathBuf,
        content: String,
        reply: SyncSender<io::Result<()>>,
    ) {
        let result = (|| -> io::Result<()> {
            if active.surface_operation.as_ref() != Some(&fence)
                || Self::surface_interaction_admission_closed(active)
            {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "runtime capability generation fence is stale",
                ));
            }
            let snapshot = self.resident_surface.coordinator.state().snapshot().clone();
            let tool =
                self.surface_tool_for_runtime_request(&snapshot, &fence, &request, &active.config)?;
            let operation = Self::surface_operation_record(&snapshot, &fence.operation_id)
                .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "operation missing"))?;
            let surface::OperationOrigin::AcpPrompt { session_id, .. } = &operation.intent.origin
            else {
                return Err(io::Error::new(
                    io::ErrorKind::Unsupported,
                    "ACP client write requires an ACP prompt operation",
                ));
            };
            let origin_attachment = self
                .resident_surface
                .interactions
                .operation_origin_attachments
                .get(&fence.operation_id)
                .ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::NotConnected,
                        "ACP operation origin attachment is unavailable",
                    )
                })?;
            let route = self
                .resident_surface
                .hub
                .select_acp_capability_attachment(
                    surface::SurfaceCapabilityCallKind::WriteTextFile,
                    origin_attachment,
                )
                .ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::NotConnected,
                        "ACP write capability route is unavailable",
                    )
                })?;
            let path = surface::CanonicalPath::try_new(path).map_err(|error| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("invalid ACP write path: {error:?}"),
                )
            })?;
            let content_digest = surface_sha256(content.as_bytes());
            let arguments = serde_json::to_vec(&(
                path.as_path()
                    .to_str()
                    .expect("canonical ACP path is valid UTF-8"),
                content_digest,
            ))
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
            let call_id =
                surface::SurfaceCapabilityCallId::try_from_bytes(*uuid::Uuid::now_v7().as_bytes())
                    .expect("generated UUID is v7");
            let call = surface::SurfaceCapabilityCall {
                call_id: call_id.clone(),
                acp_session_id: session_id.clone(),
                fence: fence.clone(),
                capability_revision: route.capability_revision,
                policy_epoch: operation.intent.policy_epoch,
                kind: surface::SurfaceCapabilityCallKind::WriteTextFile,
                arguments_digest: surface_sha256(&arguments),
                owning_tool_call_id: tool.tool_call_id,
                state: surface::SurfaceCapabilityCallState::Prepared,
            };
            let batch = self.capability_call_batch(call.clone());
            self.commit_surface_generation_batch_with_retry(fence.clone(), &batch)?;
            self.resident_surface.capability.register_call(
                call_id.clone(),
                ResidentSurfaceCapabilityCall::new(
                    route.attachment_id.clone(),
                    route.capability_revision,
                    false,
                    None,
                    Some(ResidentSurfaceCapabilityWaiter::WriteTextFile(
                        reply.clone(),
                    )),
                ),
            );
            let dispatch = surface::AcpWriteTextFileDispatch {
                call_id: call_id.clone(),
                acp_session_id: session_id.clone(),
                capability_revision: route.capability_revision,
                path,
                content,
            };
            if let Err(error) = self
                .resident_surface
                .hub
                .dispatch_acp_write_text_file(&route, dispatch)
            {
                let diagnostic = surface::SafeDiagnosticText::try_new(format!(
                    "ACP write dispatch failed: {error:?}"
                ))
                .expect("bounded fixed capability diagnostic");
                let mut failed = call;
                failed.state =
                    surface::SurfaceCapabilityCallState::FailedBeforeWrite { error: diagnostic };
                let failed_batch = self.capability_call_batch(failed);
                let waiter_error = io::Error::new(
                    io::ErrorKind::NotConnected,
                    "ACP write dispatch failed before write",
                );
                if self
                    .commit_surface_generation_batch_with_retry(fence.clone(), &failed_batch)
                    .is_err()
                {
                    self.resident_surface.capability.retain_transition(
                        call_id,
                        fence,
                        failed_batch,
                        Some(ResidentCapabilityController::write_waiter_outcome(Err(
                            waiter_error,
                        ))),
                    );
                    return Ok(());
                }
                self.resident_surface.capability.discard_call(&call_id);
                return Err(waiter_error);
            }
            Ok(())
        })();
        if let Err(error) = result {
            let _ = reply.send(Err(error));
        }
    }

    pub(super) fn permit_surface_acp_write_text_file_delivery(
        &mut self,
        client: &surface::RuntimeSurfaceClientHandle,
        call_id: surface::SurfaceCapabilityCallId,
        capability_revision: surface::CapabilityRevision,
    ) -> Result<(), surface::SurfaceClientCommandError> {
        let mut call =
            self.authorize_surface_capability_settlement(client, &call_id, capability_revision)?;
        if call.kind != surface::SurfaceCapabilityCallKind::WriteTextFile
            || call.state != surface::SurfaceCapabilityCallState::Prepared
            || self.resident_surface.capability.has_transition(&call_id)
            || self
                .resident_surface
                .capability
                .call_write_claimed(&call_id)
        {
            return Err(surface::SurfaceClientCommandError::Unauthorized);
        }
        call.state = surface::SurfaceCapabilityCallState::DeliveryPossible;
        let fence = call.fence.clone();
        let batch = self.capability_call_batch(call);
        if self
            .commit_surface_generation_batch_with_retry(fence.clone(), &batch)
            .is_err()
        {
            self.resident_surface
                .capability
                .retain_transition(call_id, fence, batch, None);
            return Err(surface::SurfaceClientCommandError::RuntimeUnavailable);
        }
        if !self.resident_surface.capability.try_claim_write(&call_id) {
            return Err(surface::SurfaceClientCommandError::Unauthorized);
        }
        Ok(())
    }

    pub(super) fn mark_surface_acp_write_text_file_written(
        &mut self,
        client: &surface::RuntimeSurfaceClientHandle,
        call_id: surface::SurfaceCapabilityCallId,
        capability_revision: surface::CapabilityRevision,
    ) -> Result<(), surface::SurfaceClientCommandError> {
        let mut call =
            self.authorize_surface_capability_settlement(client, &call_id, capability_revision)?;
        if call.kind != surface::SurfaceCapabilityCallKind::WriteTextFile {
            return Err(surface::SurfaceClientCommandError::Unauthorized);
        }
        if self.resident_surface.capability.has_transition(&call_id) {
            return self
                .retry_surface_capability_transition(&call_id, true)
                .then_some(())
                .ok_or(surface::SurfaceClientCommandError::RuntimeUnavailable);
        }
        if call.state != surface::SurfaceCapabilityCallState::DeliveryPossible
            || !self
                .resident_surface
                .capability
                .call_write_claimed(&call_id)
        {
            return Err(surface::SurfaceClientCommandError::Unauthorized);
        }
        call.state = surface::SurfaceCapabilityCallState::WrittenAwaitingResponse;
        let fence = call.fence.clone();
        let batch = self.capability_call_batch(call);
        if self
            .commit_surface_generation_batch_with_retry(fence.clone(), &batch)
            .is_err()
        {
            self.resident_surface
                .capability
                .retain_transition(call_id, fence, batch, None);
            return Err(surface::SurfaceClientCommandError::RuntimeUnavailable);
        }
        self.resident_surface.capability.release_write(&call_id);
        Ok(())
    }

    pub(super) fn settle_surface_acp_write_text_file(
        &mut self,
        client: &surface::RuntimeSurfaceClientHandle,
        call_id: surface::SurfaceCapabilityCallId,
        capability_revision: surface::CapabilityRevision,
        settlement: surface::AcpWriteTextFileSettlement,
    ) -> Result<(), surface::SurfaceClientCommandError> {
        let mut call =
            self.authorize_surface_capability_settlement(client, &call_id, capability_revision)?;
        if call.kind != surface::SurfaceCapabilityCallKind::WriteTextFile {
            return Err(surface::SurfaceClientCommandError::Unauthorized);
        }
        if self.resident_surface.capability.has_transition(&call_id) {
            if self
                .resident_surface
                .capability
                .set_deferred_settlement(
                    &call_id,
                    PendingSurfaceCapabilitySettlement::WriteTextFile {
                        client: client.clone(),
                        capability_revision,
                        settlement,
                    },
                )
                .is_err()
            {
                return Err(surface::SurfaceClientCommandError::Unauthorized);
            }
            return self
                .retry_surface_capability_transition(&call_id, false)
                .then_some(())
                .ok_or(surface::SurfaceClientCommandError::RuntimeUnavailable);
        }
        let waiter_result = crate::runtime_actor::capability::settle_acp_write_text_file_call(
            &mut call, settlement,
        )?;
        let fence = call.fence.clone();
        let batch = if matches!(
            &call.state,
            surface::SurfaceCapabilityCallState::ExternalEffectAmbiguous {
                effect_kind: surface::ExternalEffectKind::FileWrite,
                ..
            }
        ) {
            self.ambiguous_write_capability_batch(call)?
        } else {
            self.capability_call_batch(call)
        };
        if self
            .commit_surface_generation_batch_with_retry(fence.clone(), &batch)
            .is_err()
        {
            self.resident_surface.capability.retain_transition(
                call_id,
                fence,
                batch,
                Some(ResidentCapabilityController::write_waiter_outcome(
                    waiter_result,
                )),
            );
            return Err(surface::SurfaceClientCommandError::RuntimeUnavailable);
        }
        apply_optional_runtime_actor_reply_effect(
            self.resident_surface.capability.apply_committed_transition(
                &call_id,
                Some(ResidentCapabilityController::write_waiter_outcome(
                    waiter_result,
                )),
                false,
            ),
        );
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn request_surface_acp_terminal_create(
        &mut self,
        active: &mut ActiveOperation,
        fence: surface::SurfaceOperationFence,
        request: orca_core::tool_types::ToolRequest,
        command: String,
        args: Vec<String>,
        env: Vec<(String, String)>,
        cwd: Option<PathBuf>,
        output_byte_limit: Option<u64>,
        reply: SyncSender<io::Result<String>>,
    ) {
        let result = (|| -> io::Result<()> {
            if active.surface_operation.as_ref() != Some(&fence)
                || Self::surface_interaction_admission_closed(active)
            {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "runtime capability generation fence is stale",
                ));
            }
            let snapshot = self.resident_surface.coordinator.state().snapshot().clone();
            let tool =
                self.surface_tool_for_runtime_request(&snapshot, &fence, &request, &active.config)?;
            let operation = Self::surface_operation_record(&snapshot, &fence.operation_id)
                .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "operation missing"))?;
            let surface::OperationOrigin::AcpPrompt { session_id, .. } = &operation.intent.origin
            else {
                return Err(io::Error::new(
                    io::ErrorKind::Unsupported,
                    "ACP terminal create requires an ACP prompt operation",
                ));
            };
            let origin_attachment = self
                .resident_surface
                .interactions
                .operation_origin_attachments
                .get(&fence.operation_id)
                .ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::NotConnected,
                        "ACP operation origin attachment is unavailable",
                    )
                })?;
            let route = self
                .resident_surface
                .hub
                .select_acp_capability_attachment(
                    surface::SurfaceCapabilityCallKind::TerminalCreate,
                    origin_attachment,
                )
                .ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::NotConnected,
                        "ACP terminal capability route is unavailable",
                    )
                })?;
            if command.is_empty() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "ACP terminal command is empty",
                ));
            }
            let cwd = cwd
                .map(surface::CanonicalPath::try_new)
                .transpose()
                .map_err(|error| {
                    io::Error::new(
                        io::ErrorKind::InvalidInput,
                        format!("invalid ACP terminal cwd: {error:?}"),
                    )
                })?;
            let arguments = serde_json::to_vec(&(
                &command,
                &args,
                &env,
                cwd.as_ref().map(|path| path.as_path()),
                output_byte_limit,
            ))
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
            let call_id =
                surface::SurfaceCapabilityCallId::try_from_bytes(*uuid::Uuid::now_v7().as_bytes())
                    .expect("generated UUID is v7");
            let call = surface::SurfaceCapabilityCall {
                call_id: call_id.clone(),
                acp_session_id: session_id.clone(),
                fence: fence.clone(),
                capability_revision: route.capability_revision,
                policy_epoch: operation.intent.policy_epoch,
                kind: surface::SurfaceCapabilityCallKind::TerminalCreate,
                arguments_digest: surface_sha256(&arguments),
                owning_tool_call_id: tool.tool_call_id,
                state: surface::SurfaceCapabilityCallState::Prepared,
            };
            let batch = self.capability_call_batch(call.clone());
            self.commit_surface_generation_batch_with_retry(fence.clone(), &batch)?;
            self.resident_surface.capability.register_call(
                call_id.clone(),
                ResidentSurfaceCapabilityCall::new(
                    route.attachment_id.clone(),
                    route.capability_revision,
                    false,
                    None,
                    Some(ResidentSurfaceCapabilityWaiter::TerminalCreate(
                        reply.clone(),
                    )),
                ),
            );
            let dispatch = surface::AcpTerminalCreateDispatch {
                call_id: call_id.clone(),
                acp_session_id: session_id.clone(),
                capability_revision: route.capability_revision,
                command,
                args,
                env,
                cwd,
                output_byte_limit,
            };
            if let Err(error) = self
                .resident_surface
                .hub
                .dispatch_acp_terminal_create(&route, dispatch)
            {
                let diagnostic = surface::SafeDiagnosticText::try_new(format!(
                    "ACP terminal create dispatch failed: {error:?}"
                ))
                .expect("bounded fixed capability diagnostic");
                let mut failed = call;
                failed.state =
                    surface::SurfaceCapabilityCallState::FailedBeforeWrite { error: diagnostic };
                let failed_batch = self.capability_call_batch(failed);
                let waiter_error = io::Error::new(
                    io::ErrorKind::NotConnected,
                    "ACP terminal create dispatch failed before write",
                );
                if self
                    .commit_surface_generation_batch_with_retry(fence.clone(), &failed_batch)
                    .is_err()
                {
                    self.resident_surface.capability.retain_transition(
                        call_id,
                        fence,
                        failed_batch,
                        Some(
                            ResidentCapabilityController::terminal_create_waiter_outcome(Err(
                                waiter_error,
                            )),
                        ),
                    );
                    return Ok(());
                }
                self.resident_surface.capability.discard_call(&call_id);
                return Err(waiter_error);
            }
            Ok(())
        })();
        if let Err(error) = result {
            let _ = reply.send(Err(error));
        }
    }

    pub(super) fn permit_surface_acp_terminal_create_delivery(
        &mut self,
        client: &surface::RuntimeSurfaceClientHandle,
        call_id: surface::SurfaceCapabilityCallId,
        capability_revision: surface::CapabilityRevision,
    ) -> Result<(), surface::SurfaceClientCommandError> {
        let mut call =
            self.authorize_surface_capability_settlement(client, &call_id, capability_revision)?;
        if call.kind != surface::SurfaceCapabilityCallKind::TerminalCreate
            || call.state != surface::SurfaceCapabilityCallState::Prepared
            || self.resident_surface.capability.has_transition(&call_id)
            || self
                .resident_surface
                .capability
                .call_write_claimed(&call_id)
        {
            return Err(surface::SurfaceClientCommandError::Unauthorized);
        }
        call.state = surface::SurfaceCapabilityCallState::DeliveryPossible;
        let fence = call.fence.clone();
        let batch = self.capability_call_batch(call);
        if self
            .commit_surface_generation_batch_with_retry(fence.clone(), &batch)
            .is_err()
        {
            self.resident_surface
                .capability
                .retain_transition(call_id, fence, batch, None);
            return Err(surface::SurfaceClientCommandError::RuntimeUnavailable);
        }
        if !self.resident_surface.capability.try_claim_write(&call_id) {
            return Err(surface::SurfaceClientCommandError::Unauthorized);
        }
        Ok(())
    }

    pub(super) fn mark_surface_acp_terminal_create_written(
        &mut self,
        client: &surface::RuntimeSurfaceClientHandle,
        call_id: surface::SurfaceCapabilityCallId,
        capability_revision: surface::CapabilityRevision,
    ) -> Result<(), surface::SurfaceClientCommandError> {
        let mut call =
            self.authorize_surface_capability_settlement(client, &call_id, capability_revision)?;
        if call.kind != surface::SurfaceCapabilityCallKind::TerminalCreate {
            return Err(surface::SurfaceClientCommandError::Unauthorized);
        }
        if self.resident_surface.capability.has_transition(&call_id) {
            return self
                .retry_surface_capability_transition(&call_id, true)
                .then_some(())
                .ok_or(surface::SurfaceClientCommandError::RuntimeUnavailable);
        }
        if call.state != surface::SurfaceCapabilityCallState::DeliveryPossible
            || !self
                .resident_surface
                .capability
                .call_write_claimed(&call_id)
        {
            return Err(surface::SurfaceClientCommandError::Unauthorized);
        }
        call.state = surface::SurfaceCapabilityCallState::WrittenAwaitingResponse;
        let fence = call.fence.clone();
        let batch = self.capability_call_batch(call);
        if self
            .commit_surface_generation_batch_with_retry(fence.clone(), &batch)
            .is_err()
        {
            self.resident_surface
                .capability
                .retain_transition(call_id, fence, batch, None);
            return Err(surface::SurfaceClientCommandError::RuntimeUnavailable);
        }
        self.resident_surface.capability.release_write(&call_id);
        Ok(())
    }

    pub(super) fn settle_surface_acp_terminal_create(
        &mut self,
        client: &surface::RuntimeSurfaceClientHandle,
        call_id: surface::SurfaceCapabilityCallId,
        capability_revision: surface::CapabilityRevision,
        settlement: surface::AcpTerminalCreateSettlement,
    ) -> Result<(), surface::SurfaceClientCommandError> {
        let mut call =
            self.authorize_surface_capability_settlement(client, &call_id, capability_revision)?;
        if call.kind != surface::SurfaceCapabilityCallKind::TerminalCreate {
            return Err(surface::SurfaceClientCommandError::Unauthorized);
        }
        if self.resident_surface.capability.has_transition(&call_id) {
            if self
                .resident_surface
                .capability
                .set_deferred_settlement(
                    &call_id,
                    PendingSurfaceCapabilitySettlement::TerminalCreate {
                        client: client.clone(),
                        capability_revision,
                        settlement,
                    },
                )
                .is_err()
            {
                return Err(surface::SurfaceClientCommandError::Unauthorized);
            }
            return self
                .retry_surface_capability_transition(&call_id, false)
                .then_some(())
                .ok_or(surface::SurfaceClientCommandError::RuntimeUnavailable);
        }
        let outcome = crate::runtime_actor::capability::settle_acp_terminal_create_call(
            &mut call, settlement,
        )?;
        let waiter_result = outcome.waiter_result;
        let completed_terminal_id = outcome.completed_terminal_id;
        let fence = call.fence.clone();
        let batch = if let Some(terminal_id) = completed_terminal_id {
            self.terminal_create_completed_batch(call, terminal_id)
        } else if matches!(
            &call.state,
            surface::SurfaceCapabilityCallState::ExternalEffectAmbiguous {
                effect_kind: surface::ExternalEffectKind::TerminalCreate,
                ..
            }
        ) {
            self.ambiguous_terminal_create_capability_batch(call)?
        } else {
            self.capability_call_batch(call)
        };
        if self
            .commit_surface_generation_batch_with_retry(fence.clone(), &batch)
            .is_err()
        {
            self.resident_surface.capability.retain_transition(
                call_id,
                fence,
                batch,
                Some(ResidentCapabilityController::terminal_create_waiter_outcome(waiter_result)),
            );
            return Err(surface::SurfaceClientCommandError::RuntimeUnavailable);
        }
        apply_optional_runtime_actor_reply_effect(
            self.resident_surface.capability.apply_committed_transition(
                &call_id,
                Some(ResidentCapabilityController::terminal_create_waiter_outcome(waiter_result)),
                false,
            ),
        );
        Ok(())
    }

    pub(super) fn request_surface_acp_terminal_observation(
        &mut self,
        active: &mut ActiveOperation,
        fence: surface::SurfaceOperationFence,
        request: orca_core::tool_types::ToolRequest,
        terminal_id: String,
        kind: surface::SurfaceCapabilityCallKind,
        reply: SyncSender<io::Result<RuntimeAcpTerminalObservation>>,
    ) {
        let result = (|| -> io::Result<()> {
            if active.surface_operation.as_ref() != Some(&fence)
                || Self::surface_interaction_admission_closed(active)
            {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "runtime capability generation fence is stale",
                ));
            }
            if !matches!(
                kind,
                surface::SurfaceCapabilityCallKind::TerminalOutput
                    | surface::SurfaceCapabilityCallKind::TerminalWaitForExit
            ) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "invalid ACP terminal observation kind",
                ));
            }
            let terminal_id =
                surface::SurfaceRemoteTerminalId::try_new(terminal_id).map_err(|_| {
                    io::Error::new(io::ErrorKind::InvalidInput, "invalid ACP terminal identity")
                })?;
            let snapshot = self.resident_surface.coordinator.state().snapshot().clone();
            let tool =
                self.surface_tool_for_runtime_request(&snapshot, &fence, &request, &active.config)?;
            let has_live_lease = snapshot
                .tools
                .iter()
                .find(|candidate| candidate.request.tool_call_id == tool.tool_call_id)
                .is_some_and(|tool| {
                    tool.terminal_leases.iter().any(|lease| {
                        matches!(
                            &lease.state,
                            surface::SurfaceRemoteTerminalLeaseState::Live {
                                terminal_id: lease_terminal_id,
                                owner_fence,
                            } if lease_terminal_id == &terminal_id && owner_fence == &fence
                        )
                    })
                });
            if !has_live_lease {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "ACP terminal observation requires the exact live runtime lease",
                ));
            }
            let operation = Self::surface_operation_record(&snapshot, &fence.operation_id)
                .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "operation missing"))?;
            let surface::OperationOrigin::AcpPrompt { session_id, .. } = &operation.intent.origin
            else {
                return Err(io::Error::new(
                    io::ErrorKind::Unsupported,
                    "ACP terminal observation requires an ACP prompt operation",
                ));
            };
            let origin_attachment = self
                .resident_surface
                .interactions
                .operation_origin_attachments
                .get(&fence.operation_id)
                .ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::NotConnected,
                        "ACP operation origin attachment is unavailable",
                    )
                })?;
            let route = self
                .resident_surface
                .hub
                .select_acp_capability_attachment(kind, origin_attachment)
                .ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::NotConnected,
                        "ACP terminal observation capability route is unavailable",
                    )
                })?;
            let call_id =
                surface::SurfaceCapabilityCallId::try_from_bytes(*uuid::Uuid::now_v7().as_bytes())
                    .expect("generated UUID is v7");
            let call = surface::SurfaceCapabilityCall {
                call_id: call_id.clone(),
                acp_session_id: session_id.clone(),
                fence: fence.clone(),
                capability_revision: route.capability_revision,
                policy_epoch: operation.intent.policy_epoch,
                kind,
                arguments_digest: surface_sha256(terminal_id.as_str().as_bytes()),
                owning_tool_call_id: tool.tool_call_id,
                state: surface::SurfaceCapabilityCallState::Prepared,
            };
            let batch = self.capability_call_batch(call.clone());
            self.commit_surface_generation_batch_with_retry(fence.clone(), &batch)?;
            self.resident_surface.capability.register_call(
                call_id.clone(),
                ResidentSurfaceCapabilityCall::new(
                    route.attachment_id.clone(),
                    route.capability_revision,
                    false,
                    None,
                    Some(ResidentSurfaceCapabilityWaiter::TerminalObservation(
                        reply.clone(),
                    )),
                ),
            );
            let dispatch = surface::AcpTerminalObservationDispatch {
                call_id: call_id.clone(),
                acp_session_id: session_id.clone(),
                capability_revision: route.capability_revision,
                terminal_id,
                kind,
            };
            if let Err(error) = self
                .resident_surface
                .hub
                .dispatch_acp_terminal_observation(&route, dispatch)
            {
                let diagnostic = surface::SafeDiagnosticText::try_new(format!(
                    "ACP terminal observation dispatch failed: {error:?}"
                ))
                .expect("bounded fixed capability diagnostic");
                let mut failed = call;
                failed.state =
                    surface::SurfaceCapabilityCallState::FailedBeforeWrite { error: diagnostic };
                let failed_batch = self.capability_call_batch(failed);
                let waiter_error = io::Error::new(
                    io::ErrorKind::NotConnected,
                    "ACP terminal observation dispatch failed before write",
                );
                if self
                    .commit_surface_generation_batch_with_retry(fence.clone(), &failed_batch)
                    .is_err()
                {
                    self.resident_surface.capability.retain_transition(
                        call_id,
                        fence,
                        failed_batch,
                        Some(
                            ResidentCapabilityController::terminal_observation_waiter_outcome(Err(
                                waiter_error,
                            )),
                        ),
                    );
                    return Ok(());
                }
                self.resident_surface.capability.discard_call(&call_id);
                return Err(waiter_error);
            }
            Ok(())
        })();
        if let Err(error) = result {
            let _ = reply.send(Err(error));
        }
    }

    pub(super) fn claim_surface_acp_terminal_observation_write(
        &mut self,
        client: &surface::RuntimeSurfaceClientHandle,
        call_id: surface::SurfaceCapabilityCallId,
        capability_revision: surface::CapabilityRevision,
    ) -> Result<(), surface::SurfaceClientCommandError> {
        let mut call =
            self.authorize_surface_capability_settlement(client, &call_id, capability_revision)?;
        if !matches!(
            call.kind,
            surface::SurfaceCapabilityCallKind::TerminalOutput
                | surface::SurfaceCapabilityCallKind::TerminalWaitForExit
        ) || call.state != surface::SurfaceCapabilityCallState::Prepared
            || self.resident_surface.capability.has_transition(&call_id)
        {
            return Err(surface::SurfaceClientCommandError::Unauthorized);
        }
        if !self.resident_surface.capability.try_claim_write(&call_id) {
            return Err(surface::SurfaceClientCommandError::Unauthorized);
        }
        call.state = surface::SurfaceCapabilityCallState::WrittenAwaitingResponse;
        let fence = call.fence.clone();
        let batch = self.capability_call_batch(call);
        if self
            .commit_surface_generation_batch_with_retry(fence.clone(), &batch)
            .is_err()
        {
            self.resident_surface
                .capability
                .retain_transition(call_id, fence, batch, None);
            return Err(surface::SurfaceClientCommandError::RuntimeUnavailable);
        }
        Ok(())
    }

    pub(super) fn mark_surface_acp_terminal_observation_written(
        &mut self,
        client: &surface::RuntimeSurfaceClientHandle,
        call_id: surface::SurfaceCapabilityCallId,
        capability_revision: surface::CapabilityRevision,
    ) -> Result<(), surface::SurfaceClientCommandError> {
        let call =
            self.authorize_surface_capability_settlement(client, &call_id, capability_revision)?;
        if !matches!(
            call.kind,
            surface::SurfaceCapabilityCallKind::TerminalOutput
                | surface::SurfaceCapabilityCallKind::TerminalWaitForExit
        ) {
            return Err(surface::SurfaceClientCommandError::Unauthorized);
        }
        if self.resident_surface.capability.has_transition(&call_id) {
            return self
                .retry_surface_capability_transition(&call_id, true)
                .then_some(())
                .ok_or(surface::SurfaceClientCommandError::RuntimeUnavailable);
        }
        if call.state != surface::SurfaceCapabilityCallState::WrittenAwaitingResponse
            || !self
                .resident_surface
                .capability
                .call_write_claimed(&call_id)
        {
            return Err(surface::SurfaceClientCommandError::Unauthorized);
        }
        self.resident_surface.capability.release_write(&call_id);
        Ok(())
    }

    pub(super) fn settle_surface_acp_terminal_observation(
        &mut self,
        client: &surface::RuntimeSurfaceClientHandle,
        call_id: surface::SurfaceCapabilityCallId,
        capability_revision: surface::CapabilityRevision,
        settlement: surface::AcpTerminalObservationSettlement,
    ) -> Result<(), surface::SurfaceClientCommandError> {
        let mut call =
            self.authorize_surface_capability_settlement(client, &call_id, capability_revision)?;
        if !matches!(
            call.kind,
            surface::SurfaceCapabilityCallKind::TerminalOutput
                | surface::SurfaceCapabilityCallKind::TerminalWaitForExit
        ) {
            return Err(surface::SurfaceClientCommandError::Unauthorized);
        }
        if self.resident_surface.capability.has_transition(&call_id) {
            if self
                .resident_surface
                .capability
                .set_deferred_settlement(
                    &call_id,
                    PendingSurfaceCapabilitySettlement::TerminalObservation {
                        client: client.clone(),
                        capability_revision,
                        settlement,
                    },
                )
                .is_err()
            {
                return Err(surface::SurfaceClientCommandError::Unauthorized);
            }
            return self
                .retry_surface_capability_transition(&call_id, false)
                .then_some(())
                .ok_or(surface::SurfaceClientCommandError::RuntimeUnavailable);
        }
        let accepted_state = match &settlement {
            surface::AcpTerminalObservationSettlement::FailedBeforeWrite { .. } => {
                call.state == surface::SurfaceCapabilityCallState::Prepared
            }
            _ => matches!(
                call.state,
                surface::SurfaceCapabilityCallState::Prepared
                    | surface::SurfaceCapabilityCallState::WrittenAwaitingResponse
            ),
        };
        if !accepted_state {
            return Err(surface::SurfaceClientCommandError::Unauthorized);
        }
        let physically_written_transition = (call.state
            == surface::SurfaceCapabilityCallState::Prepared
            && !matches!(
                &settlement,
                surface::AcpTerminalObservationSettlement::FailedBeforeWrite { .. }
            ))
        .then(|| {
            let mut written = call.clone();
            written.state = surface::SurfaceCapabilityCallState::WrittenAwaitingResponse;
            written
        });
        let waiter_result = match settlement {
            surface::AcpTerminalObservationSettlement::Output {
                output,
                truncated,
                exit_status,
            } if call.kind == surface::SurfaceCapabilityCallKind::TerminalOutput => {
                match surface::AcpCapabilityText::try_new(output) {
                    Ok(output) => {
                        let result = surface::CapabilityCallResult::TerminalOutputObserved {
                            output: output.clone(),
                            truncated,
                            exit_status: exit_status.clone(),
                        };
                        match serde_json::to_vec(&result) {
                            Ok(canonical)
                                if canonical.len() as u64
                                    <= surface::ACP_CAPABILITY_RESULT_CANONICAL_BYTE_LIMIT =>
                            {
                                call.state = surface::SurfaceCapabilityCallState::Completed {
                                    response_digest: surface_sha256(&canonical),
                                    result,
                                };
                                Ok(RuntimeAcpTerminalObservation::Output(
                                    RuntimeAcpTerminalOutput {
                                        output: output.as_str().to_string(),
                                        truncated,
                                        exit_status: exit_status.map(runtime_terminal_exit_status),
                                    },
                                ))
                            }
                            _ => {
                                let message =
                                    "ACP terminal output exceeded the durable result limit";
                                call.state =
                                    surface::SurfaceCapabilityCallState::ObservationUnavailable {
                                        error: surface::SafeDiagnosticText::try_new(message)
                                            .expect("fixed capability diagnostic is bounded"),
                                    };
                                Err(io::Error::new(io::ErrorKind::InvalidData, message))
                            }
                        }
                    }
                    Err(_) => {
                        let message = "ACP terminal output was invalid or too large";
                        call.state = surface::SurfaceCapabilityCallState::ObservationUnavailable {
                            error: surface::SafeDiagnosticText::try_new(message)
                                .expect("fixed capability diagnostic is bounded"),
                        };
                        Err(io::Error::new(io::ErrorKind::InvalidData, message))
                    }
                }
            }
            surface::AcpTerminalObservationSettlement::Exit { exit_status }
                if call.kind == surface::SurfaceCapabilityCallKind::TerminalWaitForExit =>
            {
                let result = surface::CapabilityCallResult::TerminalExitObserved {
                    exit_status: exit_status.clone(),
                };
                match serde_json::to_vec(&result) {
                    Ok(canonical)
                        if canonical.len() as u64
                            <= surface::ACP_CAPABILITY_RESULT_CANONICAL_BYTE_LIMIT =>
                    {
                        call.state = surface::SurfaceCapabilityCallState::Completed {
                            response_digest: surface_sha256(&canonical),
                            result,
                        };
                        Ok(RuntimeAcpTerminalObservation::Exit(
                            runtime_terminal_exit_status(exit_status),
                        ))
                    }
                    _ => {
                        let message =
                            "ACP terminal wait response exceeded the durable result limit";
                        call.state = surface::SurfaceCapabilityCallState::ObservationUnavailable {
                            error: surface::SafeDiagnosticText::try_new(message)
                                .expect("fixed capability diagnostic is bounded"),
                        };
                        Err(io::Error::new(io::ErrorKind::InvalidData, message))
                    }
                }
            }
            surface::AcpTerminalObservationSettlement::RemoteError { code, message } => {
                let code = surface::AcpCapabilityIdentifier::try_new(code).unwrap_or_else(|_| {
                    surface::AcpCapabilityIdentifier::try_new("unknown")
                        .expect("fixed capability error code is bounded")
                });
                let message = surface::SafeDiagnosticText::try_new(message).unwrap_or_else(|_| {
                    surface::SafeDiagnosticText::try_new(
                        "ACP terminal observation returned an invalid remote diagnostic",
                    )
                    .expect("fixed capability diagnostic is bounded")
                });
                let waiter_error = format!("ACP terminal observation failed: {}", message.as_str());
                let result = surface::CapabilityCallResult::RemoteError {
                    code,
                    message: message.clone(),
                };
                let canonical = serde_json::to_vec(&result)
                    .expect("bounded capability error result is serializable");
                call.state = surface::SurfaceCapabilityCallState::Completed {
                    response_digest: surface_sha256(&canonical),
                    result,
                };
                Err(io::Error::other(waiter_error))
            }
            surface::AcpTerminalObservationSettlement::FailedBeforeWrite { message } => {
                let diagnostic =
                    surface::SafeDiagnosticText::try_new(message).unwrap_or_else(|_| {
                        surface::SafeDiagnosticText::try_new(
                            "ACP terminal observation failed before write",
                        )
                        .expect("fixed capability diagnostic is bounded")
                    });
                let waiter_error = diagnostic.as_str().to_string();
                call.state =
                    surface::SurfaceCapabilityCallState::FailedBeforeWrite { error: diagnostic };
                Err(io::Error::new(io::ErrorKind::NotConnected, waiter_error))
            }
            surface::AcpTerminalObservationSettlement::ObservationUnavailable { message } => {
                let diagnostic =
                    surface::SafeDiagnosticText::try_new(message).unwrap_or_else(|_| {
                        surface::SafeDiagnosticText::try_new(
                            "ACP terminal observation response was unavailable",
                        )
                        .expect("fixed capability diagnostic is bounded")
                    });
                let waiter_error = diagnostic.as_str().to_string();
                call.state = surface::SurfaceCapabilityCallState::ObservationUnavailable {
                    error: diagnostic,
                };
                Err(io::Error::new(io::ErrorKind::NotConnected, waiter_error))
            }
            _ => return Err(surface::SurfaceClientCommandError::Unauthorized),
        };
        let fence = call.fence.clone();
        let mut transitions = physically_written_transition
            .into_iter()
            .collect::<Vec<_>>();
        transitions.push(call);
        let batch = self.capability_call_transition_batch(transitions);
        if self
            .commit_surface_generation_batch_with_retry(fence.clone(), &batch)
            .is_err()
        {
            self.resident_surface.capability.retain_transition(
                call_id,
                fence,
                batch,
                Some(
                    ResidentCapabilityController::terminal_observation_waiter_outcome(
                        waiter_result,
                    ),
                ),
            );
            return Err(surface::SurfaceClientCommandError::RuntimeUnavailable);
        }
        apply_optional_runtime_actor_reply_effect(
            self.resident_surface.capability.apply_committed_transition(
                &call_id,
                Some(
                    ResidentCapabilityController::terminal_observation_waiter_outcome(
                        waiter_result,
                    ),
                ),
                false,
            ),
        );
        Ok(())
    }

    pub(super) fn request_surface_acp_terminal_cleanup(
        &mut self,
        active: &mut ActiveOperation,
        fence: surface::SurfaceOperationFence,
        request: orca_core::tool_types::ToolRequest,
        terminal_id: String,
        reply: SyncSender<io::Result<()>>,
    ) {
        let result = (|| -> io::Result<()> {
            if active.surface_operation.as_ref() != Some(&fence)
                || Self::surface_interaction_admission_closed(active)
            {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "runtime terminal cleanup generation fence is stale",
                ));
            }
            let terminal_id =
                surface::SurfaceRemoteTerminalId::try_new(terminal_id).map_err(|_| {
                    io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "runtime terminal cleanup identity is invalid",
                    )
                })?;
            let snapshot = self.resident_surface.coordinator.state().snapshot().clone();
            let tool =
                self.surface_tool_for_runtime_request(&snapshot, &fence, &request, &active.config)?;
            let operation = Self::surface_operation_record(&snapshot, &fence.operation_id)
                .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "operation missing"))?;
            let surface::OperationOrigin::AcpPrompt { session_id, .. } = &operation.intent.origin
            else {
                return Err(io::Error::new(
                    io::ErrorKind::Unsupported,
                    "ACP terminal cleanup requires an ACP prompt operation",
                ));
            };
            let lease = snapshot
                .tools
                .iter()
                .find(|candidate| candidate.request.tool_call_id == tool.tool_call_id)
                .and_then(|candidate| {
                    candidate.terminal_leases.iter().find(|lease| {
                        matches!(
                            &lease.state,
                            surface::SurfaceRemoteTerminalLeaseState::Live {
                                terminal_id: live_terminal_id,
                                owner_fence,
                            } if live_terminal_id == &terminal_id && owner_fence == &fence
                        )
                    })
                })
                .cloned()
                .ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::NotFound,
                        "runtime-owned live terminal lease is unavailable",
                    )
                })?;
            let origin_attachment = self
                .resident_surface
                .interactions
                .operation_origin_attachments
                .get(&fence.operation_id)
                .ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::NotConnected,
                        "ACP operation origin attachment is unavailable",
                    )
                })?;
            let route = self
                .resident_surface
                .hub
                .select_acp_capability_attachment(
                    surface::SurfaceCapabilityCallKind::TerminalKill,
                    origin_attachment,
                )
                .ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::NotConnected,
                        "ACP terminal cleanup route is unavailable",
                    )
                })?;
            let call_id =
                surface::SurfaceCapabilityCallId::try_from_bytes(*uuid::Uuid::now_v7().as_bytes())
                    .expect("generated UUID is v7");
            let call = surface::SurfaceCapabilityCall {
                call_id: call_id.clone(),
                acp_session_id: session_id.clone(),
                fence: fence.clone(),
                capability_revision: route.capability_revision,
                policy_epoch: operation.intent.policy_epoch,
                kind: surface::SurfaceCapabilityCallKind::TerminalKill,
                arguments_digest: surface_sha256(terminal_id.as_str().as_bytes()),
                owning_tool_call_id: tool.tool_call_id,
                state: surface::SurfaceCapabilityCallState::Prepared,
            };
            let mut kill_pending_lease = lease;
            kill_pending_lease.state = surface::SurfaceRemoteTerminalLeaseState::KillPending {
                terminal_id: terminal_id.clone(),
                owner_fence: fence.clone(),
            };
            let cleanup_lease_id = kill_pending_lease.lease_id.clone();
            let batch = self.terminal_cleanup_started_batch(call.clone(), kill_pending_lease);
            self.resident_surface.capability.register_call(
                call_id.clone(),
                ResidentSurfaceCapabilityCall::new(
                    route.attachment_id.clone(),
                    route.capability_revision,
                    true,
                    Some(ResidentTerminalCleanupLease {
                        lease_id: cleanup_lease_id,
                        terminal_id: terminal_id.clone(),
                    }),
                    Some(ResidentSurfaceCapabilityWaiter::TerminalCleanup(
                        reply.clone(),
                    )),
                ),
            );
            let dispatch = surface::AcpTerminalCleanupDispatch {
                call_id: call_id.clone(),
                acp_session_id: session_id.clone(),
                capability_revision: route.capability_revision,
                terminal_id,
                kind: surface::SurfaceCapabilityCallKind::TerminalKill,
            };
            if self
                .commit_surface_generation_batch_with_retry(fence.clone(), &batch)
                .is_err()
            {
                self.resident_surface.capability.retain_transition(
                    call_id.clone(),
                    fence,
                    batch,
                    None,
                );
                assert!(
                    self.resident_surface
                        .capability
                        .set_deferred_settlement(
                            &call_id,
                            PendingSurfaceCapabilitySettlement::DispatchTerminalCleanup {
                                route,
                                dispatch,
                            },
                        )
                        .is_ok(),
                    "retained terminal cleanup admission"
                );
                return Ok(());
            }
            #[cfg(test)]
            crate::acp_stall_trace::record("actor_dispatch", &format!("{:?}", call_id));
            if let Err(error) = self
                .resident_surface
                .hub
                .dispatch_acp_terminal_cleanup(&route, dispatch)
            {
                self.settle_surface_terminal_cleanup_ambiguous(
                    &call_id,
                    format!("ACP terminal kill dispatch failed after durable admission: {error:?}"),
                )
                .map_err(|error| {
                    io::Error::other(format!(
                        "failed to persist terminal cleanup ambiguity: {error:?}"
                    ))
                })?;
            }
            Ok(())
        })();
        if let Err(error) = result {
            let _ = reply.send(Err(error));
        }
    }

    pub(super) fn mark_surface_acp_terminal_cleanup_written(
        &mut self,
        client: &surface::RuntimeSurfaceClientHandle,
        call_id: surface::SurfaceCapabilityCallId,
        capability_revision: surface::CapabilityRevision,
    ) -> Result<(), surface::SurfaceClientCommandError> {
        let mut call =
            self.authorize_surface_capability_settlement(client, &call_id, capability_revision)?;
        if !matches!(
            call.kind,
            surface::SurfaceCapabilityCallKind::TerminalKill
                | surface::SurfaceCapabilityCallKind::TerminalRelease
        ) {
            return Err(surface::SurfaceClientCommandError::Unauthorized);
        }
        if self.resident_surface.capability.has_transition(&call_id) {
            return self
                .retry_surface_capability_transition(&call_id, true)
                .then_some(())
                .ok_or(surface::SurfaceClientCommandError::RuntimeUnavailable);
        }
        if call.state != surface::SurfaceCapabilityCallState::DeliveryPossible
            || !self
                .resident_surface
                .capability
                .call_write_claimed(&call_id)
        {
            return Err(surface::SurfaceClientCommandError::Unauthorized);
        }
        call.state = surface::SurfaceCapabilityCallState::WrittenAwaitingResponse;
        let fence = call.fence.clone();
        let batch = self.capability_call_batch(call);
        if self
            .commit_surface_generation_batch_with_retry(fence.clone(), &batch)
            .is_err()
        {
            self.resident_surface
                .capability
                .retain_transition(call_id, fence, batch, None);
            return Err(surface::SurfaceClientCommandError::RuntimeUnavailable);
        }
        self.resident_surface.capability.release_write(&call_id);
        Ok(())
    }

    pub(super) fn settle_surface_acp_terminal_cleanup(
        &mut self,
        client: &surface::RuntimeSurfaceClientHandle,
        call_id: surface::SurfaceCapabilityCallId,
        capability_revision: surface::CapabilityRevision,
        settlement: surface::AcpTerminalCleanupSettlement,
    ) -> Result<(), surface::SurfaceClientCommandError> {
        #[cfg(test)]
        crate::acp_stall_trace::record("actor_settle_start", &format!("{:?}", call_id));
        let call =
            self.authorize_surface_capability_settlement(client, &call_id, capability_revision)?;
        if !matches!(
            call.kind,
            surface::SurfaceCapabilityCallKind::TerminalKill
                | surface::SurfaceCapabilityCallKind::TerminalRelease
        ) {
            return Err(surface::SurfaceClientCommandError::Unauthorized);
        }
        if self.resident_surface.capability.has_transition(&call_id) {
            if self
                .resident_surface
                .capability
                .set_deferred_settlement(
                    &call_id,
                    PendingSurfaceCapabilitySettlement::TerminalCleanup {
                        client: client.clone(),
                        capability_revision,
                        settlement,
                    },
                )
                .is_err()
            {
                return Err(surface::SurfaceClientCommandError::Unauthorized);
            }
            return self
                .retry_surface_capability_transition(&call_id, false)
                .then_some(())
                .ok_or(surface::SurfaceClientCommandError::RuntimeUnavailable);
        }
        #[cfg(test)]
        let settle_detail = format!("{:?}", call_id);
        let result = match settlement {
            surface::AcpTerminalCleanupSettlement::Completed
                if call.state == surface::SurfaceCapabilityCallState::WrittenAwaitingResponse =>
            {
                self.complete_surface_terminal_cleanup(call_id, call)
            }
            surface::AcpTerminalCleanupSettlement::RemoteError { code, message }
                if call.state == surface::SurfaceCapabilityCallState::WrittenAwaitingResponse =>
            {
                self.settle_surface_terminal_cleanup_ambiguous(
                    &call_id,
                    format!("ACP terminal cleanup failed remotely ({code}): {message}"),
                )
            }
            surface::AcpTerminalCleanupSettlement::ExternalEffectAmbiguous { message }
                if matches!(
                    call.state,
                    surface::SurfaceCapabilityCallState::DeliveryPossible
                        | surface::SurfaceCapabilityCallState::WrittenAwaitingResponse
                ) =>
            {
                self.settle_surface_terminal_cleanup_ambiguous(&call_id, message)
            }
            _ => Err(surface::SurfaceClientCommandError::Unauthorized),
        };
        #[cfg(test)]
        crate::acp_stall_trace::record("actor_settle_finish", &settle_detail);
        result
    }

    pub(super) fn complete_surface_terminal_cleanup(
        &mut self,
        call_id: surface::SurfaceCapabilityCallId,
        mut call: surface::SurfaceCapabilityCall,
    ) -> Result<(), surface::SurfaceClientCommandError> {
        let cleanup_lease = self
            .resident_surface
            .capability
            .terminal_cleanup_lease(&call_id)
            .ok_or(surface::SurfaceClientCommandError::Unauthorized)?;
        let snapshot = self.resident_surface.coordinator.state().snapshot().clone();
        let lease = snapshot
            .tools
            .iter()
            .find(|tool| tool.request.tool_call_id == call.owning_tool_call_id)
            .and_then(|tool| {
                tool.terminal_leases.iter().find(|lease| {
                    lease.lease_id == cleanup_lease.lease_id
                        && matches!(
                                (&call.kind, &lease.state),
                            (
                                surface::SurfaceCapabilityCallKind::TerminalKill,
                                surface::SurfaceRemoteTerminalLeaseState::KillPending {
                                    terminal_id,
                                    owner_fence,
                                }
                            ) | (
                                surface::SurfaceCapabilityCallKind::TerminalRelease,
                                surface::SurfaceRemoteTerminalLeaseState::ReleasePending {
                                    terminal_id,
                                    owner_fence,
                                }
                            ) if owner_fence == &call.fence
                                && terminal_id == &cleanup_lease.terminal_id
                        )
                })
            })
            .cloned()
            .ok_or(surface::SurfaceClientCommandError::Unauthorized)?;
        let terminal_id = match &lease.state {
            surface::SurfaceRemoteTerminalLeaseState::KillPending { terminal_id, .. }
            | surface::SurfaceRemoteTerminalLeaseState::ReleasePending { terminal_id, .. } => {
                terminal_id.clone()
            }
            _ => return Err(surface::SurfaceClientCommandError::Unauthorized),
        };
        let result = match call.kind {
            surface::SurfaceCapabilityCallKind::TerminalKill => {
                surface::CapabilityCallResult::TerminalKillAcknowledged
            }
            surface::SurfaceCapabilityCallKind::TerminalRelease => {
                surface::CapabilityCallResult::TerminalReleaseAcknowledged
            }
            _ => return Err(surface::SurfaceClientCommandError::Unauthorized),
        };
        let canonical =
            serde_json::to_vec(&result).expect("terminal cleanup result is serializable");
        call.state = surface::SurfaceCapabilityCallState::Completed {
            response_digest: surface_sha256(&canonical),
            result,
        };
        let mut next_lease = lease.clone();
        next_lease.state = match call.kind {
            surface::SurfaceCapabilityCallKind::TerminalKill => {
                surface::SurfaceRemoteTerminalLeaseState::ReleasePending {
                    terminal_id: terminal_id.clone(),
                    owner_fence: call.fence.clone(),
                }
            }
            surface::SurfaceCapabilityCallKind::TerminalRelease => {
                surface::SurfaceRemoteTerminalLeaseState::Released
            }
            _ => unreachable!("guarded terminal cleanup kind"),
        };
        let fence = call.fence.clone();
        let kind = call.kind;
        let batch = self.terminal_cleanup_completed_batch(call.clone(), next_lease);
        if self
            .commit_surface_generation_batch_with_retry(fence.clone(), &batch)
            .is_err()
        {
            let waiter_outcome = (kind == surface::SurfaceCapabilityCallKind::TerminalRelease)
                .then_some(PendingSurfaceCapabilityWaiterOutcome::TerminalCleanupCompleted);
            self.resident_surface.capability.retain_transition(
                call_id.clone(),
                fence,
                batch,
                waiter_outcome,
            );
            if kind == surface::SurfaceCapabilityCallKind::TerminalKill {
                assert!(
                    self.resident_surface
                        .capability
                        .set_deferred_settlement(
                            &call_id,
                            PendingSurfaceCapabilitySettlement::BeginTerminalRelease {
                                kill_call: call,
                                lease_id: lease.lease_id,
                                terminal_id,
                            },
                        )
                        .is_ok(),
                    "retained terminal kill settlement"
                );
            }
            return Err(surface::SurfaceClientCommandError::RuntimeUnavailable);
        }
        if kind == surface::SurfaceCapabilityCallKind::TerminalRelease {
            apply_optional_runtime_actor_reply_effect(
                self.resident_surface.capability.apply_committed_transition(
                    &call_id,
                    Some(PendingSurfaceCapabilityWaiterOutcome::TerminalCleanupCompleted),
                    false,
                ),
            );
            return Ok(());
        }
        let (resident, waiter) = self
            .resident_surface
            .capability
            .take_call_with_waiter(&call_id)
            .ok_or(surface::SurfaceClientCommandError::Unauthorized)?;
        self.begin_surface_terminal_release(call, lease.lease_id, terminal_id, resident, waiter)
    }

    pub(super) fn begin_surface_terminal_release(
        &mut self,
        kill_call: surface::SurfaceCapabilityCall,
        lease_id: surface::UuidV7,
        terminal_id: surface::SurfaceRemoteTerminalId,
        resident: ResidentSurfaceCapabilityCall,
        waiter: ResidentSurfaceCapabilityWaiter,
    ) -> Result<(), surface::SurfaceClientCommandError> {
        let call_id =
            surface::SurfaceCapabilityCallId::try_from_bytes(*uuid::Uuid::now_v7().as_bytes())
                .expect("generated UUID is v7");
        let capability_revision = resident.capability_revision();
        let release_call = surface::SurfaceCapabilityCall {
            call_id: call_id.clone(),
            acp_session_id: kill_call.acp_session_id.clone(),
            fence: kill_call.fence.clone(),
            capability_revision,
            policy_epoch: kill_call.policy_epoch,
            kind: surface::SurfaceCapabilityCallKind::TerminalRelease,
            arguments_digest: surface_sha256(terminal_id.as_str().as_bytes()),
            owning_tool_call_id: kill_call.owning_tool_call_id,
            state: surface::SurfaceCapabilityCallState::Prepared,
        };
        let batch = self.terminal_release_started_batch(release_call.clone());
        let attachment_id = resident.attachment_id().clone();
        let route = surface::AcpCapabilityAttachmentRoute {
            attachment_id: attachment_id.clone(),
            capability_revision,
        };
        self.resident_surface.capability.register_call(
            call_id.clone(),
            ResidentSurfaceCapabilityCall::new(
                attachment_id,
                capability_revision,
                true,
                Some(ResidentTerminalCleanupLease {
                    lease_id,
                    terminal_id: terminal_id.clone(),
                }),
                Some(waiter),
            ),
        );
        let dispatch = surface::AcpTerminalCleanupDispatch {
            call_id: call_id.clone(),
            acp_session_id: release_call.acp_session_id,
            capability_revision,
            terminal_id,
            kind: surface::SurfaceCapabilityCallKind::TerminalRelease,
        };
        if self
            .commit_surface_generation_batch_with_retry(release_call.fence.clone(), &batch)
            .is_err()
        {
            self.resident_surface.capability.retain_transition(
                call_id.clone(),
                release_call.fence,
                batch,
                None,
            );
            assert!(
                self.resident_surface
                    .capability
                    .set_deferred_settlement(
                        &call_id,
                        PendingSurfaceCapabilitySettlement::DispatchTerminalCleanup {
                            route,
                            dispatch
                        },
                    )
                    .is_ok(),
                "retained terminal release admission"
            );
            return Ok(());
        }
        #[cfg(test)]
        crate::acp_stall_trace::record("actor_dispatch", &format!("{:?}", call_id));
        if let Err(error) = self
            .resident_surface
            .hub
            .dispatch_acp_terminal_cleanup(&route, dispatch)
        {
            self.settle_surface_terminal_cleanup_ambiguous(
                &call_id,
                format!("ACP terminal release dispatch failed after durable admission: {error:?}"),
            )?;
        }
        Ok(())
    }

    pub(super) fn settle_surface_terminal_cleanup_ambiguous(
        &mut self,
        call_id: &surface::SurfaceCapabilityCallId,
        message: String,
    ) -> Result<(), surface::SurfaceClientCommandError> {
        let mut call = ResidentCapabilityController::surface_call(
            self.resident_surface.coordinator.state().snapshot(),
            call_id,
        )
        .ok_or(surface::SurfaceClientCommandError::Unauthorized)?;
        if !matches!(
            call.state,
            surface::SurfaceCapabilityCallState::DeliveryPossible
                | surface::SurfaceCapabilityCallState::WrittenAwaitingResponse
        ) || !matches!(
            call.kind,
            surface::SurfaceCapabilityCallKind::TerminalKill
                | surface::SurfaceCapabilityCallKind::TerminalRelease
        ) {
            return Err(surface::SurfaceClientCommandError::Unauthorized);
        }
        let cleanup_lease = self
            .resident_surface
            .capability
            .terminal_cleanup_lease(call_id)
            .ok_or(surface::SurfaceClientCommandError::Unauthorized)?;
        let snapshot = self.resident_surface.coordinator.state().snapshot().clone();
        let lease = snapshot
            .tools
            .iter()
            .find(|tool| tool.request.tool_call_id == call.owning_tool_call_id)
            .and_then(|tool| {
                tool.terminal_leases.iter().find(|lease| {
                    lease.lease_id == cleanup_lease.lease_id
                        && matches!(
                            &lease.state,
                            surface::SurfaceRemoteTerminalLeaseState::KillPending {
                                terminal_id,
                                owner_fence,
                            } | surface::SurfaceRemoteTerminalLeaseState::ReleasePending {
                                terminal_id,
                                owner_fence,
                            } if owner_fence == &call.fence
                                && terminal_id == &cleanup_lease.terminal_id
                        )
                })
            })
            .cloned()
            .ok_or(surface::SurfaceClientCommandError::Unauthorized)?;
        let terminal_id = match lease.state {
            surface::SurfaceRemoteTerminalLeaseState::KillPending { terminal_id, .. }
            | surface::SurfaceRemoteTerminalLeaseState::ReleasePending { terminal_id, .. } => {
                terminal_id
            }
            _ => return Err(surface::SurfaceClientCommandError::Unauthorized),
        };
        let effect_kind = match call.kind {
            surface::SurfaceCapabilityCallKind::TerminalKill => {
                surface::ExternalEffectKind::TerminalKill
            }
            surface::SurfaceCapabilityCallKind::TerminalRelease => {
                surface::ExternalEffectKind::TerminalRelease
            }
            _ => return Err(surface::SurfaceClientCommandError::Unauthorized),
        };
        let diagnostic = surface::SafeDiagnosticText::try_new(message).unwrap_or_else(|_| {
            surface::SafeDiagnosticText::try_new("ACP terminal cleanup effect is ambiguous")
                .expect("fixed terminal cleanup diagnostic is bounded")
        });
        let waiter_error = diagnostic.as_str().to_string();
        call.state = surface::SurfaceCapabilityCallState::ExternalEffectAmbiguous {
            effect_kind,
            error: diagnostic,
        };
        let fence = call.fence.clone();
        let batch =
            self.ambiguous_terminal_cleanup_capability_batch(call, lease.lease_id, terminal_id)?;
        if self
            .commit_surface_generation_batch_with_retry(fence.clone(), &batch)
            .is_err()
        {
            self.resident_surface.capability.retain_transition(
                call_id.clone(),
                fence,
                batch,
                Some(PendingSurfaceCapabilityWaiterOutcome::Failed {
                    kind: io::ErrorKind::Other,
                    message: waiter_error,
                }),
            );
            return Err(surface::SurfaceClientCommandError::RuntimeUnavailable);
        }
        apply_optional_runtime_actor_reply_effect(
            self.resident_surface.capability.apply_committed_transition(
                call_id,
                Some(PendingSurfaceCapabilityWaiterOutcome::Failed {
                    kind: io::ErrorKind::Other,
                    message: waiter_error,
                }),
                false,
            ),
        );
        Ok(())
    }
}

/// The surface form of the diff an edit or write produced, placed at the file
/// it changed: the tool's target (the path argument), resolved against the
/// thread's working directory.
fn surface_file_change(
    preview: &orca_core::tool_types::FileChangePreview,
    target: Option<&str>,
    cwd: &surface::CanonicalPath,
) -> Option<surface::SurfaceFileChange> {
    use orca_core::tool_types::FileChangePreview;
    let named = match preview {
        FileChangePreview::Patch { text } => {
            return Some(surface::SurfaceFileChange::Patch {
                digest: surface::Sha256Digest::digest(text),
                text: surface::DisplayText::new(text.clone()),
            });
        }
        FileChangePreview::UnifiedDiff { .. } => target?,
        FileChangePreview::Omitted { path, .. } => target.unwrap_or(path),
    };
    let mut resolved = std::path::PathBuf::new();
    for component in cwd.as_path().join(named).components() {
        match component {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                resolved.pop();
            }
            other => resolved.push(other.as_os_str()),
        }
    }
    let path = surface::CanonicalPath::try_new(resolved).ok()?;
    Some(match preview {
        FileChangePreview::Patch { .. } => unreachable!("patch preview is handled above"),
        FileChangePreview::UnifiedDiff { text, .. } => surface::SurfaceFileChange::UnifiedDiff {
            path,
            digest: surface::Sha256Digest::digest(text),
            text: surface::DisplayText::new(text.clone()),
        },
        FileChangePreview::Omitted {
            max_input_bytes, ..
        } => surface::SurfaceFileChange::PreviewOmitted {
            path,
            input_bytes: surface::ByteCount::new(0),
            maximum_bytes: surface::ByteCount::new(
                u64::try_from(*max_input_bytes).unwrap_or(u64::MAX),
            ),
        },
    })
}

/// The part of `streamed`, all a tool wrote while it ran, that `recorded`
/// does not hold yet, as it is to be recorded. `None` when there is none, or
/// when `recorded` is not the start of it.
pub(super) fn unrecorded_tool_output(
    recorded: &str,
    streamed: &str,
) -> Option<surface::DisplayText> {
    let streamed = surface_persisted_display_text(streamed);
    let rest = streamed.as_str().strip_prefix(recorded)?;
    (!rest.is_empty()).then(|| surface::DisplayText::new(rest.to_string()))
}

/// The error a kept child's row keeps when a person stopped it. Its record
/// has no error for the stop, so neither has the row for the cancel the
/// child's end reports; anything else it reports, a registry settlement
/// that failed say, is still an error and stays.
fn error_after_a_persons_stop(error: Option<surface::DisplayText>) -> Option<surface::DisplayText> {
    error.filter(|error| error.as_str() != crate::agent_controller::AGENT_CANCELLED)
}

/// Whether the running turn's own generation takes `event` while its surface
/// shows that generation in `phase`. Once the generation is shown stopped, a
/// child's end is taken there only from a host that keeps its children in
/// its process; anything else is left to the surface permit, as before.
fn own_generation_takes(
    phase: Option<surface::GenerationPhase>,
    event: &SubagentActivityEvent,
    keeps_children: bool,
) -> bool {
    phase != Some(surface::GenerationPhase::Stopped)
        || !matches!(&event.payload, SubagentActivityPayload::Completed { .. })
        || !matches!(&event.owner, SubagentActivityOwner::Generation { .. })
        || keeps_children
}

#[cfg(test)]
mod own_generation_tests {
    use super::own_generation_takes;
    use crate::agent_continuation::AgentAttemptId;
    use crate::child_agent_types::{
        SubagentActivityEvent, SubagentActivityOwner, SubagentActivityPayload,
    };
    use crate::runtime_surface as surface;

    fn report(
        owner: SubagentActivityOwner,
        payload: SubagentActivityPayload,
    ) -> SubagentActivityEvent {
        SubagentActivityEvent::new(
            surface::SurfaceTaskId::try_new("own-task").unwrap(),
            surface::SurfaceSubagentId::try_new("own-agent").unwrap(),
            AgentAttemptId::new(),
            orca_core::thread_identity::TurnId::new(),
            2,
            owner,
            payload,
        )
    }

    fn generation() -> SubagentActivityOwner {
        SubagentActivityOwner::Generation {
            operation_id: surface::SurfaceOperationId::try_from_bytes(
                *uuid::Uuid::now_v7().as_bytes(),
            )
            .unwrap(),
        }
    }

    fn detached() -> SubagentActivityOwner {
        SubagentActivityOwner::DetachedTask {
            task_id: surface::SurfaceTaskId::try_new("own-task").unwrap(),
            task_revision: surface::TaskRevision::try_new(1).unwrap(),
            authority_digest: surface::Sha256Digest::digest("own-authority"),
        }
    }

    fn end() -> SubagentActivityPayload {
        SubagentActivityPayload::Completed {
            status: surface::SurfaceSubagentTerminalStatus::Cancelled,
            output: None,
            error: None,
            usage: None,
        }
    }

    fn progress() -> SubagentActivityPayload {
        SubagentActivityPayload::PhaseChanged {
            phase: surface::SurfaceSubagentPhase::Thinking,
            turn: None,
        }
    }

    #[test]
    fn a_stopped_own_generation_takes_an_end_only_from_a_keeping_host() {
        let stopped = Some(surface::GenerationPhase::Stopped);
        let an_end = report(generation(), end());
        assert!(own_generation_takes(stopped, &an_end, true));
        assert!(!own_generation_takes(stopped, &an_end, false));

        // A live generation takes it from any host, as before.
        for phase in [
            surface::GenerationPhase::Started,
            surface::GenerationPhase::Transferred,
        ] {
            assert!(own_generation_takes(Some(phase), &an_end, false));
        }
        // Anything but a generation-owned end is left to the permit.
        let a_progress = report(generation(), progress());
        let a_detached_end = report(detached(), end());
        assert!(own_generation_takes(stopped, &a_progress, false));
        assert!(own_generation_takes(stopped, &a_detached_end, false));
    }
}

#[cfg(test)]
mod persons_stop_tests {
    use super::error_after_a_persons_stop;
    use crate::runtime_surface as surface;

    fn kept(error: Option<&str>) -> Option<String> {
        error_after_a_persons_stop(error.map(|error| surface::DisplayText::new(error.to_string())))
            .map(|error| error.as_str().to_string())
    }

    #[test]
    fn a_persons_stop_drops_only_the_cancel_its_end_reports() {
        assert_eq!(kept(Some("agent cancelled")), None);
        assert_eq!(kept(None), None);
        assert_eq!(
            kept(Some(
                "agent cancelled; task registry settlement failed: record is gone"
            ))
            .as_deref(),
            Some("agent cancelled; task registry settlement failed: record is gone")
        );
        assert_eq!(
            kept(Some("task registry settlement failed: record is gone")).as_deref(),
            Some("task registry settlement failed: record is gone")
        );
    }
}

#[cfg(test)]
mod tool_output_tests {
    use super::unrecorded_tool_output;

    fn rest(recorded: &str, streamed: &str) -> Option<String> {
        unrecorded_tool_output(recorded, streamed).map(|text| text.as_str().to_string())
    }

    #[test]
    fn a_result_records_what_was_not_recorded_while_the_tool_ran() {
        // Nothing recorded yet: all of it.
        assert_eq!(
            rest("", "  1   grep\n1 tool call · 3ms\n").as_deref(),
            Some("  1   grep\n1 tool call · 3ms\n")
        );
        // The calls were recorded as they ended: the last line is left.
        assert_eq!(
            rest("  1   grep\n", "  1   grep\n1 tool call · 3ms\n").as_deref(),
            Some("1 tool call · 3ms\n")
        );
        // All of it is there, or the tool wrote nothing.
        assert_eq!(rest("  1   grep\n", "  1   grep\n"), None);
        assert_eq!(rest("", ""), None);
        // What the view holds is not the start of it: nothing can follow it.
        assert_eq!(
            rest("something else\n", "  1   grep\n1 tool call · 3ms\n"),
            None
        );
    }
}

#[cfg(test)]
mod file_change_tests {
    use super::{ThreadActor, surface_file_change};
    use crate::runtime_surface as surface;
    use orca_core::tool_types::FileChangePreview;

    fn workspace() -> surface::CanonicalPath {
        surface::CanonicalPath::try_new(std::env::temp_dir().join("orca-file-change-ws"))
            .expect("canonical workspace")
    }

    const EDIT_ARGUMENTS: &str = r#"{"path":"notes.txt","old_text":"old","new_text":"new"}"#;

    fn committed_edit(action: surface::SurfaceToolAction) -> surface::SurfaceToolView {
        surface::SurfaceToolView {
            request: surface::SurfaceToolRequest {
                tool_call_id: surface::SurfaceToolCallId::try_new("edit-1").unwrap(),
                source_response_id: None,
                turn_id: surface::SurfaceTurnId::new(),
                name: surface::NonEmptyText::try_new("edit").unwrap(),
                action,
                target: Some(surface::DisplayText::new("notes.txt")),
                raw_arguments: surface::DisplayText::new(EDIT_ARGUMENTS),
                arguments_digest: surface::Sha256Digest::digest(EDIT_ARGUMENTS),
            },
            state: surface::SurfaceToolViewState::Running,
            invocation_started: None,
            arguments_bytes: surface::ByteCount::new(EDIT_ARGUMENTS.len() as u64),
            output_bytes: surface::ByteCount::new(0),
            streamed_output: surface::DisplayText::new(""),
            streamed_output_truncated: false,
            result: None,
            capability_calls: Vec::new(),
            terminal_leases: Vec::new(),
        }
    }

    #[test]
    fn a_diff_rides_only_on_a_tool_recorded_as_a_write() {
        // The reducer refuses a file change on any other action, and a
        // refused batch failed the turn after the edit had landed. Sessions
        // from older builds recorded every DeepSeek call as a read.
        let request = orca_core::tool_types::ToolRequest {
            id: "edit-1".to_string(),
            name: orca_core::tool_types::ToolName::Edit,
            action: orca_core::approval_types::ActionKind::Write,
            target: Some("notes.txt".to_string()),
            raw_arguments: Some(EDIT_ARGUMENTS.to_string()),
        };
        let result = orca_core::tool_types::ToolResult::completed(
            &request,
            "edited notes.txt".to_string(),
            false,
        )
        .with_file_change_preview(FileChangePreview::UnifiedDiff {
            text: "--- a/notes.txt\n+++ b/notes.txt\n@@ -1 +1 @@\n-old\n+new\n".to_string(),
            truncated: false,
        });
        let cwd = workspace();

        let (recorded_as_read, _) = ThreadActor::surface_completed_tool_result(
            &committed_edit(surface::SurfaceToolAction::Read),
            &result,
            &cwd,
        )
        .expect("a legacy edit still completes");
        let (recorded_as_write, _) = ThreadActor::surface_completed_tool_result(
            &committed_edit(surface::SurfaceToolAction::Write),
            &result,
            &cwd,
        )
        .expect("an edit completes");

        assert_eq!(recorded_as_read.file_change, None);
        assert!(recorded_as_write.file_change.is_some());
    }

    #[test]
    fn an_edit_diff_reaches_the_surface_at_the_file_it_changed() {
        let cwd = workspace();
        let preview = FileChangePreview::UnifiedDiff {
            text: "--- a/billing/pages.py\n+++ b/billing/pages.py\n@@ -1 +1 @@\n-a\n+b\n"
                .to_string(),
            truncated: false,
        };

        let change = surface_file_change(&preview, Some("billing/pages.py"), &cwd)
            .expect("a completed edit carries its diff");

        let surface::SurfaceFileChange::UnifiedDiff { path, text, digest } = change else {
            panic!("expected a unified diff");
        };
        assert_eq!(path.as_path(), cwd.as_path().join("billing/pages.py"));
        assert!(text.as_str().contains("+b"));
        assert_eq!(digest, surface::Sha256Digest::digest(text.as_str()));
    }

    #[test]
    fn an_omitted_preview_still_names_the_file() {
        let cwd = workspace();
        let preview = FileChangePreview::Omitted {
            path: "./data/../big.bin".to_string(),
            max_input_bytes: 1024,
        };

        let change = surface_file_change(&preview, Some("big.bin"), &cwd)
            .expect("an omitted preview is still a file change");

        let surface::SurfaceFileChange::PreviewOmitted {
            path,
            maximum_bytes,
            ..
        } = change
        else {
            panic!("expected an omitted preview");
        };
        assert_eq!(path.as_path(), cwd.as_path().join("big.bin"));
        assert_eq!(maximum_bytes.get(), 1024);
    }
}

#[cfg(test)]
mod subagent_activity_tests {
    use super::{registry_outcome_settles, subagent_activity_projection};
    use orca_core::task_types::TaskStatus;

    #[test]
    fn a_child_stopped_while_it_waited_on_an_approval_settles() {
        // A detached child parked on a permission and then stopped stayed
        // "running" on the surface forever: only Running and Stopping tasks
        // took the registry's outcome.
        use surface::SurfaceTaskStatus as Surface;
        for waiting in [
            Surface::ApprovalRequired,
            Surface::Paused,
            Surface::Stopping,
        ] {
            for outcome in [
                TaskStatus::Stopped,
                TaskStatus::Cancelled,
                TaskStatus::Failed,
            ] {
                assert!(
                    registry_outcome_settles(waiting, outcome),
                    "{waiting:?} {outcome:?}"
                );
            }
            // The reducer never takes such a task straight to Completed.
            assert!(!registry_outcome_settles(waiting, TaskStatus::Completed));
        }
        assert!(registry_outcome_settles(
            Surface::Running,
            TaskStatus::Completed
        ));
        assert!(!registry_outcome_settles(
            Surface::Completed,
            TaskStatus::Stopped
        ));
    }
    use crate::child_agent_types::SubagentActivityPayload;
    use crate::runtime_surface as surface;

    #[test]
    fn terminal_activity_names_the_actual_agent_outcome() {
        use surface::SurfaceSubagentTerminalStatus as End;
        for (status, word) in [
            (End::Completed, "completed"),
            (End::Failed, "failed"),
            (End::Cancelled, "cancelled"),
            (End::Blocked, "blocked"),
        ] {
            let (activity, _, _) =
                subagent_activity_projection(&SubagentActivityPayload::Completed {
                    status,
                    output: None,
                    error: None,
                    usage: None,
                });
            assert_eq!(activity.as_str(), word);
        }
    }

    #[test]
    fn a_phase_reads_as_words() {
        // Agents showed "phase: Thinking", the phase's debug name.
        let (activity, turn, _) =
            subagent_activity_projection(&SubagentActivityPayload::PhaseChanged {
                phase: surface::SurfaceSubagentPhase::Thinking,
                turn: Some(2),
            });
        assert_eq!(activity.as_str(), "thinking");
        assert_eq!(turn, Some(2));
        let (activity, _, _) =
            subagent_activity_projection(&SubagentActivityPayload::PhaseChanged {
                phase: surface::SurfaceSubagentPhase::Tool,
                turn: None,
            });
        assert_eq!(activity.as_str(), "running a tool");
    }
}

#[cfg(test)]
mod task_transcript_query_tests {
    use super::*;
    use crate::subagent_event_relay::{
        RelayLease, RelayReadTarget, RelayRecord, RelayTaskType, SubagentEventRelay,
        SubagentEventRelayReader,
    };
    use orca_core::budget::BudgetUsage;

    fn surface_task(
        task_id: &str,
        parent_task_id: Option<&str>,
        revision: u64,
    ) -> surface::SurfaceTask {
        surface::SurfaceTask {
            task_id: surface::SurfaceTaskId::try_new(task_id).expect("task id"),
            revision: surface::TaskRevision::try_new(revision).expect("task revision"),
            task_type: surface::SurfaceTaskType::Subagent,
            status: surface::SurfaceTaskStatus::Running,
            backgrounded: false,
            description: surface::DisplayText::new("child"),
            created_at: surface::UnixMillis::new(1),
            started_at: Some(surface::UnixMillis::new(1)),
            completed_at: None,
            parent_operation: None,
            parent_task_id: parent_task_id
                .map(|parent| surface::SurfaceTaskId::try_new(parent).expect("parent id")),
            background_fence: None,
            workflow_run_id: None,
            subagent_id: None,
            pending_interaction_id: None,
            usage: None,
            result: None,
            error: None,
            retry_count: 0,
            output_truncated: false,
        }
    }

    fn transcript_record(
        task_id: &str,
        parent_task_id: Option<&str>,
        registry_publication_revision: u64,
    ) -> crate::tasks::TaskTranscriptRecord {
        crate::tasks::TaskTranscriptRecord {
            task_id: task_id.to_string(),
            parent_task_id: parent_task_id.map(str::to_string),
            publication_revision: registry_publication_revision,
            checkpoint_revision: 1,
            turn: 1,
            usage: BudgetUsage::default(),
            complete: false,
            items: Vec::new(),
        }
    }

    #[test]
    fn transcript_binding_uses_surface_fence_not_registry_publication_counter() {
        let task_id = surface::SurfaceTaskId::try_new("child").expect("task id");
        let task = surface_task("child", Some("parent"), 7);
        // Lease acquisition and relay/checkpoint writes advance this counter
        // independently of the actor-owned SurfaceTask revision.
        let record = transcript_record("child", Some("parent"), 23);

        assert!(task_transcript_record_matches_surface_task(
            &task_id, &task, &record
        ));
    }

    #[test]
    fn transcript_binding_rejects_task_or_parent_mismatch() {
        let task_id = surface::SurfaceTaskId::try_new("child").expect("task id");
        let task = surface_task("child", Some("parent"), 1);

        assert!(!task_transcript_record_matches_surface_task(
            &task_id,
            &task,
            &transcript_record("other", Some("parent"), 1),
        ));
        assert!(!task_transcript_record_matches_surface_task(
            &task_id,
            &task,
            &transcript_record("child", Some("other-parent"), 1),
        ));

        assert!(!task_transcript_record_matches_surface_task(
            &task_id,
            &surface_task("other-child", Some("parent"), 1),
            &transcript_record("child", Some("parent"), 1),
        ));
    }

    #[test]
    fn transcript_binding_accepts_a_child_the_surface_left_un_nested() {
        // A foreground turn's own task is not a surface task, so the surface
        // shows the agent it launched un-nested while the registry records
        // the parent: that finished agent's transcript must stay readable.
        let task_id = surface::SurfaceTaskId::try_new("child").expect("task id");

        assert!(task_transcript_record_matches_surface_task(
            &task_id,
            &surface_task("child", None, 1),
            &transcript_record("child", Some("parent"), 1),
        ));
        // A parent the surface does name must be the record's.
        assert!(!task_transcript_record_matches_surface_task(
            &task_id,
            &surface_task("child", Some("parent"), 1),
            &transcript_record("child", None, 1),
        ));
    }

    #[test]
    fn subagent_parent_resolution_accepts_registry_parent_before_surface_materialization() {
        let registry = crate::tasks::TaskRegistry::new("parent-resolution".to_string());
        let child = registry.create_subagent_with_parent(
            "child".to_string(),
            Some("general".to_string()),
            Some("parent".to_string()),
        );
        let child_id = child.id;
        let child_surface = surface_task(&child_id, Some("parent"), 1);
        let resolved = resolve_subagent_parent_task_id(
            &registry,
            &child_id,
            std::slice::from_ref(&child_surface),
        )
        .expect("registry parent lookup should succeed");
        assert!(resolved.is_none(), "unmaterialized parent stays un-nested");

        let parent_surface = surface_task("parent", None, 1);
        let parent =
            resolve_subagent_parent_task_id(&registry, &child_id, &[parent_surface, child_surface])
                .expect("present parent must resolve");
        assert_eq!(parent.as_ref().map(|value| value.as_str()), Some("parent"));
    }

    #[test]
    fn subagent_parent_resolution_rejects_a_root_task_without_parent() {
        let registry = crate::tasks::TaskRegistry::new("root-resolution".to_string());
        let child = registry.create_subagent("child without parent".to_string(), None);
        let error = resolve_subagent_parent_task_id(&registry, &child.id, &[])
            .expect_err("subagent without parent must fail closed");
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
        assert!(error.to_string().contains("missing its parent_task_id"));
    }

    #[test]
    fn a_settled_registry_record_settles_the_task_and_its_subagent_together() {
        let registry = crate::tasks::TaskRegistry::new("settle-batch".to_string());
        let child = registry.create_subagent("explore the provider".to_string(), None);
        registry
            .complete(
                &child.id,
                crate::subagent_async_worker::async_subagent_result_payload(
                    "the report".to_string(),
                    None,
                ),
            )
            .expect("complete child");
        let record = registry.get(&child.id).expect("child record");
        let task = surface_task(&child.id, None, 3);
        let owner = surface::SurfaceSubagentOwner::DetachedTask {
            owner: surface::SurfaceTaskOwnerRef::new(
                task.task_id.clone(),
                surface::TaskRevision::try_new(1).expect("task revision"),
                surface::SurfaceTaskAttemptId::try_new("attempt-1").expect("attempt"),
                surface::Sha256Digest::new([7; 32]),
            ),
        };
        let subagent = surface::SurfaceSubagent {
            subagent_id: surface::SurfaceSubagentId::try_new(child.id.clone()).expect("id"),
            task_id: task.task_id.clone(),
            revision: surface::SubagentRevision::try_new(17).expect("subagent revision"),
            description: surface::DisplayText::new("explore the provider"),
            child_thread_id: None,
            batch_id: surface::NonEmptyText::try_new("batch").expect("batch"),
            batch_size: 1,
            status: surface::SurfaceSubagentStatus::Running,
            activity: Some(surface::DisplayText::new("phase: Thinking")),
            subagent_activity_history: Vec::new(),
            turn: Some(3),
            usage: None,
            output: None,
            error: None,
            continuation: None,
            owner: owner.clone(),
            source: surface::SurfaceSubagentSource::new(
                surface::SurfaceTaskAttemptId::try_new("attempt-1").expect("attempt"),
                orca_core::thread_identity::TurnId::new(),
                17,
                surface::UnixMillis::new(2),
                surface::SurfaceCommitId::try_from_bytes(*uuid::Uuid::now_v7().as_bytes())
                    .expect("commit id"),
                surface::Sha256Digest::new([8; 32]),
            ),
        };

        // The registry's continuation, not the one the last progress frame
        // carried: settled from the registry, agents lost resume and retry.
        let continuation = surface::SurfaceSubagentContinuation {
            continuation_id: surface::NonEmptyText::try_new("continuation-1").unwrap(),
            attempt_id: surface::NonEmptyText::try_new("attempt-1").unwrap(),
            checkpoint_id: Some(surface::NonEmptyText::try_new("checkpoint-3").unwrap()),
            revision: 3,
            resumable: true,
            indeterminate: false,
        };
        let events = settled_subagent_batch(
            &task,
            &subagent,
            Some(&record),
            Some(continuation.clone()),
            surface::UnixMillis::new(9),
        )
        .expect("a completed record settles");

        let [(task_scope, task_event), (subagent_scope, subagent_event)] = events.as_slice() else {
            panic!(
                "one task patch and one subagent patch, got {} events",
                events.len()
            );
        };
        assert!(matches!(task_scope, surface::SurfaceScope::Thread));
        assert!(matches!(subagent_scope, surface::SurfaceScope::Thread));
        assert!(matches!(
            task_event,
            surface::SurfaceEvent::Task(surface::TaskPatch::StatusChanged {
                expected_revision,
                next_revision,
                status: surface::SurfaceTaskStatus::Completed,
                completed_at: Some(completed_at),
                result: Some(result),
                error: None,
                ..
            }) if expected_revision.get() == 3
                && next_revision.get() == 4
                && completed_at.get() == 9
                && result.as_str() == "the report"
        ));
        assert!(matches!(
            subagent_event,
            surface::SurfaceEvent::Subagent(surface::SubagentPatch::Settled {
                expected_revision,
                next_revision,
                owner: settled_owner,
                status: surface::SurfaceSubagentTerminalStatus::Completed,
                output: Some(output),
                subagent_activity_history,
                continuation: Some(settled_continuation),
                ..
            }) if expected_revision.get() == 17
                && next_revision.get() == 18
                && *settled_owner == owner
                && output.as_str() == "the report"
                && *settled_continuation == continuation
                && subagent_activity_history
                    .last()
                    .is_some_and(|entry| entry.activity == "completed")
        ));

        let kept = surface::SurfaceSubagent {
            owner: surface::SurfaceSubagentOwner::Generation {
                fence: surface::SurfaceOperationFence {
                    thread_id: surface::SurfaceThreadId::try_from_bytes(
                        *uuid::Uuid::new_v4().as_bytes(),
                    )
                    .unwrap(),
                    thread_owner_epoch: surface::ThreadOwnerEpoch::new(1),
                    operation_id: surface::SurfaceOperationId::try_from_bytes(
                        *uuid::Uuid::now_v7().as_bytes(),
                    )
                    .unwrap(),
                    generation_id: surface::SurfaceGenerationId::new(0),
                },
            },
            ..subagent.clone()
        };
        use surface::{SurfaceSubagentTerminalStatus as Agent, SurfaceTaskStatus as Task};
        let home = tempfile::tempdir().unwrap();
        let persisted =
            crate::tasks::TaskRegistry::new_persistent("stop-rebuild".into(), home.path().into())
                .unwrap();
        for (status, result, expected_task, expected_agent) in [
            (None, None, Task::Failed, Agent::Failed),
            (
                Some(TaskStatus::Completed),
                Some(crate::tasks::SUBAGENT_STOPPED_BY_PERSON),
                Task::Completed,
                Agent::Completed,
            ),
            (
                Some(TaskStatus::Blocked),
                None,
                Task::Blocked,
                Agent::Blocked,
            ),
            (
                Some(TaskStatus::Cancelled),
                None,
                Task::Cancelled,
                Agent::Cancelled,
            ),
            (
                Some(TaskStatus::Stopped),
                Some("parent cancelled"),
                Task::Cancelled,
                Agent::Cancelled,
            ),
            (
                Some(TaskStatus::Stopped),
                Some(crate::tasks::SUBAGENT_STOPPED_BY_PERSON),
                Task::Stopped,
                Agent::Cancelled,
            ),
            (
                Some(TaskStatus::Stopped),
                Some(
                    "the person using Orca stopped this subagent from its conversation; it was not stopped by you and it did not fail. Do not start it again unless they ask.",
                ),
                Task::Stopped,
                Agent::Cancelled,
            ),
        ] {
            let ended = status.map(|status| {
                let mut ended = record.clone();
                ended.status = status;
                ended.result = result.map(str::to_owned);
                if expected_task == Task::Stopped {
                    ended.error = Some(crate::agent_controller::AGENT_CANCELLED.into());
                }
                ended
            });
            let ended = if expected_task == Task::Stopped {
                let saved = persisted.create_subagent("kept child".into(), None);
                persisted.mark_running(&saved.id).unwrap();
                persisted.stop(&saved.id, result.unwrap().into()).unwrap();
                let reopened = crate::tasks::TaskRegistry::new_persistent(
                    "stop-rebuild".into(),
                    home.path().into(),
                )
                .unwrap();
                let mut record = reopened.get(&saved.id).unwrap();
                assert_eq!(record.result.as_deref(), result);
                record.error = Some(crate::agent_controller::AGENT_CANCELLED.into());
                Some(record)
            } else {
                ended
            };
            let events = settled_subagent_batch(
                &task,
                &kept,
                ended.as_ref(),
                None,
                surface::UnixMillis::new(9),
            )
            .unwrap();
            if expected_task == Task::Stopped {
                assert!(matches!(
                    &events[0].1,
                    surface::SurfaceEvent::Task(surface::TaskPatch::StatusChanged {
                        result: None,
                        error: None,
                        ..
                    })
                ));
                assert!(
                    matches!(&events[1].1, surface::SurfaceEvent::Subagent(surface::SubagentPatch::Settled { output: None, error: None, subagent_activity_history, .. }) if subagent_activity_history.last().unwrap().activity == "stopped by user")
                );
            }
            assert!(
                matches!(&events[0], (surface::SurfaceScope::Thread, surface::SurfaceEvent::Task(surface::TaskPatch::StatusChanged { status, .. })) if *status == expected_task)
            );
            assert!(
                matches!(&events[1], (surface::SurfaceScope::Generation { .. }, surface::SurfaceEvent::Subagent(surface::SubagentPatch::Settled { status, error, .. })) if *status == expected_agent && error.is_some() == ended.is_none())
            );
        }

        let running = registry.create_subagent("still running".to_string(), None);
        let running = registry.get(&running.id).expect("running record");
        assert!(
            settled_subagent_batch(
                &task,
                &subagent,
                Some(&running),
                None,
                surface::UnixMillis::new(9)
            )
            .is_err(),
            "an active record settles nothing"
        );
    }

    #[test]
    fn relay_corruption_builds_typed_health_and_runtime_fault_events() {
        let issue_commit_id =
            surface::SurfaceCommitId::try_from_bytes(*uuid::Uuid::now_v7().as_bytes())
                .expect("UUIDv7 is a valid surface commit id");
        let previous_revision =
            surface::SessionHealthRevision::try_new(1).expect("health revision");

        let events = relay_corruption_surface_events(
            previous_revision,
            issue_commit_id.clone(),
            "task-1",
            "relay checksum mismatch",
            None,
        )
        .expect("health events");

        assert_eq!(events.len(), 2);
        assert!(matches!(
            &events[0],
            (
                surface::SurfaceScope::Thread,
                surface::SurfaceEvent::Session(surface::SessionPatch::HealthIssueAdded {
                    previous_revision: previous,
                    next_revision,
                    id: surface::SurfaceHealthIssueId::Projection(id),
                    issue: surface::SurfaceHealthIssue::ProjectionDegraded {
                        commit_id,
                        fact_family: surface::SurfaceFactFamily::Subagent,
                    },
                }),
            ) if previous == &previous_revision
                && next_revision.get() == 2
                && id == &issue_commit_id
                && commit_id == &issue_commit_id
        ));
        assert!(matches!(
            &events[1],
            (
                surface::SurfaceScope::Thread,
                surface::SurfaceEvent::Session(surface::SessionPatch::RuntimeFault {
                    class: surface::FailureClass::Persistence,
                    message,
                    causative_generation: None,
                }),
            ) if message.as_str().contains("task-1")
                && message.as_str().contains("relay checksum mismatch")
        ));
    }

    #[test]
    fn relay_lifecycle_failure_builds_durable_health_and_runtime_fault_events() {
        let issue_commit_id = relay_health_issue_commit_id("task-1", "attempt-1");
        let previous_revision =
            surface::SessionHealthRevision::try_new(1).expect("health revision");

        let events = relay_lifecycle_surface_events(
            previous_revision,
            issue_commit_id.clone(),
            "task-1",
            "attempt-1",
            "runtime state is unavailable",
            surface::FailureClass::RuntimeInvariant,
            None,
        )
        .expect("health events");

        assert!(matches!(
            &events[0],
            (
                surface::SurfaceScope::Thread,
                surface::SurfaceEvent::Session(surface::SessionPatch::HealthIssueAdded {
                    id: surface::SurfaceHealthIssueId::Projection(id),
                    issue: surface::SurfaceHealthIssue::ProjectionDegraded {
                        commit_id,
                        fact_family: surface::SurfaceFactFamily::Subagent,
                    },
                    ..
                }),
            ) if id == &issue_commit_id && commit_id == &issue_commit_id
        ));
        assert!(matches!(
            &events[1],
            (
                surface::SurfaceScope::Thread,
                surface::SurfaceEvent::Session(surface::SessionPatch::RuntimeFault {
                    class: surface::FailureClass::RuntimeInvariant,
                    message,
                    causative_generation: None,
                }),
            ) if message.as_str().contains("task-1")
                && message.as_str().contains("attempt-1")
                && message.as_str().contains("runtime state is unavailable")
        ));
    }

    #[test]
    fn invalid_typed_relay_activity_is_quarantined_after_first_read() {
        let temp = tempfile::tempdir().expect("relay root");
        let attempt = crate::agent_continuation::AgentAttemptId::new();
        let lease = RelayLease::new(
            "task-1",
            RelayTaskType::Subagent,
            "worker",
            1,
            attempt.as_str(),
        )
        .expect("lease");
        let relay = SubagentEventRelay::open(temp.path(), lease.clone()).expect("relay");
        let mut event = SubagentActivityEvent::new(
            surface::SurfaceTaskId::try_new("task-1").expect("task id"),
            surface::SurfaceSubagentId::try_new("task-1").expect("subagent id"),
            attempt.clone(),
            orca_core::thread_identity::TurnId::new(),
            1,
            SubagentActivityOwner::DetachedTask {
                task_id: surface::SurfaceTaskId::try_new("task-1").expect("task id"),
                task_revision: surface::TaskRevision::try_new(1).expect("task revision"),
                authority_digest: surface::Sha256Digest::new([7; 32]),
            },
            SubagentActivityPayload::Started {
                description: surface::DisplayText::new("inspect repo"),
                batch_id: "batch-test".to_string(),
                batch_size: 1,
            },
        );
        event.digest = surface::Sha256Digest::new([0; 32]);
        relay
            .append(RelayRecord::new(
                &lease,
                1,
                event.surface_commit_id.clone(),
                serde_json::to_vec(&event).expect("event payload"),
            ))
            .expect("transport-valid relay record");
        drop(relay);
        let reader = SubagentEventRelayReader::open(
            temp.path(),
            RelayReadTarget::new("task-1", RelayTaskType::Subagent, attempt.as_str())
                .expect("read target"),
        )
        .expect("reader");
        let page = reader.read_page(0).expect("first read");

        let error = validate_relay_activity_envelope(
            &reader,
            &page.records[0],
            &event,
            "task-1",
            "attempt-1",
            0,
        )
        .expect_err("invalid typed digest must fail closed");

        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert!(matches!(
            reader.read_page(0),
            Err(RelayError::Quarantined(_))
        ));
    }
}
