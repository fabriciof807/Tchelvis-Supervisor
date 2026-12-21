//! Evidence-based model routing.
//!
//! Auto-demotion is opt-in and conservative: it only counts failures recorded in `orch.db`,
//! ignores infrastructure/cancellation failures, and only moves to a model the user already
//! approved in the stage's `fallback` list. It never invents a provider/model.

use crate::loops::config::RoutingConfig;
use crate::loops::infra;
use crate::loops::state::{Execution, FailureKind};
use crate::loops::workflow::{ModelChoice, Workflow};
use crate::orch::store::{OrchStore, StageExecutionHistoryRecord};
use crate::tickets::TicketRecord;
use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Minimum number of `PASS` runs in `worker-reviewer` before the advisory suggestion fires.
pub const SUGGESTION_MIN_PASSES: usize = 3;
/// A ticket is considered small when it declares at most this many files.
pub const SUGGESTION_MAX_FILES: usize = 3;

/// Visible warning emitted when a stage's primary model is demoted for the next run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoutingNotice {
    pub stage_id: String,
    pub from: String,
    pub to: String,
    pub consecutive_failures: u32,
    pub window_hours: u32,
}

impl RoutingNotice {
    pub fn message(&self) -> String {
        format!(
            "etapa '{}': modelo primário '{}' rebaixado para '{}' após {} falhas consecutivas não-infra em {}h",
            self.stage_id, self.from, self.to, self.consecutive_failures, self.window_hours
        )
    }
}

/// Classifies one persisted stage execution. Infrastructure and cancellation are separated so
/// routing can ignore them without treating them as model quality signals.
pub fn failure_kind_for_execution(
    exec: &Execution,
    run_failure_kind: Option<FailureKind>,
) -> Option<FailureKind> {
    if matches!(
        exec.outcome.as_str(),
        "OK" | "PASS" | "RUNNING" | "SKIPPED" | "ESCALATE"
    ) {
        return None;
    }
    if exec.outcome == "CANCELLED" {
        return Some(FailureKind::Cancelled);
    }
    if let Some(err) = exec.error.as_deref() {
        if infra::classify_error(err, exec.provider).is_some() {
            return Some(FailureKind::Infra);
        }
    }
    match exec.outcome.as_str() {
        "SCOPE_VIOLATION" => return Some(FailureKind::ScopeViolation),
        "STALLED" => return Some(FailureKind::Stalled),
        "TIMEOUT" | "MAX_DURATION" => return Some(FailureKind::ModelTimeout),
        "RETRY" | "MALFORMED_VERDICT" => return Some(FailureKind::ReviewRejected),
        "NO_PROGRESS" => return Some(FailureKind::NoProgress),
        "BUDGET_EXCEEDED" => return Some(FailureKind::BudgetExceeded),
        _ => {}
    }
    if let Some(kind) = run_failure_kind {
        return Some(kind);
    }
    Some(FailureKind::GateFailed)
}

fn failure_kind_from_db(raw: Option<&str>) -> Option<FailureKind> {
    raw.and_then(FailureKind::from_db_str)
}

fn is_success(record: &StageExecutionHistoryRecord) -> bool {
    matches!(record.outcome.as_str(), "OK" | "PASS")
}

/// Counts consecutive non-infra/non-cancelled failures for one `(stage, provider, model)`.
/// Rows are expected newest first; a success resets the streak and rows older than the window
/// stop the walk. Infra/cancelled/budget rows are ignored entirely.
fn consecutive_non_infra_failures(records: &[&StageExecutionHistoryRecord], cutoff_ms: i64) -> u32 {
    let mut count = 0u32;
    for rec in records {
        let at = rec.finished_at_ms.unwrap_or(rec.started_at_ms);
        if at < cutoff_ms {
            break;
        }
        if matches!(rec.outcome.as_str(), "SKIPPED" | "ESCALATE") {
            continue;
        }
        if is_success(rec) {
            break;
        }
        match failure_kind_from_db(rec.failure_kind.as_deref()) {
            Some(FailureKind::Infra | FailureKind::Cancelled | FailureKind::BudgetExceeded) => {
                continue
            }
            Some(_) => count = count.saturating_add(1),
            None => {
                // Legacy rows have no `failure_kind`; only outcomes clearly outside infra count.
                if matches!(rec.outcome.as_str(), "CANCELLED" | "BUDGET_EXCEEDED") {
                    continue;
                }
                count = count.saturating_add(1);
            }
        }
    }
    count
}

/// Applies the opt-in demotion policy to every LLM stage of `workflow`.
///
/// A stage is demoted only when its primary model has at least `consecutive_failures`
/// consecutive non-infra failures within `window_hours` and it declares a `fallback` list.
/// The first approved fallback becomes the new primary and is removed from the fallback list.
pub fn apply_auto_demote(
    workflow: &mut Workflow,
    policy: &RoutingConfig,
    store: &OrchStore,
    project_root: &str,
    now_ms: i64,
) -> Result<Vec<RoutingNotice>> {
    if !policy.auto_demote {
        return Ok(Vec::new());
    }
    let history = store.list_stage_executions_for_project(Some(project_root))?;
    let mut by_stage: BTreeMap<(String, String, String), Vec<&StageExecutionHistoryRecord>> =
        BTreeMap::new();
    for record in &history {
        let Some(provider) = record.provider.as_deref() else {
            continue;
        };
        let key = (
            record.stage_id.clone(),
            provider.to_string(),
            record.model.clone().unwrap_or_default(),
        );
        by_stage.entry(key).or_default().push(record);
    }

    let cutoff_ms = now_ms.saturating_sub(i64::from(policy.window_hours) * 3_600_000);
    let mut notices = Vec::new();
    for stage in &mut workflow.stages {
        if stage.is_command() {
            continue;
        }
        let Some(provider) = stage.provider else {
            continue;
        };
        let model = stage.model.clone().unwrap_or_default();
        let Some(records) = by_stage.get(&(stage.id.clone(), provider.as_str().to_string(), model))
        else {
            continue;
        };
        let failures = consecutive_non_infra_failures(records, cutoff_ms);
        if failures < policy.consecutive_failures {
            continue;
        }
        let Some(next) = stage.fallback.first().cloned() else {
            continue;
        };
        let from = ModelChoice {
            provider,
            model: stage.model.clone(),
        };
        notices.push(RoutingNotice {
            stage_id: stage.id.clone(),
            from: from.display(),
            to: next.display(),
            consecutive_failures: failures,
            window_hours: policy.window_hours,
        });
        stage.provider = Some(next.provider);
        stage.model = next.model;
        stage.fallback.remove(0);
    }
    Ok(notices)
}

fn count_worker_reviewer_passes(store: &OrchStore, project_root: &str) -> Result<usize> {
    let history = store.list_loop_run_histories()?;
    Ok(history
        .iter()
        .filter(|run| run.project_root.as_deref() == Some(project_root))
        .filter(|run| run.workflow == "worker-reviewer")
        .filter(|run| run.status == "PASS")
        .count())
}

/// Advisory workflow suggestion for `ticket lint`/`ticket sync`.
///
/// When a ticket declares `planner-worker-reviewer` but is small (few `files:`) and the project
/// already has a solid `worker-reviewer` `PASS` history, returns a warning string. It never
/// changes the ticket; the caller decides how to present it.
pub fn suggest_workflow_for_ticket(
    ticket: &TicketRecord,
    store: &OrchStore,
    project_root: &str,
) -> Result<Option<String>> {
    if ticket.workflow.as_deref() != Some("planner-worker-reviewer") {
        return Ok(None);
    }
    if ticket.files.len() > SUGGESTION_MAX_FILES {
        return Ok(None);
    }
    let passes = count_worker_reviewer_passes(store, project_root)?;
    if passes < SUGGESTION_MIN_PASSES {
        return Ok(None);
    }
    Ok(Some(format!(
        "ticket '{}' declara 'planner-worker-reviewer' com apenas {} arquivo(s); o projeto já tem {passes} PASS em 'worker-reviewer' — considere simplificar o workflow",
        ticket.id,
        ticket.files.len()
    )))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::loops::workflow::{parse_workflow, RoleDefaults};
    use crate::orch::store::{
        LoopRunHistoryRecord, LoopStageExecutionRecord, StageExecutionHistoryRecord,
    };
    use crate::tickets::{TicketRecord, TicketStatus};

    fn workflow(ladder: &str) -> Workflow {
        let raw = format!(
            r#"name = "wf"
[[stages]]
id = "implement"
role = "worker"
provider = "claude"
model = "sonnet"
{ladder}
edits = true
next = "review"
[[stages]]
id = "review"
role = "reviewer"
provider = "claude"
model = "sonnet"
writes = "review.md"
verdict_gate = true
on_pass = "done"
on_retry = "implement"
"#
        );
        parse_workflow(&raw, &RoleDefaults::new()).unwrap()
    }

    fn store_with_failures(
        project_root: &str,
        execution_failure_kinds: &[(i64, &str)],
    ) -> OrchStore {
        let store = OrchStore::open_in_memory().unwrap();
        let mut history = LoopRunHistoryRecord::empty("run-1");
        history.project_root = Some(project_root.to_string());
        history.workflow = "wf".to_string();
        history.status = "ERROR".to_string();
        history.duration_ms = 1_000;
        history.current_cycle = 3;
        store.record_loop_run_history(&history).unwrap();
        let executions: Vec<LoopStageExecutionRecord> = execution_failure_kinds
            .iter()
            .enumerate()
            .map(
                |(seq, (finished_at_ms, failure_kind))| LoopStageExecutionRecord {
                    run_id: "run-1".to_string(),
                    seq: seq as i64,
                    cycle: 1,
                    gate_retry: None,
                    stage_id: "implement".to_string(),
                    role: "worker".to_string(),
                    provider: Some("claude".to_string()),
                    model: Some("sonnet".to_string()),
                    outcome: "ERROR".to_string(),
                    verdict: None,
                    stop_kind: None,
                    failure_kind: Some((*failure_kind).to_string()),
                    fallback_from: None,
                    escalated_from_cycle: None,
                    turns: None,
                    input_tokens: None,
                    output_tokens: None,
                    cache_read_tokens: None,
                    cost_usd: Some(0.01),
                    duration_ms: 100,
                    started_at_ms: *finished_at_ms - 100,
                    finished_at_ms: Some(*finished_at_ms),
                },
            )
            .collect();
        store
            .replace_loop_stage_executions("run-1", &executions)
            .unwrap();
        store
    }

    fn policy() -> RoutingConfig {
        RoutingConfig {
            auto_demote: true,
            consecutive_failures: 3,
            window_hours: 24,
        }
    }

    #[test]
    fn auto_demote_moves_to_the_first_approved_fallback_and_ignores_infra() {
        let now = 1_000_000_000_000;
        let mut wf = workflow("fallback = [\"agy:gemini\", \"opencode\"]");
        let store = store_with_failures(
            "/repo",
            &[
                (now - 1_000, "gate_failed"),
                (now - 2_000, "infra"),
                (now - 3_000, "gate_failed"),
                (now - 4_000, "cancelled"),
                (now - 5_000, "gate_failed"),
            ],
        );
        let notices = apply_auto_demote(&mut wf, &policy(), &store, "/repo", now).unwrap();
        assert_eq!(notices.len(), 1);
        assert_eq!(notices[0].stage_id, "implement");
        assert_eq!(notices[0].from, "claude:sonnet");
        assert_eq!(notices[0].to, "agy:gemini");
        assert_eq!(notices[0].consecutive_failures, 3);
        assert_eq!(
            wf.stages[0].provider,
            Some(crate::loops::workflow::Provider::Agy)
        );
        assert_eq!(wf.stages[0].model.as_deref(), Some("gemini"));
        assert_eq!(wf.stages[0].fallback.len(), 1);
        assert_eq!(wf.stages[0].fallback[0].display(), "opencode");
    }

    #[test]
    fn auto_demote_does_not_count_infra_or_cancelled() {
        let now = 1_000_000_000_000;
        let mut wf = workflow("fallback = [\"agy:gemini\"]");
        let store = store_with_failures(
            "/repo",
            &[
                (now - 1_000, "infra"),
                (now - 2_000, "gate_failed"),
                (now - 3_000, "cancelled"),
                (now - 4_000, "gate_failed"),
            ],
        );
        let notices = apply_auto_demote(&mut wf, &policy(), &store, "/repo", now).unwrap();
        assert!(notices.is_empty());
        assert_eq!(
            wf.stages[0].provider,
            Some(crate::loops::workflow::Provider::Claude)
        );
        assert_eq!(wf.stages[0].model.as_deref(), Some("sonnet"));
    }

    #[test]
    fn auto_demote_without_fallback_keeps_primary() {
        let now = 1_000_000_000_000;
        let mut wf = workflow("");
        let store = store_with_failures(
            "/repo",
            &[
                (now - 1_000, "gate_failed"),
                (now - 2_000, "gate_failed"),
                (now - 3_000, "gate_failed"),
            ],
        );
        let notices = apply_auto_demote(&mut wf, &policy(), &store, "/repo", now).unwrap();
        assert!(notices.is_empty());
        assert_eq!(
            wf.stages[0].provider,
            Some(crate::loops::workflow::Provider::Claude)
        );
        assert_eq!(wf.stages[0].model.as_deref(), Some("sonnet"));
    }

    #[test]
    fn auto_demote_is_opt_in() {
        let now = 1_000_000_000_000;
        let mut wf = workflow("fallback = [\"agy:gemini\"]");
        let store = store_with_failures(
            "/repo",
            &[
                (now - 1_000, "gate_failed"),
                (now - 2_000, "gate_failed"),
                (now - 3_000, "gate_failed"),
            ],
        );
        let mut disabled = policy();
        disabled.auto_demote = false;
        let notices = apply_auto_demote(&mut wf, &disabled, &store, "/repo", now).unwrap();
        assert!(notices.is_empty());
        assert_eq!(
            wf.stages[0].provider,
            Some(crate::loops::workflow::Provider::Claude)
        );
    }

    fn ticket(workflow: Option<&str>, files: &[&str]) -> TicketRecord {
        TicketRecord {
            id: "t-1".to_string(),
            repo_root: "/repo".to_string(),
            feature: "feat".to_string(),
            title: "t".to_string(),
            status: TicketStatus::Ready,
            blocked_by: Vec::new(),
            files: files.iter().map(|s| (*s).to_string()).collect(),
            workflow: workflow.map(str::to_string),
            gate_cmds: Vec::new(),
            domain: Vec::new(),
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
            created_at_ms: 1,
            updated_at_ms: 1,
        }
    }

    fn store_with_passes(passes: usize) -> OrchStore {
        let store = OrchStore::open_in_memory().unwrap();
        for idx in 0..passes {
            let mut history = LoopRunHistoryRecord::empty(format!("run-{idx}"));
            history.project_root = Some("/repo".to_string());
            history.workflow = "worker-reviewer".to_string();
            history.status = "PASS".to_string();
            store.record_loop_run_history(&history).unwrap();
        }
        store
    }

    #[test]
    fn suggest_workflow_warns_for_small_ticket_with_worker_reviewer_history() {
        let store = store_with_passes(SUGGESTION_MIN_PASSES);
        let small = ticket(Some("planner-worker-reviewer"), &["src/a.rs"]);
        let warning = suggest_workflow_for_ticket(&small, &store, "/repo")
            .unwrap()
            .expect("should warn");
        assert!(warning.contains("planner-worker-reviewer"), "{warning}");
        assert!(warning.contains("worker-reviewer"), "{warning}");

        let large = ticket(Some("planner-worker-reviewer"), &["a", "b", "c", "d"]);
        assert!(suggest_workflow_for_ticket(&large, &store, "/repo")
            .unwrap()
            .is_none());
        let other = ticket(Some("worker-reviewer"), &["src/a.rs"]);
        assert!(suggest_workflow_for_ticket(&other, &store, "/repo")
            .unwrap()
            .is_none());
        let no_history = store_with_passes(SUGGESTION_MIN_PASSES - 1);
        assert!(suggest_workflow_for_ticket(&small, &no_history, "/repo")
            .unwrap()
            .is_none());
    }

    #[test]
    fn failure_kind_for_execution_separates_infra_and_cancel() {
        use crate::loops::state::Execution;
        let mut exec = Execution {
            cycle: 1,
            stage_id: "implement".to_string(),
            role: "worker".to_string(),
            provider: Some(crate::loops::workflow::Provider::Claude),
            model: Some("sonnet".to_string()),
            model_source: None,
            command: None,
            fallback_from: None,
            escalated_from_cycle: None,
            started_at_ms: 1,
            finished_at_ms: Some(2),
            duration_ms: 1,
            usage: Default::default(),
            verdict: None,
            outcome: "ERROR".to_string(),
            error: Some("no space left on device".to_string()),
            log_file: None,
            stop: None,
            tool_silence: None,
            tool_extensions: None,
            confidence: None,
            gate_retry: None,
        };
        assert_eq!(
            failure_kind_for_execution(&exec, None),
            Some(FailureKind::Infra)
        );
        exec.error = None;
        exec.outcome = "CANCELLED".to_string();
        assert_eq!(
            failure_kind_for_execution(&exec, None),
            Some(FailureKind::Cancelled)
        );
    }

    #[test]
    fn stage_execution_history_query_joins_project_root() {
        let store = store_with_failures("/repo", &[(2_000, "gate_failed")]);
        let rows: Vec<StageExecutionHistoryRecord> = store
            .list_stage_executions_for_project(Some("/repo"))
            .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].project_root.as_deref(), Some("/repo"));
        assert_eq!(rows[0].failure_kind.as_deref(), Some("gate_failed"));
        assert!(store
            .list_stage_executions_for_project(Some("/other"))
            .unwrap()
            .is_empty());
    }
    fn routing_exec(outcome: &str, verdict: Option<crate::loops::verdict::Verdict>) -> Execution {
        Execution {
            cycle: 1,
            stage_id: "review".to_string(),
            role: "reviewer".to_string(),
            provider: Some(crate::loops::workflow::Provider::Claude),
            model: Some("sonnet".to_string()),
            model_source: None,
            command: None,
            fallback_from: None,
            escalated_from_cycle: None,
            started_at_ms: 1,
            finished_at_ms: Some(2),
            duration_ms: 1,
            usage: Default::default(),
            verdict,
            outcome: outcome.to_string(),
            error: Some("no space left on device".to_string()),
            log_file: None,
            stop: None,
            tool_silence: None,
            tool_extensions: None,
            confidence: None,
            gate_retry: None,
        }
    }

    #[test]
    fn routing_treats_skipped_and_escalate_as_neutral_without_auto_demoting() {
        let skipped = routing_exec("SKIPPED", None);
        let escalated = routing_exec("ESCALATE", Some(crate::loops::verdict::Verdict::Escalate));
        assert_eq!(failure_kind_for_execution(&skipped, None), None);
        assert_eq!(
            failure_kind_for_execution(&escalated, Some(FailureKind::GateFailed)),
            None
        );

        let records = [
            StageExecutionHistoryRecord {
                project_root: Some("/repo".to_string()),
                stage_id: "review".to_string(),
                provider: Some("claude".to_string()),
                model: Some("sonnet".to_string()),
                outcome: "ERROR".to_string(),
                failure_kind: Some("review_rejected".to_string()),
                finished_at_ms: Some(5_000),
                started_at_ms: 4_900,
            },
            StageExecutionHistoryRecord {
                project_root: Some("/repo".to_string()),
                stage_id: "review".to_string(),
                provider: Some("claude".to_string()),
                model: Some("sonnet".to_string()),
                outcome: "SKIPPED".to_string(),
                failure_kind: None,
                finished_at_ms: Some(4_000),
                started_at_ms: 3_900,
            },
            StageExecutionHistoryRecord {
                project_root: Some("/repo".to_string()),
                stage_id: "review".to_string(),
                provider: Some("claude".to_string()),
                model: Some("sonnet".to_string()),
                outcome: "ESCALATE".to_string(),
                failure_kind: None,
                finished_at_ms: Some(3_000),
                started_at_ms: 2_900,
            },
            StageExecutionHistoryRecord {
                project_root: Some("/repo".to_string()),
                stage_id: "review".to_string(),
                provider: Some("claude".to_string()),
                model: Some("sonnet".to_string()),
                outcome: "ERROR".to_string(),
                failure_kind: Some("review_rejected".to_string()),
                finished_at_ms: Some(2_000),
                started_at_ms: 1_900,
            },
        ];
        let refs: Vec<&StageExecutionHistoryRecord> = records.iter().collect();
        assert_eq!(consecutive_non_infra_failures(&refs, 1_000), 2);

        let now = 10_000_000;
        let mut wf = workflow("fallback = [\"agy:gemini\"]");
        let store = OrchStore::open_in_memory().unwrap();
        let mut history = LoopRunHistoryRecord::empty("run-neutral");
        history.project_root = Some("/repo".to_string());
        history.workflow = "wf".to_string();
        history.status = "ERROR".to_string();
        history.duration_ms = 1_000;
        history.current_cycle = 3;
        store.record_loop_run_history(&history).unwrap();
        let rows: Vec<LoopStageExecutionRecord> = [
            (now - 1_000, "ERROR", Some("review_rejected")),
            (now - 2_000, "SKIPPED", None),
            (now - 3_000, "ESCALATE", None),
            (now - 4_000, "ERROR", Some("review_rejected")),
            (now - 5_000, "ERROR", Some("review_rejected")),
        ]
        .iter()
        .enumerate()
        .map(|(seq, (at, outcome, kind))| LoopStageExecutionRecord {
            run_id: "run-neutral".to_string(),
            seq: seq as i64,
            cycle: 1,
            gate_retry: None,
            stage_id: "implement".to_string(),
            role: "worker".to_string(),
            provider: Some("claude".to_string()),
            model: Some("sonnet".to_string()),
            outcome: (*outcome).to_string(),
            verdict: None,
            stop_kind: None,
            failure_kind: kind.map(str::to_string),
            fallback_from: None,
            escalated_from_cycle: None,
            turns: None,
            input_tokens: None,
            output_tokens: None,
            cache_read_tokens: None,
            cost_usd: Some(0.01),
            duration_ms: 100,
            started_at_ms: at - 100,
            finished_at_ms: Some(*at),
        })
        .collect();
        store
            .replace_loop_stage_executions("run-neutral", &rows)
            .unwrap();
        let notices = apply_auto_demote(&mut wf, &policy(), &store, "/repo", now).unwrap();
        assert_eq!(notices.len(), 1);
        assert_eq!(notices[0].consecutive_failures, 3);
    }

    #[test]
    fn no_progress_counts_for_auto_demote_while_budget_exceeded_is_ignored() {
        let mut no_prog = Execution {
            cycle: 1,
            stage_id: "implement".to_string(),
            role: "worker".to_string(),
            provider: Some(crate::loops::workflow::Provider::Claude),
            model: Some("sonnet".to_string()),
            model_source: None,
            command: None,
            fallback_from: None,
            escalated_from_cycle: None,
            started_at_ms: 1,
            finished_at_ms: Some(2),
            duration_ms: 1,
            usage: Default::default(),
            verdict: None,
            outcome: "NO_PROGRESS".to_string(),
            error: None,
            log_file: None,
            stop: None,
            tool_silence: None,
            tool_extensions: None,
            confidence: None,
            gate_retry: None,
        };
        assert_eq!(
            failure_kind_for_execution(&no_prog, None),
            Some(FailureKind::NoProgress)
        );
        no_prog.outcome = "BUDGET_EXCEEDED".to_string();
        assert_eq!(
            failure_kind_for_execution(&no_prog, None),
            Some(FailureKind::BudgetExceeded)
        );

        let store = OrchStore::open_in_memory().unwrap();
        let now = 50_000_000i64;
        let mut history = LoopRunHistoryRecord::empty("run-guardrails");
        history.project_root = Some("/repo".to_string());
        history.workflow = "wf".to_string();
        history.status = "ESCALATE".to_string();
        history.duration_ms = 1_000;
        history.current_cycle = 3;
        store.record_loop_run_history(&history).unwrap();
        let mut wf = workflow(r#"fallback = ["claude:opus"]"#);
        let rows: Vec<LoopStageExecutionRecord> = [
            (now - 1_000, "NO_PROGRESS", Some("no_progress")),
            (now - 2_000, "BUDGET_EXCEEDED", Some("budget_exceeded")),
            (now - 3_000, "BUDGET_EXCEEDED", None), // legacy row without failure_kind
            (now - 4_000, "NO_PROGRESS", Some("no_progress")),
            (now - 5_000, "NO_PROGRESS", Some("no_progress")),
        ]
        .iter()
        .enumerate()
        .map(|(seq, (at, outcome, kind))| LoopStageExecutionRecord {
            run_id: "run-guardrails".to_string(),
            seq: seq as i64,
            cycle: 1,
            gate_retry: None,
            stage_id: "implement".to_string(),
            role: "worker".to_string(),
            provider: Some("claude".to_string()),
            model: Some("sonnet".to_string()),
            outcome: (*outcome).to_string(),
            verdict: None,
            stop_kind: None,
            failure_kind: kind.map(str::to_string),
            fallback_from: None,
            escalated_from_cycle: None,
            turns: None,
            input_tokens: None,
            output_tokens: None,
            cache_read_tokens: None,
            cost_usd: Some(0.01),
            duration_ms: 100,
            started_at_ms: at - 100,
            finished_at_ms: Some(*at),
        })
        .collect();
        store
            .replace_loop_stage_executions("run-guardrails", &rows)
            .unwrap();
        let notices = apply_auto_demote(&mut wf, &policy(), &store, "/repo", now).unwrap();
        assert_eq!(notices.len(), 1);
        assert_eq!(notices[0].consecutive_failures, 3);

        // Only BUDGET_EXCEEDED rows must never trigger auto_demote.
        let mut wf2 = workflow(r#"fallback = ["claude:opus"]"#);
        let budget_only: Vec<LoopStageExecutionRecord> = (0..4)
            .map(|seq| LoopStageExecutionRecord {
                run_id: "run-budget-only".to_string(),
                seq,
                cycle: 1,
                gate_retry: None,
                stage_id: "implement".to_string(),
                role: "worker".to_string(),
                provider: Some("claude".to_string()),
                model: Some("sonnet".to_string()),
                outcome: "BUDGET_EXCEEDED".to_string(),
                verdict: None,
                stop_kind: None,
                failure_kind: Some("budget_exceeded".to_string()),
                fallback_from: None,
                escalated_from_cycle: None,
                turns: None,
                input_tokens: None,
                output_tokens: None,
                cache_read_tokens: None,
                cost_usd: Some(0.50),
                duration_ms: 100,
                started_at_ms: now - (seq + 1) * 1_000,
                finished_at_ms: Some(now - seq * 1_000),
            })
            .collect();
        let store2 = OrchStore::open_in_memory().unwrap();
        let mut history2 = LoopRunHistoryRecord::empty("run-budget-only");
        history2.project_root = Some("/repo".to_string());
        history2.workflow = "wf".to_string();
        history2.status = "ESCALATE".to_string();
        history2.duration_ms = 1_000;
        history2.current_cycle = 1;
        store2.record_loop_run_history(&history2).unwrap();
        store2
            .replace_loop_stage_executions("run-budget-only", &budget_only)
            .unwrap();
        let notices2 = apply_auto_demote(&mut wf2, &policy(), &store2, "/repo", now).unwrap();
        assert!(notices2.is_empty(), "{notices2:?}");
    }
}
