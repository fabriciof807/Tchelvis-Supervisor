pub mod cli;
pub mod lint;
pub mod markdown;

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::str::FromStr;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TicketStatus {
    Backlog,
    Ready,
    Running,
    NeedsDecision,
    Merged,
    Done,
    Failed,
    Cancelled,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TicketBoardColumn {
    InProgress,
    ReadyOrBlocked,
    Backlog,
    Done,
}

impl TicketStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Backlog => "backlog",
            Self::Ready => "ready",
            Self::Running => "running",
            Self::NeedsDecision => "needs_decision",
            Self::Merged => "merged",
            Self::Done => "done",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }

    pub fn is_complete(&self) -> bool {
        matches!(self, Self::Merged | Self::Done)
    }

    pub fn is_terminal(&self) -> bool {
        matches!(self, Self::Merged | Self::Done | Self::Cancelled)
    }

    pub fn is_macro_transition(&self) -> bool {
        matches!(
            self,
            Self::NeedsDecision | Self::Merged | Self::Done | Self::Failed | Self::Cancelled
        )
    }

    pub fn board_column(&self) -> TicketBoardColumn {
        match self {
            Self::Running => TicketBoardColumn::InProgress,
            Self::Ready | Self::NeedsDecision | Self::Failed => TicketBoardColumn::ReadyOrBlocked,
            Self::Backlog => TicketBoardColumn::Backlog,
            Self::Merged | Self::Done | Self::Cancelled => TicketBoardColumn::Done,
        }
    }
}

impl fmt::Display for TicketStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for TicketStatus {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let norm = s.trim().to_ascii_lowercase();
        match norm.as_str() {
            "backlog" => Ok(Self::Backlog),
            "ready" | "open" => Ok(Self::Ready),
            "running" | "in-progress" | "in_progress" => Ok(Self::Running),
            "needs_decision" | "needs-decision" | "blocked" => Ok(Self::NeedsDecision),
            "merged" => Ok(Self::Merged),
            "done" => Ok(Self::Done),
            "failed" => Ok(Self::Failed),
            "cancelled" | "canceled" => Ok(Self::Cancelled),
            _ => anyhow::bail!(
                "invalid ticket status '{}' (expected backlog, ready, running, needs_decision, merged, done, failed, or cancelled)",
                s
            ),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TicketRecord {
    pub id: String,
    pub repo_root: String,
    pub feature: String,
    pub title: String,
    pub status: TicketStatus,
    pub blocked_by: Vec<String>,
    pub files: Vec<String>,
    pub workflow: Option<String>,
    pub gate_cmds: Vec<String>,
    #[serde(default)]
    pub domain: Vec<String>,
    pub priority: String,
    pub source_path: Option<String>,
    pub content_hash: Option<String>,
    pub briefing_md: String,
    pub active_loop_run_id: Option<String>,
    pub last_cycle: Option<u32>,
    pub last_stage: Option<String>,
    pub last_verdict: Option<String>,
    pub summary_md: Option<String>,
    pub worktree_path: Option<String>,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
}

#[derive(Debug, Clone, Default)]
pub struct TicketPatch {
    pub title: Option<String>,
    pub status: Option<TicketStatus>,
    pub blocked_by: Option<Vec<String>>,
    pub files: Option<Vec<String>>,
    pub workflow: Option<Option<String>>,
    pub gate_cmds: Option<Vec<String>>,
    pub domain: Option<Vec<String>>,
    pub priority: Option<String>,
    pub source_path: Option<Option<String>>,
    pub content_hash: Option<Option<String>>,
    pub briefing_md: Option<String>,
    pub active_loop_run_id: Option<Option<String>>,
    pub summary_md: Option<Option<String>>,
    pub worktree_path: Option<Option<String>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TicketSyncAction {
    Created,
    Updated,
    Unchanged,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TicketSyncReport {
    pub created: usize,
    pub updated: usize,
    pub unchanged: usize,
    pub warnings: Vec<String>,
    pub migrated_legacy: usize,
}

pub fn unmet_dependencies(
    ticket: &TicketRecord,
    by_id: &BTreeMap<String, TicketRecord>,
) -> Vec<String> {
    ticket
        .blocked_by
        .iter()
        .filter(|dep_id| {
            !by_id
                .get(dep_id.as_str())
                .is_some_and(|dep| dep.status.is_complete())
        })
        .cloned()
        .collect()
}

pub fn is_ticket_unblocked(ticket: &TicketRecord, by_id: &BTreeMap<String, TicketRecord>) -> bool {
    unmet_dependencies(ticket, by_id).is_empty()
}

/// Returns any dependency cycles found in `tickets` as lists of ticket IDs.
pub fn detect_ticket_cycles(tickets: &[TicketRecord]) -> Vec<Vec<String>> {
    let by_id: BTreeMap<&str, &TicketRecord> = tickets.iter().map(|t| (t.id.as_str(), t)).collect();
    let mut state: BTreeMap<&str, u8> = BTreeMap::new(); // 0 = unvisited, 1 = visiting, 2 = done
    let mut stack: Vec<String> = Vec::new();
    let mut cycles: Vec<Vec<String>> = Vec::new();
    let mut seen_cycles: BTreeSet<Vec<String>> = BTreeSet::new();

    fn dfs<'a>(
        node: &'a str,
        by_id: &BTreeMap<&'a str, &'a TicketRecord>,
        state: &mut BTreeMap<&'a str, u8>,
        stack: &mut Vec<String>,
        cycles: &mut Vec<Vec<String>>,
        seen_cycles: &mut BTreeSet<Vec<String>>,
    ) {
        state.insert(node, 1);
        stack.push(node.to_string());

        if let Some(ticket) = by_id.get(node) {
            for dep in &ticket.blocked_by {
                let dep_str = dep.as_str();
                if !by_id.contains_key(dep_str) {
                    continue;
                }
                match state.get(dep_str).copied().unwrap_or(0) {
                    0 => dfs(dep_str, by_id, state, stack, cycles, seen_cycles),
                    1 => {
                        if let Some(pos) = stack.iter().position(|x| x == dep_str) {
                            let mut cycle = stack[pos..].to_vec();
                            cycle.push(dep_str.to_string());
                            if seen_cycles.insert(cycle.clone()) {
                                cycles.push(cycle);
                            }
                        }
                    }
                    _ => {}
                }
            }
        }

        stack.pop();
        state.insert(node, 2);
    }

    for ticket in tickets {
        let id = ticket.id.as_str();
        if state.get(id).copied().unwrap_or(0) == 0 {
            dfs(
                id,
                &by_id,
                &mut state,
                &mut stack,
                &mut cycles,
                &mut seen_cycles,
            );
        }
    }

    cycles
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stub_ticket(id: &str, status: TicketStatus, blocked_by: Vec<&str>) -> TicketRecord {
        TicketRecord {
            id: id.to_string(),
            repo_root: "/repo".to_string(),
            feature: "f".to_string(),
            title: id.to_string(),
            status,
            blocked_by: blocked_by.into_iter().map(String::from).collect(),
            files: vec![],
            workflow: None,
            gate_cmds: vec![],
            domain: vec![],
            priority: "normal".to_string(),
            source_path: None,
            content_hash: None,
            briefing_md: String::new(),
            active_loop_run_id: None,
            last_cycle: None,
            last_stage: None,
            last_verdict: None,
            summary_md: None,
            worktree_path: None,
            created_at_ms: 0,
            updated_at_ms: 0,
        }
    }

    #[test]
    fn dag_helpers_detect_unblocked_and_cycles() {
        let t1 = stub_ticket("f/01", TicketStatus::Merged, vec![]);
        let t2 = stub_ticket("f/02", TicketStatus::Ready, vec!["f/01"]);
        let t3 = stub_ticket("f/03", TicketStatus::Ready, vec!["f/02"]);
        let map: BTreeMap<String, TicketRecord> = [t1, t2, t3]
            .into_iter()
            .map(|t| (t.id.clone(), t))
            .collect();

        assert!(is_ticket_unblocked(&map["f/02"], &map));
        assert!(!is_ticket_unblocked(&map["f/03"], &map));
        assert_eq!(unmet_dependencies(&map["f/03"], &map), vec!["f/02"]);
        assert!(detect_ticket_cycles(&map.values().cloned().collect::<Vec<_>>()).is_empty());

        let c1 = stub_ticket("a", TicketStatus::Ready, vec!["b"]);
        let c2 = stub_ticket("b", TicketStatus::Ready, vec!["a"]);
        let cycles = detect_ticket_cycles(&[c1, c2]);
        assert_eq!(cycles.len(), 1);
    }
}
