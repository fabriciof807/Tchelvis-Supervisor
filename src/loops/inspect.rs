use crate::loops::report::{format_duration_ms, sanitize_line, timeline_entries, TimelineEntry};
use crate::loops::state::{
    FailureKind, ReworkMetrics, RunState, RunStatus, StopDiagnostic, StopProcess, ToolSignal,
};
use serde::{Deserialize, Serialize};
use std::fmt::Write as _;
use std::fs;
use std::path::Path;

const ARTIFACT_EXTENSIONS: &[&str] = &[".md", ".log", ".txt", ".diff"];

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InspectFile {
    pub name: String,
    pub path: String,
    pub bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InspectLog {
    pub name: String,
    pub path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stage_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cycle: Option<u32>,
    pub bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunInspect {
    pub run_id: String,
    pub workflow: String,
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure_kind: Option<FailureKind>,
    pub current_cycle: u32,
    pub max_cycles: u32,
    pub sandbox: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_commit: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resumed_from: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub caller: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notify_state: Option<String>,
    pub run_dir: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    pub summary: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_stage: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_outcome: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop: Option<StopDiagnostic>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop_hint: Option<String>,
    pub files: Vec<String>,
    pub artifacts: Vec<InspectFile>,
    pub logs: Vec<InspectLog>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub report_path: Option<String>,
    pub executions_count: usize,
    pub resumable: bool,
    /// Whether the run paused on infra/disk trouble instead of failing an assertion.
    #[serde(default)]
    pub paused: bool,
    /// Chronological view of every stage/cycle, including timeout extensions and model changes.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub timeline: Vec<TimelineEntry>,
    /// Build-system agnostic work-redone counters persisted in `state.json`.
    #[serde(default)]
    pub rework: ReworkMetrics,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LogsJsonOutput {
    pub run_id: String,
    pub run_dir: String,
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop: Option<StopDiagnostic>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop_hint: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stage_filter: Option<String>,
    pub artifacts: Vec<InspectFile>,
    pub logs: Vec<InspectLog>,
}

fn regular_file_bytes_nofollow(path: &Path) -> Option<u64> {
    let meta = fs::symlink_metadata(path).ok()?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return None;
    }
    Some(meta.len())
}

fn is_dir_nofollow(path: &Path) -> bool {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return false;
    };
    !meta.file_type().is_symlink() && meta.is_dir()
}

pub fn scan_run_artifacts(run_dir: &Path) -> Vec<InspectFile> {
    if !is_dir_nofollow(run_dir) {
        return Vec::new();
    }
    let Ok(entries) = fs::read_dir(run_dir) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        if name == "report.md" {
            continue;
        }
        if !ARTIFACT_EXTENSIONS.iter().any(|ext| name.ends_with(ext)) {
            continue;
        }
        let path = entry.path();
        let Some(bytes) = regular_file_bytes_nofollow(&path) else {
            continue;
        };
        out.push(InspectFile {
            name,
            path: path.display().to_string(),
            bytes,
        });
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    out
}

pub fn parse_log_filename(name: &str) -> (Option<u32>, Option<String>) {
    let Some(stem) = name.strip_suffix(".log") else {
        return (None, None);
    };
    let mut parts = stem.splitn(3, '-');
    let Some(cycle_part) = parts.next() else {
        return (None, None);
    };
    let Some(seq_part) = parts.next() else {
        return (None, None);
    };
    let Some(stage_part) = parts.next() else {
        return (None, None);
    };
    let Some(cycle_digits) = cycle_part.strip_prefix('c') else {
        return (None, None);
    };
    if cycle_digits.is_empty()
        || !cycle_digits.bytes().all(|b| b.is_ascii_digit())
        || seq_part.is_empty()
        || !seq_part.bytes().all(|b| b.is_ascii_digit())
        || stage_part.is_empty()
    {
        return (None, None);
    }
    let Ok(cycle) = cycle_digits.parse::<u32>() else {
        return (None, None);
    };
    (Some(cycle), Some(stage_part.to_string()))
}

pub fn scan_run_logs(run_dir: &Path, stage_filter: Option<&str>) -> Vec<InspectLog> {
    let logs_dir = run_dir.join("logs");
    if !is_dir_nofollow(&logs_dir) {
        return Vec::new();
    }
    let Ok(entries) = fs::read_dir(&logs_dir) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        if !name.ends_with(".log") {
            continue;
        }
        let path = entry.path();
        let Some(bytes) = regular_file_bytes_nofollow(&path) else {
            continue;
        };
        let (cycle, stage_id) = parse_log_filename(&name);
        if let Some(filter) = stage_filter {
            let stage_matches = stage_id.as_deref() == Some(filter);
            if !stage_matches && !name.contains(filter) {
                continue;
            }
        }
        out.push(InspectLog {
            name,
            path: path.display().to_string(),
            stage_id,
            cycle,
            bytes,
        });
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    out
}

fn sanitize_stop_diagnostic(stop: &StopDiagnostic, extra_secrets: &[&str]) -> StopDiagnostic {
    StopDiagnostic {
        last_event: stop
            .last_event
            .as_deref()
            .map(|v| sanitize_line(v, None, extra_secrets)),
        last_output_at_ms: stop.last_output_at_ms,
        silent_ms: stop.silent_ms,
        cli_alive: stop.cli_alive,
        running_tools: stop.running_tools.as_ref().map(|tools| {
            tools
                .iter()
                .map(|t| sanitize_line(t, None, extra_secrets))
                .collect()
        }),
        processes: stop
            .processes
            .iter()
            .map(|p| StopProcess {
                name: sanitize_line(&p.name, None, extra_secrets),
                age_ms: p.age_ms,
                cpu_ms: p.cpu_ms,
                after_last_output: p.after_last_output,
            })
            .collect(),
        processes_total: stop.processes_total,
        limit: stop.limit,
        limit_secs: stop.limit_secs,
        tool_signal: stop.tool_signal.as_ref().map(|sig| ToolSignal {
            source: sig.source,
            names: sig
                .names
                .iter()
                .map(|n| sanitize_line(n, None, extra_secrets))
                .collect(),
        }),
    }
}

fn extract_last_stop(state: &RunState, extra_secrets: &[&str]) -> Option<StopDiagnostic> {
    state
        .executions
        .iter()
        .rev()
        .find_map(|exec| exec.stop.as_ref())
        .or_else(|| state.executions.last().and_then(|exec| exec.stop.as_ref()))
        .map(|stop| sanitize_stop_diagnostic(stop, extra_secrets))
}

pub fn build_run_inspect(
    state: &RunState,
    resumed_from: Option<&str>,
    run_dir: &Path,
    is_running: bool,
    caller: Option<&str>,
    notify_state: Option<&str>,
    extra_secrets: &[&str],
) -> RunInspect {
    let last_exec = state.executions.last();
    let last_stage = last_exec.map(|e| sanitize_line(&e.stage_id, None, extra_secrets));
    let last_outcome = last_exec.map(|e| sanitize_line(&e.outcome, None, extra_secrets));
    let stop = extract_last_stop(state, extra_secrets);
    let stop_hint = stop
        .as_ref()
        .map(|s| sanitize_line(&s.hint(), None, extra_secrets));
    let report_file = run_dir.join("report.md");
    let report_path = regular_file_bytes_nofollow(&report_file)
        .map(|_| sanitize_line(&report_file.display().to_string(), None, extra_secrets));

    RunInspect {
        run_id: sanitize_line(&state.run_id, None, extra_secrets),
        workflow: sanitize_line(&state.workflow, None, extra_secrets),
        status: state.status.as_str().to_string(),
        failure_kind: state.failure_kind,
        current_cycle: state.current_cycle,
        max_cycles: state.max_cycles,
        sandbox: sanitize_line(&state.sandbox, None, extra_secrets),
        branch: state
            .branch
            .as_deref()
            .map(|b| sanitize_line(b, None, extra_secrets)),
        base_commit: state
            .base_commit
            .as_deref()
            .map(|c| sanitize_line(c, None, extra_secrets)),
        resumed_from: resumed_from
            .or(state.resumed_from.as_deref())
            .map(|r| sanitize_line(r, None, extra_secrets))
            .filter(|s| !s.is_empty()),
        caller: caller
            .or_else(|| state.caller.as_ref().map(|c| c.terminal.as_str()))
            .map(|c| sanitize_line(c, None, extra_secrets))
            .filter(|s| !s.is_empty()),
        notify_state: notify_state
            .map(|n| sanitize_line(n, None, extra_secrets))
            .filter(|s| !s.is_empty()),
        run_dir: sanitize_line(&run_dir.display().to_string(), None, extra_secrets),
        reason: state
            .reason
            .as_deref()
            .map(|r| sanitize_line(r, None, extra_secrets))
            .filter(|s| !s.is_empty()),
        summary: sanitize_line(&state.summary, None, extra_secrets),
        last_stage,
        last_outcome,
        stop,
        stop_hint,
        files: state
            .files
            .iter()
            .map(|f| sanitize_line(f, None, extra_secrets))
            .collect(),
        artifacts: scan_run_artifacts(run_dir),
        logs: scan_run_logs(run_dir, None),
        report_path,
        executions_count: state.executions.len(),
        resumable: !is_running && state.status != RunStatus::Pass,
        paused: state.status == RunStatus::Paused,
        timeline: timeline_entries(state, extra_secrets),
        rework: state.rework,
    }
}

pub fn build_logs_json(
    state: Option<&RunState>,
    fallback_status: &str,
    run_id: &str,
    run_dir: &Path,
    stage_filter: Option<&str>,
    extra_secrets: &[&str],
) -> LogsJsonOutput {
    let resolved_run_id = state.map(|s| s.run_id.as_str()).unwrap_or(run_id);
    let status = state
        .map(|s| s.status.as_str().to_string())
        .unwrap_or_else(|| sanitize_line(fallback_status, None, extra_secrets));
    let reason = state
        .and_then(|s| s.reason.as_deref())
        .map(|r| sanitize_line(r, None, extra_secrets))
        .filter(|s| !s.is_empty());
    let stop = state.and_then(|s| extract_last_stop(s, extra_secrets));
    let stop_hint = stop
        .as_ref()
        .map(|s| sanitize_line(&s.hint(), None, extra_secrets));

    LogsJsonOutput {
        run_id: sanitize_line(resolved_run_id, None, extra_secrets),
        run_dir: sanitize_line(&run_dir.display().to_string(), None, extra_secrets),
        status,
        reason,
        stop,
        stop_hint,
        stage_filter: stage_filter.map(|f| sanitize_line(f, None, extra_secrets)),
        artifacts: scan_run_artifacts(run_dir),
        logs: scan_run_logs(run_dir, stage_filter),
    }
}

pub fn render_run_inspect_human(inspect: &RunInspect) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "Run: {}", inspect.run_id);
    let _ = writeln!(out, "Workflow: {}", inspect.workflow);
    let _ = writeln!(out, "Status: {}", inspect.status);
    let _ = writeln!(
        out,
        "Cycle: {}/{}",
        inspect.current_cycle, inspect.max_cycles
    );
    let _ = writeln!(out, "Sandbox: {}", inspect.sandbox);
    if let Some(branch) = &inspect.branch {
        let _ = writeln!(out, "Branch: {branch}");
    }
    if let Some(base_commit) = &inspect.base_commit {
        let _ = writeln!(out, "Base commit: {base_commit}");
    }
    if let Some(resumed_from) = &inspect.resumed_from {
        let _ = writeln!(out, "Resumed from: {resumed_from}");
    }
    let caller_display = inspect.caller.as_deref().unwrap_or("none");
    let _ = writeln!(out, "Caller: {caller_display}");
    if let Some(notify_state) = &inspect.notify_state {
        let _ = writeln!(out, "Notify: {notify_state}");
    }
    if let Some(stage) = &inspect.last_stage {
        match &inspect.last_outcome {
            Some(outcome) => {
                let _ = writeln!(out, "Last stage: {stage} ({outcome})");
            }
            None => {
                let _ = writeln!(out, "Last stage: {stage}");
            }
        }
    }
    if let Some(reason) = &inspect.reason {
        let _ = writeln!(out, "Reason: {reason}");
    }
    if let Some(failure_kind) = &inspect.failure_kind {
        let _ = writeln!(out, "Failure kind: {}", failure_kind.as_str());
    }
    if let Some(stop_hint) = &inspect.stop_hint {
        let _ = writeln!(out, "Stop hint: {stop_hint}");
    }
    if !inspect.summary.is_empty() {
        let _ = writeln!(out, "Summary: {}", inspect.summary);
    }
    let _ = writeln!(
        out,
        "Resumable: {}",
        if inspect.resumable { "yes" } else { "no" }
    );
    let _ = writeln!(out, "Directory: {}", inspect.run_dir);
    if let Some(report_path) = &inspect.report_path {
        let _ = writeln!(out, "Report: {report_path}");
    }
    let _ = writeln!(
        out,
        "Artifacts: {} | Logs: {} | Executions: {}",
        inspect.artifacts.len(),
        inspect.logs.len(),
        inspect.executions_count
    );
    if inspect.paused {
        match &inspect.reason {
            Some(reason) => {
                let _ = writeln!(out, "Paused: yes — {reason}");
            }
            None => {
                let _ = writeln!(out, "Paused: yes");
            }
        }
    }
    if !inspect.timeline.is_empty() {
        let _ = writeln!(out, "Timeline:");
        for entry in &inspect.timeline {
            let mut details = Vec::new();
            if entry.tool_extensions > 0 {
                details.push(format!("extensões +{}", entry.tool_extensions));
            }
            if let Some(from) = &entry.fallback_from {
                details.push(format!("fallback de {from}"));
            }
            if let Some(from_cycle) = entry.escalated_from_cycle {
                details.push(format!("escalate desde ciclo {from_cycle}"));
            }
            let suffix = if details.is_empty() {
                String::new()
            } else {
                format!(" [{}]", details.join("; "))
            };
            let _ = writeln!(
                out,
                "- ciclo {} · `{}` · {}:{} · {} · {}{}",
                entry.cycle_label(),
                entry.stage_id,
                entry.role,
                entry.provider_model,
                format_duration_ms(entry.duration_ms),
                entry.outcome,
                suffix
            );
        }
    }
    let rework = &inspect.rework;
    let _ = writeln!(
        out,
        "Rework: command_stage_reruns={} cache_hits={} cache_misses={} cold_builds={} cycle_retries={} resume_chain_depth={}",
        rework.command_stage_reruns,
        rework.cache_hits,
        rework.cache_misses,
        rework.cold_builds,
        rework.cycle_retries,
        rework.resume_chain_depth,
    );
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::loops::state::{
        Execution, ReworkMetrics, RunState, RunStatus, StopDiagnostic, StopLimit, StopProcess,
        ToolSignal, ToolSource, Usage, LOOP_STATE_SCHEMA_VERSION,
    };
    use std::os::unix::fs::symlink;
    use tempfile::TempDir;

    fn sample_execution(cycle: u32, stage_id: &str, outcome: &str) -> Execution {
        Execution {
            cycle,
            stage_id: stage_id.to_string(),
            role: "coder".to_string(),
            provider: None,
            model: None,
            model_source: None,
            command: None,
            fallback_from: None,
            escalated_from_cycle: None,
            started_at_ms: 1000,
            finished_at_ms: Some(2000),
            duration_ms: 1000,
            usage: Usage::default(),
            verdict: None,
            outcome: outcome.to_string(),
            error: None,
            log_file: None,
            stop: None,
            tool_silence: None,
            gate_retry: None,
            tool_extensions: None,
            confidence: None,
        }
    }

    fn sample_state(status: RunStatus) -> RunState {
        RunState {
            schema_version: LOOP_STATE_SCHEMA_VERSION,
            run_id: "run-123".to_string(),
            workflow: "default".to_string(),
            status,
            failure_kind: None,
            reason: None,
            sandbox: "workspace".to_string(),
            sandbox_exposures: Vec::new(),
            preflight: Vec::new(),
            current_cycle: 2,
            max_cycles: 5,
            branch: Some("loop/default-run-123".to_string()),
            base_commit: Some("deadbeef".to_string()),
            engine_pid: None,
            engine_start_ticks: None,
            caller: None,
            heartbeat_at_ms: 1000,
            last_activity_at_ms: 2000,
            started_at_ms: 1000,
            finished_at_ms: Some(3000),
            executions: Vec::new(),
            files: vec!["src/main.rs".to_string()],
            summary: "summary".to_string(),
            active_stage: None,
            resumed_from: None,
            routing_notices: Vec::new(),
            rework: Default::default(),
            scope_violation: None,
            rejected_trees: Vec::new(),
        }
    }

    #[test]
    fn scan_run_artifacts_and_logs_skip_symlinks_and_parse_cycle_stage() {
        let dir = TempDir::new().unwrap();
        let run_dir = dir.path();
        let logs_dir = run_dir.join("logs");
        fs::create_dir_all(&logs_dir).unwrap();

        fs::write(run_dir.join("review.md"), "review").unwrap();
        fs::write(run_dir.join("notes.txt"), "notes").unwrap();
        fs::write(run_dir.join("patch.diff"), "diff").unwrap();
        fs::write(run_dir.join("report.md"), "report").unwrap();
        fs::write(run_dir.join("state.json"), "{}").unwrap();
        let outside = dir.path().join("outside.md");
        // Put symlink target in a separate temp dir so it's not scanned as regular file
        let other_dir = TempDir::new().unwrap();
        let secret_target = other_dir.path().join("secret.md");
        fs::write(&secret_target, "secret").unwrap();
        symlink(&secret_target, run_dir.join("evil.md")).unwrap();
        let _ = outside;

        let artifacts = scan_run_artifacts(run_dir);
        let artifact_names: Vec<&str> = artifacts.iter().map(|a| a.name.as_str()).collect();
        assert_eq!(artifact_names, vec!["notes.txt", "patch.diff", "review.md"]);

        fs::write(logs_dir.join("c2-04-implement.log"), "impl").unwrap();
        fs::write(logs_dir.join("c1-03-gate-k1.log"), "gate").unwrap();
        fs::write(logs_dir.join("misc.log"), "misc").unwrap();
        symlink(&secret_target, logs_dir.join("c1-01-evil.log")).unwrap();

        let logs = scan_run_logs(run_dir, None);
        assert_eq!(logs.len(), 3);
        assert_eq!(logs[0].name, "c1-03-gate-k1.log");
        assert_eq!(logs[0].cycle, Some(1));
        assert_eq!(logs[0].stage_id.as_deref(), Some("gate-k1"));
        assert_eq!(logs[1].name, "c2-04-implement.log");
        assert_eq!(logs[1].cycle, Some(2));
        assert_eq!(logs[1].stage_id.as_deref(), Some("implement"));
        assert_eq!(logs[2].name, "misc.log");
        assert_eq!(logs[2].cycle, None);
        assert_eq!(logs[2].stage_id, None);
    }

    #[test]
    fn scan_run_logs_applies_stage_filter() {
        let dir = TempDir::new().unwrap();
        let run_dir = dir.path();
        let logs_dir = run_dir.join("logs");
        fs::create_dir_all(&logs_dir).unwrap();

        fs::write(logs_dir.join("c1-01-plan.log"), "a").unwrap();
        fs::write(logs_dir.join("c1-02-gate-k1.log"), "b").unwrap();
        fs::write(logs_dir.join("c2-03-implement.log"), "c").unwrap();

        let exact = scan_run_logs(run_dir, Some("gate-k1"));
        assert_eq!(exact.len(), 1);
        assert_eq!(exact[0].name, "c1-02-gate-k1.log");

        let substr = scan_run_logs(run_dir, Some("impl"));
        assert_eq!(substr.len(), 1);
        assert_eq!(substr[0].name, "c2-03-implement.log");
    }

    #[test]
    fn build_run_inspect_extracts_stop_diagnostic_and_redacts_secrets() {
        let dir = TempDir::new().unwrap();
        let run_dir = dir.path();
        fs::write(run_dir.join("report.md"), "# Report").unwrap();
        fs::write(run_dir.join("review.md"), "ok").unwrap();

        let mut state = sample_state(RunStatus::Escalate);
        state.failure_kind = Some(FailureKind::Stalled);
        state.reason = Some("falhou com TOKEN_SECRETO_123\nlinha2".to_string());
        state.summary = "resumo com TOKEN_SECRETO_123".to_string();
        state.files = vec!["src/TOKEN_SECRETO_123.rs".to_string()];

        let mut exec1 = sample_execution(1, "plan", "OK");
        exec1.stop = Some(StopDiagnostic {
            last_event: Some("event TOKEN_SECRETO_123".to_string()),
            last_output_at_ms: Some(1500),
            silent_ms: 60_000,
            cli_alive: true,
            running_tools: Some(vec!["bash TOKEN_SECRETO_123".to_string()]),
            processes: vec![StopProcess {
                name: "cargo TOKEN_SECRETO_123".to_string(),
                age_ms: 1000,
                cpu_ms: 10,
                after_last_output: true,
            }],
            processes_total: 1,
            limit: Some(StopLimit::ToolStall),
            limit_secs: Some(60),
            tool_signal: Some(ToolSignal {
                source: ToolSource::Processes,
                names: vec!["cargo TOKEN_SECRETO_123".to_string()],
            }),
        });
        exec1.tool_extensions = Some(1);
        exec1.fallback_from = Some("claude:haiku".to_string());
        state.executions = vec![exec1, sample_execution(2, "implement", "STALLED")];
        state.rework = ReworkMetrics {
            command_stage_reruns: 3,
            cache_hits: 4,
            cache_misses: 1,
            cold_builds: 0,
            cycle_retries: 1,
            resume_chain_depth: 2,
        };

        let inspect = build_run_inspect(
            &state,
            Some("parent-001"),
            run_dir,
            false,
            Some("25769803802"),
            Some("pending"),
            &["TOKEN_SECRETO_123"],
        );

        assert_eq!(inspect.status, "ESCALATE");
        assert_eq!(inspect.failure_kind, Some(FailureKind::Stalled));
        assert_eq!(inspect.resumed_from.as_deref(), Some("parent-001"));
        assert_eq!(inspect.caller.as_deref(), Some("25769803802"));
        assert_eq!(inspect.notify_state.as_deref(), Some("pending"));
        assert_eq!(inspect.last_stage.as_deref(), Some("implement"));
        assert_eq!(inspect.last_outcome.as_deref(), Some("STALLED"));
        assert_eq!(inspect.executions_count, 2);
        assert!(inspect.resumable);
        assert!(inspect.report_path.is_some());
        assert_eq!(
            inspect.reason.as_deref(),
            Some("falhou com [REDACTED] linha2")
        );
        assert_eq!(inspect.summary, "resumo com [REDACTED]");
        assert_eq!(inspect.files, vec!["src/[REDACTED].rs"]);

        let stop = inspect.stop.as_ref().expect("stop diagnostic expected");
        assert_eq!(stop.last_event.as_deref(), Some("event [REDACTED]"));
        assert_eq!(
            stop.running_tools.as_ref().unwrap(),
            &vec!["bash [REDACTED]".to_string()]
        );
        let hint = inspect.stop_hint.as_deref().unwrap();
        assert!(hint.contains("[REDACTED]"));
        assert!(!hint.contains("TOKEN_SECRETO_123"));

        let human = render_run_inspect_human(&inspect);
        assert!(human.contains("Failure kind: stalled"));
        assert!(human.contains("Caller: 25769803802"));
        assert!(human.contains("Notify: pending"));
        assert!(human.contains("Reason: falhou com [REDACTED] linha2"));
        assert!(human.contains("Stop hint:"));
        assert!(human.contains("Artifacts: 1 | Logs: 0 | Executions: 2"));
        assert!(human.contains("Timeline:"), "{human}");
        assert!(human.contains("extensões +1"), "{human}");
        assert!(human.contains("fallback de claude:haiku"), "{human}");
        assert!(human.contains("Rework: command_stage_reruns=3"), "{human}");
        assert_eq!(inspect.timeline.len(), 2);
        assert_eq!(inspect.timeline[0].stage_id, "plan");
        assert_eq!(inspect.rework.cache_hits, 4);

        let no_caller = build_run_inspect(&state, None, run_dir, false, None, Some("none"), &[]);
        assert_eq!(no_caller.caller, None);
        assert_eq!(no_caller.notify_state.as_deref(), Some("none"));
        let human_no_caller = render_run_inspect_human(&no_caller);
        assert!(human_no_caller.contains("Caller: none"));
        assert!(human_no_caller.contains("Notify: none"));
    }

    #[test]
    fn inspect_marks_paused_runs_and_keeps_the_timeline() {
        let dir = TempDir::new().unwrap();
        let mut state = sample_state(RunStatus::Paused);
        state.failure_kind = Some(FailureKind::Infra);
        state.reason = Some("disco cheio".to_string());
        state.executions.push(sample_execution(1, "gate", "FAIL"));
        state.executions[0].tool_extensions = Some(2);

        let inspect = build_run_inspect(&state, None, dir.path(), false, None, None, &[]);
        assert!(inspect.paused);
        assert_eq!(inspect.timeline.len(), 1);
        assert_eq!(inspect.timeline[0].tool_extensions, 2);
        let human = render_run_inspect_human(&inspect);
        assert!(human.contains("Paused: yes — disco cheio"), "{human}");
        assert!(human.contains("Timeline:"), "{human}");
        assert!(human.contains("extensões +2"), "{human}");
    }

    #[test]
    fn build_logs_json_works_with_and_without_state() {
        let dir = TempDir::new().unwrap();
        let run_dir = dir.path();
        let logs_dir = run_dir.join("logs");
        fs::create_dir_all(&logs_dir).unwrap();
        fs::write(logs_dir.join("c1-01-plan.log"), "plan").unwrap();
        fs::write(logs_dir.join("c1-02-implement.log"), "impl").unwrap();
        fs::write(run_dir.join("review.md"), "rev").unwrap();

        let without_state = build_logs_json(
            None,
            "ERROR",
            "run-missing",
            run_dir,
            Some("implement"),
            &[],
        );
        assert_eq!(without_state.run_id, "run-missing");
        assert_eq!(without_state.status, "ERROR");
        assert_eq!(without_state.stage_filter.as_deref(), Some("implement"));
        assert!(without_state.stop.is_none());
        assert!(without_state.stop_hint.is_none());
        assert_eq!(without_state.artifacts.len(), 1);
        assert_eq!(without_state.logs.len(), 1);
        assert_eq!(without_state.logs[0].name, "c1-02-implement.log");

        let mut state = sample_state(RunStatus::Error);
        state.reason = Some("erro SECRET_XYZ".to_string());
        let mut exec = sample_execution(1, "implement", "STALLED");
        exec.stop = Some(StopDiagnostic {
            last_event: None,
            last_output_at_ms: None,
            silent_ms: 30_000,
            cli_alive: false,
            running_tools: None,
            processes: Vec::new(),
            processes_total: 0,
            limit: Some(StopLimit::Stall),
            limit_secs: Some(30),
            tool_signal: None,
        });
        state.executions.push(exec);

        let with_state = build_logs_json(
            Some(&state),
            "IGNORED",
            "ignored-id",
            run_dir,
            None,
            &["SECRET_XYZ"],
        );
        assert_eq!(with_state.run_id, "run-123");
        assert_eq!(with_state.status, "ERROR");
        assert_eq!(with_state.reason.as_deref(), Some("erro [REDACTED]"));
        assert!(with_state.stop.is_some());
        assert_eq!(
            with_state.stop_hint.as_deref(),
            Some("o CLI não emitiu nenhum evento")
        );
        assert_eq!(with_state.logs.len(), 2);
    }
}
