//! Keys for the centered file-restore confirmation.

use crossbeam_channel as mpsc;
use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use orca_core::rewind::{RewindCheckpointView, RewindMode};

use crate::protocol::UserAction;
use crate::types::{AppState, RewindPhase, RewindState};

pub(crate) const REWIND_PREVIEW_FILES: usize = 3;
const REWIND_PREVIEW_PAGE: usize = 10;

/// What the menu calls `mode`.
pub(crate) fn rewind_mode_label(mode: RewindMode) -> &'static str {
    match mode {
        RewindMode::Both => "Restore code and conversation",
        RewindMode::Conversation => "Rewind conversation only",
        RewindMode::Code => "Restore code only",
        RewindMode::SummarizeFrom => "Summarize from here",
        RewindMode::SummarizeUpTo => "Summarize up to here",
    }
}

/// Why `mode` cannot be chosen for `view`, when it cannot: the runtime's
/// unavailable reasons. Summarize modes are conversation-scoped, so they are
/// unavailable only when the target's conversation is.
pub(crate) fn rewind_mode_unavailable_reason(
    view: &RewindCheckpointView,
    mode: RewindMode,
) -> Option<String> {
    let mut reasons = Vec::new();
    if mode.includes_files() && !view.files_available {
        if view.snapshot_evicted {
            reasons.push("its file snapshot was evicted".to_string());
        } else if !view.has_snapshot {
            reasons.push("it has no file snapshot".to_string());
        } else {
            reasons.push("its files cannot be restored".to_string());
        }
    }
    if mode.includes_conversation() && !view.conversation_available {
        reasons.push("the conversation it belongs to is no longer available".to_string());
    }
    if !reasons.is_empty() {
        // The runtime's own reasons explain the flags; keep both, deduped.
        for reason in &view.unavailable_reasons {
            if !reasons.contains(reason) {
                reasons.push(reason.clone());
            }
        }
        return Some(reasons.join("; "));
    }
    None
}

pub(crate) fn handle_rewind_key(
    key: &KeyEvent,
    state: &mut AppState,
    action_tx: &mpsc::Sender<UserAction>,
) {
    if !matches!(key.kind, KeyEventKind::Press | KeyEventKind::Repeat) {
        return;
    }
    let Some(rewind) = state.rewind.as_mut() else {
        return;
    };
    let plain = !key
        .modifiers
        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT);
    let RewindPhase::Confirm {
        checkpoint,
        mode,
        selected,
        show_preview,
        preview_scroll,
        ..
    } = &mut rewind.phase;
    match key.code {
        KeyCode::Esc | KeyCode::Char('n') if plain => state.rewind = None,
        KeyCode::Tab => *show_preview = !*show_preview,
        KeyCode::PageUp if *show_preview => {
            *preview_scroll = preview_scroll.saturating_sub(REWIND_PREVIEW_PAGE)
        }
        KeyCode::PageDown if *show_preview => {
            *preview_scroll = preview_scroll.saturating_add(REWIND_PREVIEW_PAGE)
        }
        KeyCode::Home if *show_preview => *preview_scroll = 0,
        KeyCode::End if *show_preview => *preview_scroll = usize::MAX / 2,
        KeyCode::Left | KeyCode::Up => *selected = 0,
        KeyCode::Right | KeyCode::Down => *selected = 1,
        KeyCode::Enter if *selected == 1 && !rewind.pending => state.rewind = None,
        KeyCode::Enter | KeyCode::Char('y') if plain && !rewind.pending => {
            if let Some(view) = rewind.checkpoints.get(*checkpoint) {
                rewind.pending = true;
                let _ = action_tx.send(UserAction::RewindToCheckpoint {
                    target: view.message_id.clone(),
                    mode: *mode,
                    dry_run: false,
                });
            }
        }
        _ => {}
    }
}

impl RewindState {
    /// A checkpoint's display number: the runtime counts from zero, people
    /// from one.
    pub(crate) fn display_ordinal(number: u32) -> u32 {
        number + 1
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn checkpoint(ordinal: u32, files_available: bool) -> RewindCheckpointView {
        RewindCheckpointView {
            message_id: format!("item_{ordinal}"),
            ordinal,
            prompt_preview: format!("prompt {ordinal}"),
            recorded_at: None,
            files_changed: 2,
            insertions: 10,
            deletions: 3,
            has_snapshot: files_available,
            snapshot_evicted: false,
            conversation_available: true,
            files_available,
            unavailable_reasons: Vec::new(),
        }
    }

    #[test]
    fn file_modes_are_unavailable_without_a_snapshot() {
        let no_snapshot = checkpoint(0, false);
        assert!(rewind_mode_unavailable_reason(&no_snapshot, RewindMode::Both).is_some());
        assert!(rewind_mode_unavailable_reason(&no_snapshot, RewindMode::Code).is_some());
        assert_eq!(
            rewind_mode_unavailable_reason(&no_snapshot, RewindMode::Conversation),
            None
        );
        let with_snapshot = checkpoint(1, true);
        assert_eq!(
            rewind_mode_unavailable_reason(&with_snapshot, RewindMode::Both),
            None
        );
    }

    #[test]
    fn summarize_modes_are_available_for_a_usable_conversation() {
        let view = checkpoint(0, true);
        assert_eq!(
            rewind_mode_unavailable_reason(&view, RewindMode::SummarizeFrom),
            None
        );
        assert_eq!(
            rewind_mode_unavailable_reason(&view, RewindMode::SummarizeUpTo),
            None
        );
        // Conversation-scoped like a plain conversation rewind.
        let mut gone = view.clone();
        gone.conversation_available = false;
        assert!(
            rewind_mode_unavailable_reason(&gone, RewindMode::SummarizeFrom)
                .is_some_and(|reason| reason.contains("conversation"))
        );
        // File-only modes need the snapshot, summarize modes do not.
        let no_snapshot = checkpoint(1, false);
        assert_eq!(
            rewind_mode_unavailable_reason(&no_snapshot, RewindMode::SummarizeFrom),
            None
        );
    }
}
