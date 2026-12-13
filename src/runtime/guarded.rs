use crate::model::AttentionState;
use crate::runtime::{GuardedSendMode, GuardedSendOutcome, Multiplexer, Pane, RuntimeError};
use std::time::Duration;

pub fn classify_pane_for_send(
    pane: Option<&Pane>,
    attention_override: Option<AttentionState>,
) -> (String, std::result::Result<GuardedSendMode, &'static str>) {
    classify_pane_for_send_with_caps(pane, attention_override, true)
}

pub fn classify_pane_for_send_with_caps(
    pane: Option<&Pane>,
    attention_override: Option<AttentionState>,
    native_status: bool,
) -> (String, std::result::Result<GuardedSendMode, &'static str>) {
    let Some(pane) = pane else {
        return ("missing".to_string(), Err("terminal_missing_from_tracker"));
    };
    if pane.is_finished() {
        return ("finished".to_string(), Err("terminal_finished"));
    }
    let att = attention_override.unwrap_or_else(|| pane.raw_attention_state(0));
    match att {
        AttentionState::Blocked { .. } => {
            return ("blocked".to_string(), Err("terminal_blocked"));
        }
        AttentionState::Working { .. } => {
            return ("working".to_string(), Err("terminal_working"));
        }
        AttentionState::Error { .. } => {
            return ("error".to_string(), Err("terminal_error"));
        }
        AttentionState::Done { .. } => {
            return (
                "done".to_string(),
                Ok(GuardedSendMode::DoneRecheckThenPlain),
            );
        }
        AttentionState::Idle => {}
    }

    match pane.status_name() {
        Some("idle") => ("idle".to_string(), Ok(GuardedSendMode::IfIdle)),
        Some("done") => (
            "done".to_string(),
            Ok(GuardedSendMode::DoneRecheckThenPlain),
        ),
        Some("working") => ("working".to_string(), Err("terminal_working")),
        Some("blocked") => ("blocked".to_string(), Err("terminal_blocked")),
        Some("error") | Some("failed") => ("error".to_string(), Err("terminal_error")),
        None | Some("") => {
            if native_status {
                ("unknown".to_string(), Err("terminal_unknown"))
            } else {
                (
                    "idle".to_string(),
                    Ok(GuardedSendMode::DoneRecheckThenPlain),
                )
            }
        }
        Some(other) => (other.to_string(), Err("terminal_unknown")),
    }
}

pub async fn send_guarded(
    mux: &dyn Multiplexer,
    id: &str,
    text: &str,
    mode: GuardedSendMode,
    timeout: Duration,
) -> GuardedSendOutcome {
    if let Some(outcome) = mux.send_guarded_native(id, text, mode, timeout).await {
        return outcome;
    }

    let deadline = tokio::time::Instant::now() + timeout;
    let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
    if remaining.is_zero() {
        return GuardedSendOutcome::Deferred {
            reason: "send_timeout".to_string(),
            detail: Some(format!("get {id} timed out before send")),
        };
    }

    let pane = match tokio::time::timeout(remaining, mux.get(id)).await {
        Ok(Ok(pane)) => pane,
        Ok(Err(RuntimeError::NotFound(detail))) => {
            return GuardedSendOutcome::Deferred {
                reason: "terminal_missing".to_string(),
                detail: Some(detail),
            };
        }
        Ok(Err(err)) => {
            return GuardedSendOutcome::Deferred {
                reason: "get_failed".to_string(),
                detail: Some(err.to_string()),
            };
        }
        Err(_) => {
            return GuardedSendOutcome::Deferred {
                reason: "send_timeout".to_string(),
                detail: Some(format!("get {id} timed out before send")),
            };
        }
    };

    let (_status, mode_res) =
        classify_pane_for_send_with_caps(Some(&pane), None, mux.capabilities().native_status);
    let effective_mode = match mode_res {
        Ok(m) => m,
        Err(reason) => {
            return GuardedSendOutcome::Deferred {
                reason: reason.to_string(),
                detail: None,
            };
        }
    };

    // Best-effort tail read to ensure pane is readable before sending.
    let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
    if !remaining.is_zero() {
        let _ = tokio::time::timeout(remaining, mux.read_tail(id, 40)).await;
    }

    let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
    if remaining.is_zero() {
        return GuardedSendOutcome::Deferred {
            reason: "send_timeout".to_string(),
            detail: Some(format!("send timed out after {}ms", timeout.as_millis())),
        };
    }

    match tokio::time::timeout(remaining, mux.send_text(id, text)).await {
        Ok(Ok(())) => GuardedSendOutcome::Sent {
            used_plain_send: matches!(effective_mode, GuardedSendMode::DoneRecheckThenPlain),
        },
        Ok(Err(err)) => GuardedSendOutcome::Error {
            reason: "send_failed".to_string(),
            detail: Some(err.to_string()),
        },
        Err(_) => GuardedSendOutcome::Deferred {
            reason: "send_timeout".to_string(),
            detail: Some(format!("send timed out after {}ms", timeout.as_millis())),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::AgentLifecycle;
    use crate::runtime::model::{ProgramState, ProgramStatus};

    #[test]
    fn classify_pane_for_send_with_caps_allows_none_on_non_native_status() {
        let mut live_unknown = Pane {
            id: "25769803802".to_string(),
            ..Default::default()
        };
        assert_eq!(
            classify_pane_for_send_with_caps(Some(&live_unknown), None, true),
            ("unknown".to_string(), Err("terminal_unknown"))
        );
        assert_eq!(
            classify_pane_for_send_with_caps(Some(&live_unknown), None, false),
            (
                "idle".to_string(),
                Ok(GuardedSendMode::DoneRecheckThenPlain)
            )
        );

        live_unknown.status = Some(ProgramStatus {
            state: ProgramState::Working,
            ..Default::default()
        });
        assert_eq!(
            classify_pane_for_send_with_caps(Some(&live_unknown), None, false),
            ("working".to_string(), Err("terminal_working"))
        );

        live_unknown.status = None;
        live_unknown.state_raw = "finished".to_string();
        live_unknown.lifecycle = AgentLifecycle::Finished {
            exit_code: Some(0),
            finished_ms: None,
            reason: None,
        };
        assert_eq!(
            classify_pane_for_send_with_caps(Some(&live_unknown), None, false),
            ("finished".to_string(), Err("terminal_finished"))
        );
    }
}
