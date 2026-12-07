use crate::model::{sanitize_terminal_text, AgentLifecycle, AttentionState, BlockedKind};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fmt;
use std::path::PathBuf;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum ProgramState {
    #[default]
    Idle,
    Working,
    Blocked,
    Done,
    Error,
}

impl ProgramState {
    pub fn as_str(&self) -> &'static str {
        match self {
            ProgramState::Idle => "idle",
            ProgramState::Working => "working",
            ProgramState::Blocked => "blocked",
            ProgramState::Done => "done",
            ProgramState::Error => "error",
        }
    }

    pub fn from_str_lossy(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "idle" => Some(ProgramState::Idle),
            "working" => Some(ProgramState::Working),
            "blocked" => Some(ProgramState::Blocked),
            "done" => Some(ProgramState::Done),
            "error" | "failed" => Some(ProgramState::Error),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct ProgramStatus {
    #[serde(default)]
    pub state: ProgramState,
    #[serde(default)]
    pub kind: Option<BlockedKind>,
    #[serde(default)]
    pub msg: Option<String>,
    #[serde(default)]
    pub app: Option<String>,
    #[serde(default)]
    pub since_ms: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Capabilities {
    pub native_labels: bool,
    pub native_status: bool,
    pub native_events: bool,
    pub native_guarded_send: bool,
    pub native_parent: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RuntimeInfo {
    pub backend: String,
    pub version: String,
    pub experimental: bool,
}

#[derive(Debug)]
pub enum RuntimeError {
    NotFound(String),
    ServerDown(String),
    Timeout(String),
    Unsupported(String),
    Other(anyhow::Error),
}

impl RuntimeError {
    pub fn is_not_found(&self) -> bool {
        matches!(self, Self::NotFound(_))
    }

    pub fn is_server_down(&self) -> bool {
        matches!(self, Self::ServerDown(_))
    }

    pub fn is_timeout(&self) -> bool {
        matches!(self, Self::Timeout(_))
    }

    pub fn is_unsupported(&self) -> bool {
        matches!(self, Self::Unsupported(_))
    }
}

impl fmt::Display for RuntimeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotFound(msg) => write!(f, "not found: {msg}"),
            Self::ServerDown(msg) => write!(f, "server down: {msg}"),
            Self::Timeout(msg) => write!(f, "timeout: {msg}"),
            Self::Unsupported(msg) => write!(f, "unsupported: {msg}"),
            Self::Other(err) => write!(f, "{err}"),
        }
    }
}

impl std::error::Error for RuntimeError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Other(err) => Some(err.as_ref()),
            _ => None,
        }
    }
}

impl From<anyhow::Error> for RuntimeError {
    fn from(err: anyhow::Error) -> Self {
        Self::Other(err)
    }
}

#[derive(Debug, Clone, Default)]
pub struct SpawnRequest {
    pub cwd: PathBuf,
    pub argv: Vec<String>,
    pub name: Option<String>,
    pub env: BTreeMap<String, String>,
    pub parent: Option<String>,
    pub labels: Vec<(String, String)>,
    pub first_message: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PaneEvent {
    Created(Pane),
    Updated(Pane),
    Removed(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GuardedSendMode {
    IfIdle,
    DoneRecheckThenPlain,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GuardedSendOutcome {
    Sent {
        used_plain_send: bool,
    },
    Deferred {
        reason: String,
        detail: Option<String>,
    },
    Error {
        reason: String,
        detail: Option<String>,
    },
}

impl GuardedSendOutcome {
    pub fn is_sent(&self) -> bool {
        matches!(self, Self::Sent { .. })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct Pane {
    pub id: String,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub cwd: String,
    #[serde(default)]
    pub argv: Vec<String>,
    #[serde(default)]
    pub pid: Option<u32>,
    #[serde(default)]
    pub labels: BTreeMap<String, String>,
    #[serde(default)]
    pub parent: Option<String>,
    #[serde(default)]
    pub lifecycle: AgentLifecycle,
    #[serde(default)]
    pub status: Option<ProgramStatus>,
    #[serde(default)]
    pub created_ms: Option<i64>,
    #[serde(default)]
    pub foreground_name: Option<String>,
    #[serde(default)]
    pub foreground_argv: Vec<String>,
    #[serde(default)]
    pub foreground_cwd: Option<String>,
    #[serde(default)]
    pub state_raw: String,
    #[serde(default)]
    pub reported: bool,
    #[serde(default)]
    pub status_ms: Option<i64>,
    #[serde(default)]
    pub turn: u64,
    #[serde(default)]
    pub agent: Option<String>,
    #[serde(default)]
    pub where_field: Option<String>,
    #[serde(default)]
    pub exit_code: Option<i32>,
    #[serde(default)]
    pub finished_ms: Option<i64>,
    #[serde(default)]
    pub reason: Option<String>,
    #[serde(default)]
    pub first_message_sent: Option<bool>,
    #[serde(default)]
    pub first_message_started: Option<bool>,
    #[serde(default)]
    pub first_message_turn: Option<u64>,
    #[serde(default)]
    pub first_message_reason: Option<String>,
}

impl Pane {
    pub fn is_finished(&self) -> bool {
        self.state_raw == "finished" || !self.lifecycle.is_live()
    }

    pub fn loop_run_id(&self) -> Option<&str> {
        self.labels
            .get("cockpit.loop_run")
            .map(String::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
    }

    pub fn is_attach_client(&self) -> bool {
        crate::agents::is_attach_client_invocation(
            self.foreground_name.as_deref(),
            self.foreground_argv.as_slice(),
        ) || crate::agents::is_attach_client_invocation(None, &self.argv)
    }

    pub fn display_name(&self) -> String {
        if let Some(run_id) = self.loop_run_id().filter(|_| !self.is_attach_client()) {
            if let Some(name) = self.name.as_deref().filter(|n| !n.is_empty()) {
                if name.contains(run_id) {
                    return name.to_string();
                }
            }
            return format!("loop-{run_id}");
        }
        self.name
            .as_deref()
            .filter(|n| !n.is_empty())
            .unwrap_or(&self.id)
            .to_string()
    }

    pub fn status_name(&self) -> Option<&str> {
        self.status
            .as_ref()
            .map(|s| s.state.as_str())
            .filter(|s| !s.is_empty())
            .or_else(|| {
                self.labels
                    .get("cockpit.state")
                    .map(String::as_str)
                    .filter(|s| !s.is_empty())
            })
    }

    pub fn status_msg(&self) -> Option<&str> {
        self.status
            .as_ref()
            .and_then(|s| s.msg.as_deref())
            .filter(|s| !s.is_empty())
            .or_else(|| {
                self.labels
                    .get("cockpit.msg")
                    .map(String::as_str)
                    .filter(|s| !s.is_empty())
            })
    }

    pub fn effective_cwd(&self) -> String {
        self.foreground_cwd
            .as_deref()
            .or_else(|| (!self.cwd.is_empty()).then_some(self.cwd.as_str()))
            .or(self.where_field.as_deref())
            .unwrap_or(".")
            .to_string()
    }

    pub fn lifecycle(&self) -> AgentLifecycle {
        if matches!(self.lifecycle, AgentLifecycle::Finished { .. }) {
            return self.lifecycle.clone();
        }
        if self.state_raw == "finished" {
            AgentLifecycle::Finished {
                exit_code: self.exit_code,
                finished_ms: self.finished_ms,
                reason: self.reason.as_deref().map(sanitize_terminal_text),
            }
        } else {
            AgentLifecycle::Live
        }
    }

    pub fn is_plain_shell_foreground(&self) -> bool {
        let (status_state, status_app) = match &self.status {
            Some(st) => (Some(st.state.as_str()), st.app.as_deref()),
            None => (None, None),
        };
        crate::agents::is_plain_shell_foreground_parts(
            &self.argv,
            self.foreground_name.as_deref(),
            self.foreground_argv.as_slice(),
            status_state,
            status_app,
        )
    }

    pub fn resolved_parent(&self) -> Option<&str> {
        self.parent
            .as_deref()
            .filter(|p| !p.is_empty())
            .or_else(|| {
                self.labels
                    .get("cockpit.parent")
                    .map(String::as_str)
                    .filter(|p| !p.is_empty())
            })
    }

    pub fn raw_attention_state(&self, now_ms: i64) -> AttentionState {
        if self.is_finished() {
            let (exit_code, reason) = match &self.lifecycle {
                AgentLifecycle::Finished {
                    exit_code, reason, ..
                } => (
                    exit_code.or(self.exit_code),
                    reason.as_deref().or(self.reason.as_deref()),
                ),
                AgentLifecycle::Live => (self.exit_code, self.reason.as_deref()),
            };
            if exit_code.unwrap_or(0) != 0 {
                return AttentionState::Error {
                    message: reason
                        .map(sanitize_terminal_text)
                        .filter(|m| !m.is_empty()),
                };
            }
            return AttentionState::Done { message: None };
        }
        if self.is_attach_client() {
            return AttentionState::Idle;
        }
        let loop_run = self.loop_run_id();
        if loop_run.is_none() && self.is_plain_shell_foreground() {
            return AttentionState::Idle;
        }
        if let Some(st) = &self.status {
            let msg = st
                .msg
                .as_deref()
                .map(sanitize_terminal_text)
                .filter(|m| !m.is_empty());
            match st.state {
                ProgramState::Blocked => {
                    let kind = st.kind.unwrap_or(BlockedKind::Question);
                    let since_ms = if st.since_ms != 0 {
                        st.since_ms
                    } else {
                        self.status_ms.unwrap_or(now_ms)
                    };
                    return AttentionState::Blocked {
                        kind,
                        message: msg,
                        since_ms,
                    };
                }
                ProgramState::Working => {
                    return AttentionState::Working {
                        message: msg.or_else(|| loop_run.map(|id| format!("loop {id}"))),
                    };
                }
                ProgramState::Done => return AttentionState::Done { message: msg },
                ProgramState::Error => return AttentionState::Error { message: msg },
                ProgramState::Idle => {}
            }
        }

        if let Some(lbl_state) = self.labels.get("cockpit.state") {
            let msg = self
                .labels
                .get("cockpit.msg")
                .map(String::as_str)
                .map(sanitize_terminal_text)
                .filter(|m| !m.is_empty());
            match lbl_state.trim().to_ascii_lowercase().as_str() {
                "blocked" => {
                    let kind = match self
                        .labels
                        .get("cockpit.kind")
                        .map(|s| s.trim().to_ascii_lowercase())
                        .as_deref()
                    {
                        Some("auth") => BlockedKind::Auth,
                        Some("permission") => BlockedKind::Permission,
                        Some("question") | Some("") | None => BlockedKind::Question,
                        Some(_) => BlockedKind::Unknown,
                    };
                    return AttentionState::Blocked {
                        kind,
                        message: msg,
                        since_ms: self.status_ms.unwrap_or(now_ms),
                    };
                }
                "working" => {
                    return AttentionState::Working {
                        message: msg.or_else(|| loop_run.map(|id| format!("loop {id}"))),
                    };
                }
                "done" => return AttentionState::Done { message: msg },
                "error" | "failed" => return AttentionState::Error { message: msg },
                _ => {}
            }
        }

        if let Some(run_id) = loop_run {
            return AttentionState::Working {
                message: Some(format!("loop {run_id}")),
            };
        }

        AttentionState::Idle
    }
}
