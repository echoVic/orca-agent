//! Resume hints and alarm pause notices when leaving a conversation.

use orca_core::config::HistoryMode;
use orca_runtime::runtime_host::RuntimeThreadHandle;
use orca_runtime::surface::RuntimeSurfaceHostHandle;

#[derive(Debug, Eq, PartialEq)]
pub(crate) struct TuiExit {
    pub(crate) code: i32,
    pub(crate) session_id: Option<String>,
    pub(crate) pending_alarms: usize,
    /// Why the TUI exited on its own, if it did.
    pub(crate) message: Option<String>,
    /// Its terminal hung up: there is nowhere to print a resume hint.
    pub(crate) terminal_lost: bool,
}

#[derive(Debug, Default)]
pub(crate) struct ExitConversation {
    pub(crate) session_id: Option<String>,
    pub(crate) pending_alarms: usize,
}

pub(crate) fn exit_resume_hint(session_id: Option<&str>) -> Option<String> {
    session_id.map(|session_id| format!("Resume this session with:\norca --resume {session_id}\n"))
}

pub(crate) fn pending_alarm_count(thread: Option<&RuntimeThreadHandle>) -> usize {
    thread
        .and_then(RuntimeThreadHandle::alarms)
        .map_or(0, |store| store.view().alarms.len())
}

pub(crate) fn leaving_alarm_pause_notice(count: usize) -> Option<String> {
    match count {
        0 => None,
        1 => Some("1 alarm of the previous conversation pauses until it is resumed.".into()),
        _ => Some(format!(
            "{count} alarms of the previous conversation pause until it is resumed."
        )),
    }
}

pub(crate) fn exit_alarm_pause_notice(count: usize) -> Option<String> {
    match count {
        0 => None,
        1 => Some("1 alarm pauses until this conversation is resumed.".into()),
        _ => Some(format!(
            "{count} alarms pause until this conversation is resumed."
        )),
    }
}

pub(crate) fn exit_session_id(
    projected_session_id: Option<String>,
    history_mode: &HistoryMode,
) -> Option<String> {
    if let HistoryMode::Resume(selector) = history_mode {
        RuntimeSurfaceHostHandle::load_saved_session(selector)
            .ok()
            .map(|transcript| transcript.meta.session_id)
            .or(projected_session_id)
    } else {
        projected_session_id
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn leaving_alarm_pause_notice_uses_the_count() {
        assert_eq!(leaving_alarm_pause_notice(0), None);
        assert_eq!(
            leaving_alarm_pause_notice(1).as_deref(),
            Some("1 alarm of the previous conversation pauses until it is resumed.")
        );
        assert_eq!(
            leaving_alarm_pause_notice(2).as_deref(),
            Some("2 alarms of the previous conversation pause until it is resumed.")
        );
    }

    #[test]
    fn exit_alarm_pause_notice_uses_the_count() {
        assert_eq!(exit_alarm_pause_notice(0), None);
        assert_eq!(
            exit_alarm_pause_notice(1).as_deref(),
            Some("1 alarm pauses until this conversation is resumed.")
        );
        assert_eq!(
            exit_alarm_pause_notice(2).as_deref(),
            Some("2 alarms pause until this conversation is resumed.")
        );
    }
}
