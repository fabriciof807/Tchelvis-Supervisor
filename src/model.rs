use regex::Regex;
use serde::{Deserialize, Serialize};
use std::sync::LazyLock;

static ANSI_CSI_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\x1b\[[0-9;?]*[ -/]*[@-~]").expect("valid CSI regex"));
static ANSI_OSC_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\x1b\][^\x07\x1b]*(?:\x07|\x1b\\)").expect("valid OSC regex"));

/// Strips ANSI CSI sequences, OSC sequences (including OSC 7501), and C0/C1 control characters
/// (preserving `\t` and `\n` only when `allow_newlines` is false -> replaced with space).
pub fn sanitize_terminal_text(s: &str) -> String {
    let without_osc = ANSI_OSC_RE.replace_all(s, "");
    let without_csi = ANSI_CSI_RE.replace_all(&without_osc, "");
    let mut out = String::with_capacity(without_csi.len());
    for ch in without_csi.chars() {
        let code = ch as u32;
        if ch == '\t' {
            out.push(' ');
        } else if code <= 0x1F || (0x7F..=0x9F).contains(&code) {
            // Strip C0 and C1 control characters
            continue;
        } else {
            out.push(ch);
        }
    }
    out.trim().to_string()
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum AgentLifecycle {
    #[default]
    Live,
    Finished {
        #[serde(default)]
        exit_code: Option<i32>,
        #[serde(default)]
        finished_ms: Option<i64>,
        #[serde(default)]
        reason: Option<String>,
    },
}

impl AgentLifecycle {
    pub fn is_live(&self) -> bool {
        matches!(self, AgentLifecycle::Live)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum AgentKind {
    ClaudeCode,
    OpenCode,
    Pi,
    Codex,
    Antigravity,
    CustomAgent,
    #[default]
    PlainShell,
}

impl AgentKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            AgentKind::ClaudeCode => "claude",
            AgentKind::OpenCode => "opencode",
            AgentKind::Pi => "pi",
            AgentKind::Codex => "codex",
            AgentKind::Antigravity => "antigravity",
            AgentKind::CustomAgent => "custom",
            AgentKind::PlainShell => "shell",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum BlockedKind {
    Auth,
    Permission,
    #[default]
    Question,
    #[serde(other)]
    Unknown,
}

impl BlockedKind {
    pub fn priority_rank(&self) -> u8 {
        match self {
            BlockedKind::Auth => 0,
            BlockedKind::Permission => 1,
            BlockedKind::Question => 2,
            BlockedKind::Unknown => 3,
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            BlockedKind::Auth => "auth",
            BlockedKind::Permission => "permission",
            BlockedKind::Question => "question",
            BlockedKind::Unknown => "unknown",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum AttentionState {
    Blocked {
        #[serde(default)]
        kind: BlockedKind,
        #[serde(default)]
        message: Option<String>,
        #[serde(default)]
        since_ms: i64,
    },
    Working {
        #[serde(default)]
        message: Option<String>,
    },
    Done {
        #[serde(default)]
        message: Option<String>,
    },
    #[default]
    Idle,
    Error {
        #[serde(default)]
        message: Option<String>,
    },
}

impl AttentionState {
    pub fn sort_bucket(&self, lifecycle: &AgentLifecycle) -> u8 {
        if !lifecycle.is_live() {
            return 5;
        }
        match self {
            AttentionState::Blocked { .. } => 0,
            AttentionState::Error { .. } => 1,
            AttentionState::Working { .. } => 2,
            AttentionState::Done { .. } => 3,
            AttentionState::Idle => 4,
        }
    }

    pub fn label(&self) -> &'static str {
        match self {
            AttentionState::Blocked { .. } => "blocked",
            AttentionState::Working { .. } => "working",
            AttentionState::Done { .. } => "done",
            AttentionState::Idle => "idle",
            AttentionState::Error { .. } => "error",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct RemoteRepo {
    pub host: String,
    pub owner: String,
    pub repo: String,
}

impl RemoteRepo {
    pub fn canonical_slug(&self) -> String {
        format!("{}/{}/{}", self.host, self.owner, self.repo)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct WorkspaceInfo {
    pub cwd: String,
    #[serde(default)]
    pub repo_root: Option<String>,
    #[serde(default)]
    pub worktree_path: Option<String>,
    #[serde(default)]
    pub git_branch: Option<String>,
    #[serde(default)]
    pub git_head_sha: Option<String>,
    #[serde(default)]
    pub commit_subject: Option<String>,
    #[serde(default)]
    pub remote_repo: Option<RemoteRepo>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LoopProgress {
    pub status: String,
    pub cycle: u32,
    pub max_cycles: u32,
    #[serde(default)]
    pub role: Option<String>,
    #[serde(default)]
    pub provider: Option<String>,
}

impl LoopProgress {
    /// The card title of a loop child: `worker: pi · 1/3`, `loop · 2/3` or `PASS · 2/3`.
    pub fn short_label(&self) -> String {
        let cycle = format!("{}/{}", self.cycle, self.max_cycles);
        if self.status != "RUNNING" {
            format!("{} · {cycle}", self.status)
        } else {
            match (self.role.as_deref(), self.provider.as_deref()) {
                (Some(role), Some(provider)) => format!("{role}: {provider} · {cycle}"),
                _ => format!("loop · {cycle}"),
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IpcOp {
    Ping,
    #[serde(rename = "orch_wake")]
    OrchWake,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IpcRequest {
    pub op: IpcOp,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loop_progress_short_label() {
        let p = |status: &str, cycle, role: Option<&str>, provider: Option<&str>| LoopProgress {
            status: status.to_string(),
            cycle,
            max_cycles: 3,
            role: role.map(str::to_string),
            provider: provider.map(str::to_string),
        };
        assert_eq!(
            p("RUNNING", 1, Some("worker"), Some("pi")).short_label(),
            "worker: pi · 1/3"
        );
        assert_eq!(p("RUNNING", 2, None, None).short_label(), "loop · 2/3");
        assert_eq!(p("PASS", 2, None, None).short_label(), "PASS · 2/3");
        assert_eq!(
            p("ESCALATE", 3, Some("worker"), Some("pi")).short_label(),
            "ESCALATE · 3/3"
        );
    }

    #[test]
    fn test_sanitize_terminal_text_strips_osc_and_csi() {
        let dirty = "Fix bug \x1b]7501;state=blocked:kind=permission\x07 and \x1b[31mred\x1b[0m\x00\x08 text";
        assert_eq!(sanitize_terminal_text(dirty), "Fix bug  and red text");
    }
}
