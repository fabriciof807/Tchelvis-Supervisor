use crate::assistant::client::{ChatMessage, ChatRole};
use crate::assistant::text::truncate_chars;
use crate::orch::store::OrchStore;
use crate::tickets::markdown::{
    materialize_ticket_file, sha256_hex, update_ticket_frontmatter_file,
};
use crate::tickets::{TicketPatch, TicketRecord, TicketStatus};
use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::Path;
use std::process::Command;
use std::str::FromStr;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum AssistantAction {
    CreateTicket {
        #[serde(default)]
        id: Option<String>,
        #[serde(default)]
        feature: String,
        title: String,
        #[serde(default)]
        status: Option<String>,
        #[serde(default)]
        blocked_by: Vec<String>,
        #[serde(default)]
        files: Vec<String>,
        #[serde(default)]
        workflow: Option<String>,
        #[serde(default)]
        gate_cmds: Vec<String>,
        #[serde(default)]
        briefing_md: String,
    },
    UpdateTicket {
        id: String,
        #[serde(default)]
        title: Option<String>,
        #[serde(default)]
        status: Option<String>,
        #[serde(default)]
        blocked_by: Option<Vec<String>>,
        #[serde(default)]
        summary_md: Option<String>,
    },
}

pub fn build_board_context(
    store: &OrchStore,
    repo_root: &Path,
    selected_ticket_id: Option<&str>,
) -> Result<String> {
    let canon_root = fs::canonicalize(repo_root).unwrap_or_else(|_| repo_root.to_path_buf());
    let root_str = canon_root.to_string_lossy().to_string();
    let mut tickets = store.list_tickets(Some(&root_str), None, None)?;
    let legacy = store.list_tickets(Some(""), None, None)?;
    for t in legacy {
        if !tickets.iter().any(|x| x.id == t.id) {
            tickets.push(t);
        }
    }
    let loops = store.list_loops()?;

    let mut out = String::new();
    out.push_str(&format!("Repository: {}\n", canon_root.display()));
    out.push_str(&format!("Tickets ({}):\n", tickets.len()));
    for t in tickets.iter().take(40) {
        let deps = if t.blocked_by.is_empty() {
            String::new()
        } else {
            format!(" blocked_by=[{}]", t.blocked_by.join(","))
        };
        let wf = t
            .workflow
            .as_deref()
            .map(|w| format!(" wf={w}"))
            .unwrap_or_default();
        let verdict = t
            .last_verdict
            .as_deref()
            .map(|v| format!(" verdict={v}"))
            .unwrap_or_default();
        out.push_str(&format!(
            "- {} [{}]{}{}{} — {}\n",
            t.id,
            t.status.as_str(),
            wf,
            deps,
            verdict,
            t.title
        ));
    }

    if !loops.is_empty() {
        out.push_str("\nRecent Loop Runs:\n");
        for r in loops.iter().rev().take(10) {
            out.push_str(&format!("- {} ({}) [{}]\n", r.run_id, r.workflow, r.status));
        }
    }

    if let Some(sel_id) = selected_ticket_id {
        if let Some(t) = tickets.iter().find(|t| t.id == sel_id) {
            out.push_str(&format!("\nSelected Ticket {}:\n", t.id));
            if !t.briefing_md.trim().is_empty() {
                out.push_str("Briefing:\n");
                out.push_str(&truncate_chars(t.briefing_md.trim(), 2000));
                out.push('\n');
            }
            if let Some(ref rid) = t.active_loop_run_id {
                if let Some(rec) = loops.iter().find(|r| r.run_id == *rid) {
                    let report_path = Path::new(&rec.dir).join("report.md");
                    if let Ok(report) = fs::read_to_string(&report_path) {
                        out.push_str("\nLoop report.md:\n");
                        out.push_str(&truncate_chars(report.trim(), 2500));
                        out.push('\n');
                    }
                }
            }
        }
    }

    if let Ok(diff_out) = Command::new("git")
        .args(["diff", "--stat", "HEAD"])
        .current_dir(&canon_root)
        .output()
    {
        if diff_out.status.success() {
            let stat = String::from_utf8_lossy(&diff_out.stdout).trim().to_string();
            if !stat.is_empty() {
                out.push_str("\nGit diff --stat HEAD:\n");
                out.push_str(&truncate_chars(&stat, 800));
                out.push('\n');
            }
        }
    }

    Ok(out)
}

pub fn parse_assistant_actions(raw: &str) -> (String, Vec<AssistantAction>) {
    let mut actions = Vec::new();
    let mut cleaned_lines = Vec::new();
    let mut in_block = false;
    let mut block_buf = String::new();

    for line in raw.lines() {
        let trimmed = line.trim();
        if !in_block && trimmed.starts_with("```tchelvis-actions") {
            in_block = true;
            block_buf.clear();
            continue;
        }
        if in_block {
            if trimmed == "```" {
                in_block = false;
                let json_str = block_buf.trim();
                if !json_str.is_empty() {
                    if let Ok(arr) = serde_json::from_str::<Vec<AssistantAction>>(json_str) {
                        actions.extend(arr);
                    } else if let Ok(single) = serde_json::from_str::<AssistantAction>(json_str) {
                        actions.push(single);
                    }
                }
            } else {
                block_buf.push_str(line);
                block_buf.push('\n');
            }
            continue;
        }
        cleaned_lines.push(line);
    }

    let cleaned = cleaned_lines.join("\n").trim().to_string();
    (cleaned, actions)
}

pub fn apply_assistant_actions(
    store: &OrchStore,
    repo_root: &Path,
    actions: &[AssistantAction],
    materialize: bool,
    now_ms: i64,
) -> Result<Vec<String>> {
    let canon_root = fs::canonicalize(repo_root).unwrap_or_else(|_| repo_root.to_path_buf());
    let repo_root_str = canon_root.to_string_lossy().to_string();
    let mut applied = Vec::new();

    for action in actions {
        match action {
            AssistantAction::CreateTicket {
                id,
                feature,
                title,
                status,
                blocked_by,
                files,
                workflow,
                gate_cmds,
                briefing_md,
            } => {
                let feat = feature.trim().to_string();
                let raw_id = id
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToString::to_string)
                    .unwrap_or_else(|| format!("t-{}", now_ms % 1_000_000));
                let full_id = if !feat.is_empty() && !raw_id.contains('/') {
                    format!("{feat}/{raw_id}")
                } else {
                    raw_id
                };
                let resolved_deps: Vec<String> = blocked_by
                    .iter()
                    .map(|d| {
                        if !feat.is_empty() && !d.contains('/') {
                            format!("{feat}/{d}")
                        } else {
                            d.clone()
                        }
                    })
                    .collect();
                let parsed_status = match status.as_deref() {
                    Some(s) => TicketStatus::from_str(s)?,
                    None => TicketStatus::Ready,
                };
                let mut record = TicketRecord {
                    id: full_id.clone(),
                    repo_root: repo_root_str.clone(),
                    feature: feat,
                    title: title.clone(),
                    status: parsed_status,
                    blocked_by: resolved_deps,
                    files: files.clone(),
                    workflow: workflow.clone(),
                    gate_cmds: gate_cmds.clone(),
                    domain: Vec::new(),
                    priority: "normal".to_string(),
                    source_path: None,
                    content_hash: None,
                    briefing_md: briefing_md.clone(),
                    active_loop_run_id: None,
                    last_cycle: None,
                    last_stage: None,
                    last_verdict: None,
                    summary_md: None,
                    worktree_path: None,
                    created_at_ms: now_ms,
                    updated_at_ms: now_ms,
                };
                if materialize {
                    let path = materialize_ticket_file(&canon_root, &record)?;
                    let raw = fs::read_to_string(&path)?;
                    record.source_path = Some(path.to_string_lossy().to_string());
                    record.content_hash = Some(sha256_hex(&raw));
                }
                store.create_ticket(&record)?;
                applied.push(format!("Created ticket {} — {}", record.id, record.title));
            }
            AssistantAction::UpdateTicket {
                id,
                title,
                status,
                blocked_by,
                summary_md,
            } => {
                let parsed_status = match status.as_deref() {
                    Some(s) => Some(TicketStatus::from_str(s)?),
                    None => None,
                };
                let patch = TicketPatch {
                    title: title.clone(),
                    status: parsed_status,
                    blocked_by: blocked_by.clone(),
                    summary_md: summary_md.clone().map(Some),
                    ..Default::default()
                };
                let updated = store.update_ticket(id, &patch, now_ms)?;
                if parsed_status.is_some_and(|s| s.is_macro_transition()) {
                    if let Some(ref src) = updated.source_path {
                        let p = Path::new(src);
                        if p.is_file() {
                            let _ = update_ticket_frontmatter_file(p, parsed_status, None);
                        }
                    }
                }
                applied.push(format!(
                    "Updated ticket {} [{}]",
                    updated.id,
                    updated.status.as_str()
                ));
            }
        }
    }

    Ok(applied)
}

const ACTION_SCHEMA_GUIDE: &str = "\
If you propose creating or updating tickets in orch.db, append a fenced ```tchelvis-actions block containing a JSON array of objects:\n\
- {\"action\":\"create_ticket\",\"id\":\"01\",\"feature\":\"feat\",\"title\":\"...\",\"status\":\"ready\",\"blocked_by\":[],\"files\":[],\"workflow\":\"worker-reviewer\",\"gate_cmds\":[],\"briefing_md\":\"...\"}\n\
- {\"action\":\"update_ticket\",\"id\":\"feat/01\",\"status\":\"done\",\"summary_md\":\"...\"}\n";

/// Max characters of conversation history sent to the model per request.
pub const MAX_HISTORY_CHARS: usize = 24_000;
/// Max number of history messages sent to the model per request.
pub const MAX_HISTORY_MSGS: usize = 40;

/// Keeps the most recent messages that fit the budget; returns them with the index in
/// `history` where the kept window starts (0 when nothing was cut). The last message is
/// always kept, truncated when it alone exceeds `max_chars`.
pub fn window_history(
    history: &[ChatMessage],
    max_chars: usize,
    max_msgs: usize,
) -> (Vec<ChatMessage>, usize) {
    let Some(last) = history.last() else {
        return (Vec::new(), 0);
    };
    let mut used = last.content.chars().count().min(max_chars);
    let mut start = history.len() - 1;
    while start > 0 && history.len() - start < max_msgs {
        let len = history[start - 1].content.chars().count();
        if used + len > max_chars {
            break;
        }
        used += len;
        start -= 1;
    }
    let mut window = history[start..].to_vec();
    if let Some(l) = window.last_mut() {
        l.content = truncate_chars(&l.content, max_chars);
    }
    (window, start)
}

pub fn build_chat_messages(
    context: &str,
    history: &[ChatMessage],
    user_input: &str,
) -> Vec<ChatMessage> {
    build_chat_messages_windowed(context, history, user_input).0
}

/// Like `build_chat_messages`, but also returns the index in `history` where the window
/// sent to the model starts, so the UI can mark older messages as not sent.
pub fn build_chat_messages_windowed(
    context: &str,
    history: &[ChatMessage],
    user_input: &str,
) -> (Vec<ChatMessage>, usize) {
    let (window, cut) = window_history(history, MAX_HISTORY_CHARS, MAX_HISTORY_MSGS);
    let mut out = vec![ChatMessage {
        role: ChatRole::System,
        content: format!(
            "You are Tchelvis Assistant, a concise technical assistant for managing tickets, DAG dependencies, and loop summaries.\n\n{ACTION_SCHEMA_GUIDE}\nCurrent Board Context:\n{context}"
        ),
    }];
    out.extend(window);
    out.push(ChatMessage {
        role: ChatRole::User,
        content: user_input.to_string(),
    });
    (out, cut)
}

pub fn build_summarize_ticket_messages(context: &str, ticket_id: &str) -> Vec<ChatMessage> {
    vec![
        ChatMessage {
            role: ChatRole::System,
            content: format!(
                "You are Tchelvis Assistant. Write a concise Markdown delivery summary for ticket `{ticket_id}` based on the board context, briefing, and loop report, and include an `update_ticket` action setting `summary_md`.\n\n{ACTION_SCHEMA_GUIDE}\nCurrent Board Context:\n{context}"
            ),
        },
        ChatMessage {
            role: ChatRole::User,
            content: format!("Summarize ticket {ticket_id} and propose an update_ticket action with summary_md."),
        },
    ]
}

pub fn build_plan_tickets_messages(context: &str, goal: &str) -> Vec<ChatMessage> {
    vec![
        ChatMessage {
            role: ChatRole::System,
            content: format!(
                "You are Tchelvis Assistant. Break the user's goal into small, vertical-slice tickets with explicit DAG dependencies (`blocked_by`) and targeted `gate_cmds`.\n\n{ACTION_SCHEMA_GUIDE}\nCurrent Board Context:\n{context}"
            ),
        },
        ChatMessage {
            role: ChatRole::User,
            content: format!("Plan tickets for this goal:\n{goal}"),
        },
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_and_applies_create_and_update_actions_with_materialization() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        fs::create_dir_all(&repo).unwrap();
        let store = OrchStore::open_in_memory().unwrap();

        let raw_response = r###"Here is the plan:

```tchelvis-actions
[
  {
    "action": "create_ticket",
    "id": "01",
    "feature": "auth",
    "title": "Add JWT middleware",
    "status": "ready",
    "blocked_by": [],
    "files": ["src/auth.rs"],
    "workflow": "implement-gate-review",
    "gate_cmds": ["cargo test auth"],
    "briefing_md": "## Goal\nValidate bearer tokens."
  },
  {
    "action": "update_ticket",
    "id": "auth/01",
    "summary_md": "Ready for implementation"
  }
]
```"###;

        let (cleaned, actions) = parse_assistant_actions(raw_response);
        assert_eq!(cleaned, "Here is the plan:");
        assert_eq!(actions.len(), 2);

        let applied = apply_assistant_actions(&store, &repo, &actions, true, 1_000).unwrap();
        assert_eq!(applied.len(), 2);

        let t = store.get_ticket("auth/01").unwrap().unwrap();
        assert_eq!(t.title, "Add JWT middleware");
        assert_eq!(t.summary_md.as_deref(), Some("Ready for implementation"));
        assert!(Path::new(t.source_path.as_deref().unwrap()).is_file());

        let ctx = build_board_context(&store, &repo, Some("auth/01")).unwrap();
        assert!(ctx.contains("auth/01"));
        assert!(ctx.contains("Validate bearer tokens."));
    }

    fn msg(role: ChatRole, text: &str) -> ChatMessage {
        ChatMessage {
            role,
            content: text.to_string(),
        }
    }

    #[test]
    fn window_history_below_limits_is_unchanged() {
        let h = vec![msg(ChatRole::User, "a"), msg(ChatRole::Assistant, "b")];
        let (w, cut) = window_history(&h, 100, 10);
        assert_eq!(w, h);
        assert_eq!(cut, 0);
        assert_eq!(window_history(&[], 100, 10), (Vec::new(), 0));
    }

    #[test]
    fn window_history_drops_oldest_whole_messages_over_char_budget() {
        let h = vec![
            msg(ChatRole::User, "aaaa"),
            msg(ChatRole::Assistant, "bbbb"),
            msg(ChatRole::User, "cccc"),
        ];
        let (w, cut) = window_history(&h, 9, 10);
        assert_eq!(cut, 1);
        assert_eq!(w, h[1..].to_vec());
    }

    #[test]
    fn window_history_limits_message_count() {
        let h: Vec<ChatMessage> = (0..5)
            .map(|i| msg(ChatRole::User, &i.to_string()))
            .collect();
        let (w, cut) = window_history(&h, 1000, 2);
        assert_eq!(cut, 3);
        assert_eq!(w, h[3..].to_vec());
    }

    #[test]
    fn window_history_keeps_and_truncates_last_message_when_alone_too_big() {
        let h = vec![
            msg(ChatRole::User, "old"),
            msg(ChatRole::User, "abcdefghij"),
        ];
        let (w, cut) = window_history(&h, 5, 10);
        assert_eq!(cut, 1);
        assert_eq!(w.len(), 1);
        assert_eq!(w[0].content, "abcd…");
    }

    #[test]
    fn build_chat_messages_applies_the_history_window() {
        let h: Vec<ChatMessage> = (0..MAX_HISTORY_MSGS + 5)
            .map(|i| msg(ChatRole::User, &i.to_string()))
            .collect();
        let (out, cut) = build_chat_messages_windowed("ctx", &h, "now");
        assert_eq!(cut, 5);
        assert_eq!(out.len(), 1 + MAX_HISTORY_MSGS + 1);
        assert_eq!(build_chat_messages("ctx", &h, "now"), out);
    }
}
