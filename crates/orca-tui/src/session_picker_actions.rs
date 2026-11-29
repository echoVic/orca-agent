use orca_runtime::history::{SessionSummary, StoredSessionHealth};

pub(crate) const SESSION_PICKER_PAGE_SIZE: usize = 20;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum SessionPickerAction {
    Resume,
    Fork,
    Rename,
    Archive,
    Delete,
    CopySessionId,
}

pub(crate) fn available_session_actions_with_health(
    current_session_id: Option<&str>,
    selected_session_id: &str,
    health: StoredSessionHealth,
) -> Vec<SessionPickerAction> {
    let mut actions = vec![SessionPickerAction::CopySessionId];
    if !health.blocks_mutation() {
        actions.splice(
            0..0,
            [
                SessionPickerAction::Resume,
                SessionPickerAction::Fork,
                SessionPickerAction::Rename,
            ],
        );
    }
    if current_session_id != Some(selected_session_id) {
        actions.splice(
            actions.len().saturating_sub(1)..actions.len().saturating_sub(1),
            [SessionPickerAction::Archive, SessionPickerAction::Delete],
        );
    }
    actions
}

pub(crate) fn session_catalog_identity(session: &SessionSummary) -> &str {
    if session.storage_identity.is_empty() {
        &session.session_id
    } else {
        &session.storage_identity
    }
}

pub(crate) fn session_selector(session: &SessionSummary) -> String {
    if session.health.blocks_mutation() {
        session_catalog_identity(session).to_string()
    } else {
        session.session_id.clone()
    }
}

pub(crate) fn blocked_storage_message(session: &SessionSummary) -> String {
    if session.health == StoredSessionHealth::NewerVersion {
        return format!(
            "Session '{}' was written by a newer version of Orca. Upgrade Orca to open it.",
            session.title
        );
    }
    format!(
        "Session '{}' is {:?}; resume, fork, and rename are disabled. Copy, archive, or delete the source instead.",
        session.title, session.health
    )
}

pub(crate) fn recoverable_storage_message(session: &SessionSummary, action: &str) -> String {
    format!(
        "Session '{}' has an incomplete final record. {action} will use the last complete boundary.",
        session.title
    )
}
