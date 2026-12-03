use crate::herdr::HcTerminal;
use crate::model::{
    sanitize_terminal_text, AgentKind, AgentRow, AttentionState, CorrelatedContext,
    CorrelationTier, ProvenanceEdge,
};
pub use crate::git::{
    normalize_remote_url, parse_git_config_remote, resolve_git_head_file, resolve_git_workspace,
};
use regex::Regex;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::LazyLock;

pub const TECHNICAL_PREFIX_DENYLIST: [&str; 11] = [
    "UTF", "SHA", "ISO", "RFC", "CVE", "HTTP", "TLS", "SSH", "OSC", "PR", "MR",
];

static TICKET_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\b([A-Z][A-Z0-9_]{1,9})-(\d+)\b").expect("valid ticket regex"));

static SLACK_URL_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"https://([a-zA-Z0-9\-_]+)\.slack\.com/archives/([A-Z0-9]+)/p(\d{10,})")
        .expect("valid slack url regex")
});

/// Classify `AgentKind` from explicit `cockpit.agent` label or foreground/launch process names.
pub fn classify_agent_kind(term: &HcTerminal) -> AgentKind {
    crate::agents::classify_agent_kind(term)
}

/// Returns `true` if the terminal should be included in the fleet view (`include_all` bypasses the plain-shell exclusion filter).
pub fn should_include_terminal(term: &HcTerminal, include_all: bool) -> bool {
    if include_all {
        return true;
    }
    if term.loop_run_id().is_some() {
        return !term.is_attach_client();
    }
    if term.state != "finished" && term.is_plain_shell_foreground() {
        return [
            "cockpit.issue",
            "cockpit.pr",
            "cockpit.slack",
            "cockpit.runbook",
            "cockpit.orch.role",
            "cockpit.orch.run",
        ]
        .iter()
        .any(|k| term.labels.get(*k).is_some_and(|v| !v.trim().is_empty()));
    }
    let kind = classify_agent_kind(term);
    if kind != AgentKind::PlainShell {
        return true;
    }
    if term.labels.iter().any(|(k, v)| {
        if !k.starts_with("cockpit.") || v.trim().is_empty() {
            return false;
        }
        if kind == AgentKind::PlainShell {
            let ignored = matches!(
                k.as_str(),
                "cockpit.state"
                    | "cockpit.kind"
                    | "cockpit.msg"
                    | "cockpit.supervisor_state"
                    | "cockpit.supervisor_decision"
            ) || (k == "cockpit.agent" && v.trim().eq_ignore_ascii_case("shell"));
            return !ignored;
        }
        true
    }) {
        return true;
    }
    if let Some(st) = &term.status {
        let state = st.state.trim().to_ascii_lowercase();
        let active_state = matches!(state.as_str(), "working" | "blocked" | "done" | "error");
        let non_shell_app = st.app.as_deref().map(str::trim).is_some_and(|app| {
            !app.is_empty()
                && !crate::agents::is_plain_shell(app)
                && !crate::agents::is_supervisor_program(app)
        });
        if active_state && non_shell_app {
            return true;
        }
    }
    false
}

/// Extracts candidate ticket keys (`PROJ-123`) excluding `TECHNICAL_PREFIX_DENYLIST`.
pub fn extract_ticket_keys(text: &str) -> Vec<String> {
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    for cap in TICKET_RE.captures_iter(text) {
        let prefix = &cap[1];
        if TECHNICAL_PREFIX_DENYLIST.contains(&prefix) {
            continue;
        }
        let full = cap[0].to_string();
        if seen.insert(full.clone()) {
            out.push(full);
        }
    }
    out
}

/// Extracts explicit Slack thread URLs from labels or PR descriptions.
pub fn extract_slack_urls(text: &str) -> Vec<(String, String, String, String)> {
    let mut out = Vec::new();
    let mut seen = BTreeSet::new();
    for cap in SLACK_URL_RE.captures_iter(text) {
        let full = cap[0].to_string();
        if seen.insert(full.clone()) {
            let workspace = cap[1].to_string();
            let channel = cap[2].to_string();
            let raw_ts = &cap[3];
            let formatted_ts = if raw_ts.len() > 6 {
                let split_at = raw_ts.len() - 6;
                format!("{}.{}", &raw_ts[..split_at], &raw_ts[split_at..])
            } else {
                raw_ts.to_string()
            };
            out.push((workspace, channel, formatted_ts, full));
        }
    }
    out
}

pub fn build_initial_agent_row(
    term: &HcTerminal,
    attention_state: AttentionState,
    blocked_children: Vec<String>,
    _now_sec: i64,
) -> AgentRow {
    let agent_kind = classify_agent_kind(term);
    let workspace = resolve_git_workspace(&term.effective_cwd());
    let mut provenance = Vec::new();
    let mut context = CorrelatedContext::default();
    let mut tier = CorrelationTier::LocalOnly;

    // 1. Check explicit cockpit.* labels (Tier 1: Exact)
    if let Some(issue_lbl) = term
        .labels
        .get("cockpit.issue")
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
    {
        context
            .candidate_issues
            .push(sanitize_terminal_text(issue_lbl));
        tier = CorrelationTier::Exact;
        provenance.push(ProvenanceEdge {
            source: "hc_label:cockpit.issue".into(),
            target: sanitize_terminal_text(issue_lbl),
            confidence: CorrelationTier::Exact,
            detail: "Explicit terminal label override".into(),
        });
    }

    if let Some(pr_lbl) = term
        .labels
        .get("cockpit.pr")
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
    {
        tier = CorrelationTier::Exact;
        provenance.push(ProvenanceEdge {
            source: "hc_label:cockpit.pr".into(),
            target: sanitize_terminal_text(pr_lbl),
            confidence: CorrelationTier::Exact,
            detail: "Explicit PR label override".into(),
        });
    }

    if let Some(slack_lbl) = term
        .labels
        .get("cockpit.slack")
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
    {
        tier = CorrelationTier::Exact;
        provenance.push(ProvenanceEdge {
            source: "hc_label:cockpit.slack".into(),
            target: sanitize_terminal_text(slack_lbl),
            confidence: CorrelationTier::Exact,
            detail: "Explicit Slack thread label".into(),
        });
    }

    // 2. Branch & title ticket extraction (Tier 2: Inferred) if no explicit issue label
    if context.candidate_issues.is_empty() {
        let mut inferred_keys = Vec::new();
        if let Some(branch) = &workspace.git_branch {
            for k in extract_ticket_keys(branch) {
                provenance.push(ProvenanceEdge {
                    source: "git_branch".into(),
                    target: k.clone(),
                    confidence: CorrelationTier::Inferred,
                    detail: format!("Extracted from branch '{branch}'"),
                });
                inferred_keys.push(k);
            }
        }
        if let Some(subj) = &workspace.commit_subject {
            for k in extract_ticket_keys(subj) {
                if !inferred_keys.contains(&k) {
                    provenance.push(ProvenanceEdge {
                        source: "commit_subject".into(),
                        target: k.clone(),
                        confidence: CorrelationTier::Inferred,
                        detail: "Extracted from HEAD commit subject".into(),
                    });
                    inferred_keys.push(k);
                }
            }
        }
        if let Some(name) = &term.name {
            for k in extract_ticket_keys(name) {
                if !inferred_keys.contains(&k) {
                    provenance.push(ProvenanceEdge {
                        source: "terminal_name".into(),
                        target: k.clone(),
                        confidence: CorrelationTier::Inferred,
                        detail: format!("Extracted from terminal name '{name}'"),
                    });
                    inferred_keys.push(k);
                }
            }
        }

        if inferred_keys.len() > 1 {
            let distinct_projects: BTreeSet<&str> = inferred_keys
                .iter()
                .filter_map(|k| k.split('-').next())
                .collect();
            if distinct_projects.len() > 1 && tier != CorrelationTier::Exact {
                tier = CorrelationTier::Ambiguous;
            } else if tier == CorrelationTier::LocalOnly {
                tier = CorrelationTier::Inferred;
            }
        } else if !inferred_keys.is_empty() && tier == CorrelationTier::LocalOnly {
            tier = CorrelationTier::Inferred;
        }
        context.candidate_issues = inferred_keys;
    }

    // 3. Non-default branch on remote repo qualifies for PR lookup
    if tier == CorrelationTier::LocalOnly {
        if let (Some(branch), Some(_remote)) = (&workspace.git_branch, &workspace.remote_repo) {
            if !matches!(branch.as_str(), "main" | "master" | "trunk" | "develop") {
                provenance.push(ProvenanceEdge {
                    source: "git_worktree".into(),
                    target: branch.clone(),
                    confidence: CorrelationTier::Inferred,
                    detail: "Active feature branch in git worktree".into(),
                });
            }
        }
    }

    let prompt_destructive = match &attention_state {
        AttentionState::Blocked { message, .. } => {
            let msg = message.as_deref().unwrap_or("");
            crate::supervisor::guardrails::detect_destructive(msg, "").is_some()
                || crate::supervisor::guardrails::contains_forbidden_payload(msg).is_some()
        }
        _ => false,
    };

    AgentRow {
        address: sanitize_terminal_text(&term.address),
        name: sanitize_terminal_text(&term.display_name()),
        parent: term
            .parent
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .map(sanitize_terminal_text)
            .or_else(|| {
                term.labels
                    .get("cockpit.parent")
                    .filter(|s| !s.trim().is_empty())
                    .map(|s| sanitize_terminal_text(s))
            }),
        agent_kind,
        lifecycle: term.lifecycle(),
        attention_state,
        prompt_destructive,
        blocked_children,
        active_children: Vec::new(),
        loop_progress: None,
        turn: term.turn,
        reported: term.reported,
        labels: term.labels.clone(),
        workspace,
        correlation_tier: tier,
        provenance,
        context,
        updated_at: term
            .status_ms
            .or(term.finished_ms)
            .or(term.created_ms)
            .map(|ms| ms / 1000)
            .unwrap_or(0),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_ticket_extraction_denylist_filters_utf_sha_osc() {
        let branch = "feat/ENG-42-fix-UTF-8-and-SHA-256-and-OSC-7501-PR-99";
        let keys = extract_ticket_keys(branch);
        assert_eq!(keys, vec!["ENG-42".to_string()]);
    }

    #[test]
    fn test_should_include_terminal_filters_idle_or_reported_plain_shells() {
        use crate::herdr::HcStatus;

        let reported_zsh = HcTerminal {
            address: "t1".into(),
            name: Some("zsh".into()),
            state: "live".into(),
            reported: true,
            argv: vec!["/bin/zsh".into()],
            status: Some(HcStatus {
                state: "idle".into(),
                app: Some("zsh".into()),
                ..Default::default()
            }),
            ..Default::default()
        };
        assert!(!should_include_terminal(&reported_zsh, false));
        assert!(should_include_terminal(&reported_zsh, true));

        let working_non_shell_app = HcTerminal {
            address: "t2".into(),
            name: Some("zsh".into()),
            state: "live".into(),
            argv: vec!["/bin/zsh".into()],
            status: Some(HcStatus {
                state: "working".into(),
                app: Some("my-custom-agent".into()),
                ..Default::default()
            }),
            ..Default::default()
        };
        assert!(should_include_terminal(&working_non_shell_app, false));
    }

    #[test]
    fn test_should_include_terminal_filters_plain_shell_with_stale_agent_labels() {
        use crate::herdr::HcForeground;

        let mut labels = BTreeMap::new();
        labels.insert("cockpit.agent".into(), "pi".into());
        labels.insert("cockpit.state".into(), "working".into());
        let term = HcTerminal {
            address: "t7".into(),
            name: Some("π - cockpit".into()),
            state: "live".into(),
            foreground: Some(HcForeground {
                name: Some("zsh".into()),
                argv: vec!["/usr/bin/zsh".into()],
                ..Default::default()
            }),
            status: None,
            labels,
            ..Default::default()
        };
        assert_eq!(classify_agent_kind(&term), AgentKind::PlainShell);
        assert!(!should_include_terminal(&term, false));
        assert!(should_include_terminal(&term, true));
    }

    #[test]
    fn classifies_antigravity_by_status_app() {
        use crate::herdr::{HcForeground, HcStatus};

        let term = HcTerminal {
            address: "t20".into(),
            state: "live".into(),
            foreground: Some(HcForeground {
                name: Some("zsh".into()),
                argv: vec!["/bin/zsh".into()],
                ..Default::default()
            }),
            status: Some(HcStatus {
                state: "working".into(),
                app: Some("antigravity".into()),
                ..Default::default()
            }),
            ..Default::default()
        };
        assert_eq!(classify_agent_kind(&term), AgentKind::Antigravity);
        assert!(should_include_terminal(&term, false));
    }

    #[test]
    fn classifies_agy_by_foreground() {
        use crate::herdr::HcForeground;

        let term = HcTerminal {
            address: "t21".into(),
            state: "live".into(),
            foreground: Some(HcForeground {
                name: Some("agy".into()),
                argv: vec!["/usr/local/bin/agy".into()],
                ..Default::default()
            }),
            ..Default::default()
        };
        assert_eq!(classify_agent_kind(&term), AgentKind::Antigravity);
        assert!(should_include_terminal(&term, false));
    }

    #[test]
    fn test_should_include_orchestrated_plain_shell_and_parent_fallback() {
        use crate::herdr::HcForeground;

        let mut labels = BTreeMap::new();
        labels.insert("cockpit.orch.role".into(), "worker".into());
        labels.insert("cockpit.orch.run".into(), "run_01".into());
        labels.insert("cockpit.parent".into(), "t1".into());
        let term = HcTerminal {
            address: "t30".into(),
            state: "live".into(),
            foreground: Some(HcForeground {
                name: Some("zsh".into()),
                argv: vec!["/bin/zsh".into()],
                ..Default::default()
            }),
            labels,
            ..Default::default()
        };
        assert!(should_include_terminal(&term, false));
        let row = build_initial_agent_row(&term, AttentionState::Idle, Vec::new(), 1_000);
        assert_eq!(row.parent.as_deref(), Some("t1"));
        assert!(row.active_children.is_empty());
    }

    #[test]
    fn test_loop_run_terminal_included_as_working_with_run_id_and_attach_excluded() {
        use crate::herdr::HcForeground;

        let run_id = "20261124-193000-cafe";
        let mut labels = BTreeMap::new();
        labels.insert("cockpit.loop_run".into(), run_id.into());

        // Live loop terminal without explicit status and even without terminal name yet
        let loop_term = HcTerminal {
            address: "t40".into(),
            name: None,
            state: "live".into(),
            argv: vec![
                "/usr/local/bin/tchelvis".into(),
                "loop".into(),
                "engine".into(),
                run_id.into(),
            ],
            foreground: Some(HcForeground {
                name: Some("tchelvis".into()),
                argv: vec![
                    "tchelvis".into(),
                    "loop".into(),
                    "engine".into(),
                    run_id.into(),
                ],
                ..Default::default()
            }),
            labels: labels.clone(),
            ..Default::default()
        };
        assert!(should_include_terminal(&loop_term, false));
        let att = loop_term.raw_attention_state(1_000);
        assert!(
            matches!(att, AttentionState::Working { .. }),
            "expected Working attention for live loop_run terminal, got {att:?}"
        );
        let row = build_initial_agent_row(&loop_term, att, Vec::new(), 1_000);
        assert!(
            row.name.contains(run_id),
            "expected RUN_ID in row.name, got {:?}",
            row.name
        );

        // Attach client must remain excluded even if it carries cockpit.loop_run
        let attach_term = HcTerminal {
            address: "t41".into(),
            name: Some("t40".into()),
            state: "live".into(),
            argv: vec!["hc".into(), "attach".into(), "t40".into()],
            foreground: Some(HcForeground {
                name: Some("hc".into()),
                argv: vec!["hc".into(), "attach".into(), "t40".into()],
                ..Default::default()
            }),
            labels,
            ..Default::default()
        };
        assert!(!should_include_terminal(&attach_term, false));
        assert!(matches!(
            attach_term.raw_attention_state(1_000),
            AttentionState::Idle
        ));
    }

    #[test]
    fn test_build_initial_agent_row_updated_at_deterministic_without_timestamps() {
        let term = HcTerminal {
            address: "t-no-ts".into(),
            status_ms: None,
            finished_ms: None,
            created_ms: None,
            ..Default::default()
        };
        let row_early = build_initial_agent_row(&term, AttentionState::Idle, Vec::new(), 1_000);
        let row_later = build_initial_agent_row(&term, AttentionState::Idle, Vec::new(), 9_999);
        assert_eq!(row_early.updated_at, 0);
        assert_eq!(row_later.updated_at, 0);
    }
}
