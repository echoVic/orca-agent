use std::sync::atomic::{AtomicU64, Ordering};

use crossbeam_channel as mpsc;
use crossterm::event::{KeyCode, KeyEvent, KeyEventKind};

use orca_core::approval_types::ApprovalMode;
use orca_core::config::ReasoningEffort;

use crate::protocol::UserAction;
use crate::slash_command_actions::{encode_confirmed_full_access_intent, encode_settings_intent};
use crate::transcript_state::ChatMessage;
use crate::types::{AppState, FullAccessConfirmation};

pub(crate) enum SettingsReceipt {
    Model(String),
    Mode(ApprovalMode),
    Form {
        model: String,
        effort: ReasoningEffort,
        mode: ApprovalMode,
    },
}

pub(crate) fn next_settings_reply_id() -> u64 {
    static NEXT_ID: AtomicU64 = AtomicU64::new(1);
    NEXT_ID.fetch_add(1, Ordering::Relaxed)
}

pub(crate) fn request_settings_receipt(
    state: &mut AppState,
    tx: &mpsc::Sender<UserAction>,
    receipt: SettingsReceipt,
) {
    let id = next_settings_reply_id();
    let (model, mode) = match &receipt {
        SettingsReceipt::Model(model) => (Some(model.clone()), None),
        SettingsReceipt::Mode(mode) => (None, Some(*mode)),
        SettingsReceipt::Form { .. } => unreachable!("forms send their changed fields"),
    };
    state.settings_receipts.insert(id, receipt);
    send_settings_change(state, tx, model, None, mode, Some(id));
}

pub(crate) fn settings_reply(state: &mut AppState, id: u64, result: Result<(), String>) {
    let Some(receipt) = state.settings_receipts.remove(&id) else {
        return;
    };
    match result {
        Ok(()) => {
            let text = match receipt {
                SettingsReceipt::Model(model) => format!("Model set to {model}."),
                SettingsReceipt::Mode(mode) => {
                    format!("Approval mode set to {}.", mode.as_str())
                }
                SettingsReceipt::Form {
                    model,
                    effort,
                    mode,
                } => {
                    if crate::surfaces::model_mode::settle_form(state, id, None) {
                        state.clear_command_surface();
                    }
                    format!("Model: {model} · {} · {}", effort.as_str(), mode.as_str())
                }
            };
            state.push_action_receipt(&text);
        }
        Err(message) => {
            if matches!(receipt, SettingsReceipt::Form { .. })
                && crate::surfaces::model_mode::settle_form(state, id, Some(&message))
            {
                return;
            }
            state.push_message(ChatMessage::Error(message));
        }
    }
}

fn cancel_settings_reply(state: &mut AppState, id: u64) {
    if matches!(
        state.settings_receipts.remove(&id),
        Some(SettingsReceipt::Form { .. })
    ) {
        crate::surfaces::model_mode::settle_form(state, id, Some("Change cancelled."));
    }
}

/// Routes every TUI settings change through the Full Access confirmation
/// boundary. Returning `false` means the intent is pending user confirmation.
pub(crate) fn request_settings_change(
    state: &mut AppState,
    action_tx: &mpsc::Sender<UserAction>,
    model: Option<String>,
    reasoning_effort: Option<ReasoningEffort>,
    approval_mode: Option<ApprovalMode>,
) -> bool {
    send_settings_change(
        state,
        action_tx,
        model,
        reasoning_effort,
        approval_mode,
        None,
    )
}

pub(crate) fn send_settings_change(
    state: &mut AppState,
    action_tx: &mpsc::Sender<UserAction>,
    model: Option<String>,
    reasoning_effort: Option<ReasoningEffort>,
    approval_mode: Option<ApprovalMode>,
    reply_id: Option<u64>,
) -> bool {
    if approval_mode == Some(ApprovalMode::FullAuto)
        && state.approval_mode != ApprovalMode::FullAuto
    {
        state.clear_command_surface();
        state.full_access_confirmation = Some(FullAccessConfirmation {
            selected: 1,
            model,
            reasoning_effort,
            reply_id,
        });
        return false;
    }

    let encoded = encode_settings_intent(model.as_deref(), reasoning_effort, approval_mode);
    let _ = action_tx.send(UserAction::SetModel(with_reply_id(
        encoded, reply_id, false,
    )));
    true
}

fn with_reply_id(mut encoded: String, reply_id: Option<u64>, confirmed: bool) -> String {
    if let Some(id) = reply_id {
        if !confirmed {
            encoded.push_str("|-");
        }
        encoded.push('|');
        encoded.push_str(&id.to_string());
    }
    encoded
}

fn cancel(state: &mut AppState) {
    if let Some(id) = state
        .full_access_confirmation
        .take()
        .and_then(|request| request.reply_id)
    {
        cancel_settings_reply(state, id);
    }
}

pub(crate) fn handle_full_access_confirmation_key(
    key: &KeyEvent,
    state: &mut AppState,
    action_tx: &mpsc::Sender<UserAction>,
) {
    if !matches!(key.kind, KeyEventKind::Press | KeyEventKind::Repeat) {
        return;
    }

    match key.code {
        KeyCode::Esc => {
            cancel(state);
        }
        KeyCode::Up
        | KeyCode::Down
        | KeyCode::Left
        | KeyCode::Right
        | KeyCode::Tab
        | KeyCode::BackTab => {
            if let Some(confirmation) = state.full_access_confirmation.as_mut() {
                confirmation.selected = usize::from(confirmation.selected == 0);
            }
        }
        KeyCode::Enter => {
            let Some(confirmation) = state.full_access_confirmation.take() else {
                return;
            };
            if confirmation.selected == 0 {
                let encoded = encode_confirmed_full_access_intent(
                    confirmation.model.as_deref(),
                    confirmation.reasoning_effort,
                );
                let _ = action_tx.send(UserAction::SetModel(with_reply_id(
                    encoded,
                    confirmation.reply_id,
                    true,
                )));
            } else if let Some(id) = confirmation.reply_id {
                cancel_settings_reply(state, id);
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::{handle_full_access_confirmation_key, request_settings_change};
    use crate::protocol::UserAction;
    use crate::slash_command_actions::decode_settings_intent;
    use crate::types::AppState;
    use crossbeam_channel as mpsc;
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use orca_core::approval_types::ApprovalMode;

    fn state(action_tx: mpsc::Sender<UserAction>) -> AppState {
        let mut state = AppState::new(
            action_tx,
            "test".to_string(),
            "auto".to_string(),
            "/tmp".to_string(),
        );
        state.approval_mode = ApprovalMode::AutoEdit;
        state
    }

    #[test]
    fn full_access_defaults_to_cancel_and_dispatches_only_after_confirmation() {
        let (action_tx, action_rx) = mpsc::unbounded();
        let mut state = state(action_tx.clone());

        assert!(!request_settings_change(
            &mut state,
            &action_tx,
            None,
            None,
            Some(ApprovalMode::FullAuto),
        ));
        assert_eq!(
            state
                .full_access_confirmation
                .as_ref()
                .map(|confirmation| confirmation.selected),
            Some(1)
        );
        assert!(action_rx.try_recv().is_err());

        handle_full_access_confirmation_key(
            &KeyEvent::new(KeyCode::Up, KeyModifiers::NONE),
            &mut state,
            &action_tx,
        );
        handle_full_access_confirmation_key(
            &KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            &mut state,
            &action_tx,
        );

        let UserAction::SetModel(encoded) = action_rx.try_recv().expect("settings action") else {
            panic!("expected settings action");
        };
        let intent = decode_settings_intent(&encoded).expect("settings intent");
        assert_eq!(intent.approval_mode, Some(ApprovalMode::FullAuto));
        assert!(intent.full_access_confirmed);
        assert!(state.full_access_confirmation.is_none());
    }

    #[test]
    fn escape_cancels_without_runtime_mutation() {
        let (action_tx, action_rx) = mpsc::unbounded();
        let mut state = state(action_tx.clone());
        request_settings_change(
            &mut state,
            &action_tx,
            Some("deepseek-flash".to_string()),
            None,
            Some(ApprovalMode::FullAuto),
        );

        handle_full_access_confirmation_key(
            &KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
            &mut state,
            &action_tx,
        );

        assert!(state.full_access_confirmation.is_none());
        assert!(action_rx.try_recv().is_err());
    }
}
