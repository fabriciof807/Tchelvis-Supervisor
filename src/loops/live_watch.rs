//! Live view of a running loop: the active stage, the detected tool, the time budget and the
//! last lines of the stage log. It only reads `state.json`, `frozen.json` and the stage log, so
//! watching never alters the engine's state.

use crate::loops::config::DEFAULT_WARN_STALL_SECS;
use crate::loops::engine::ExecutionMode;
use crate::loops::inspect::parse_log_filename;
use crate::loops::process::{process_matches_start_ticks, snapshot_process_tree};
use crate::loops::report::{format_duration_ms, sanitize_line};
use crate::loops::state::{load_state, RunState, RunStatus};
use crate::loops::workflow::{effective_warn_stall_secs, Workflow};
use anyhow::{Context, Result};
use serde::Deserialize;
use std::fmt::Write as _;
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub const DEFAULT_POLL_INTERVAL_MS: u64 = 1_000;
pub const DEFAULT_TAIL_LINES: usize = 12;
pub const MAX_TAIL_BYTES: u64 = 64 * 1024;
const MAX_TOOL_NAMES: usize = 10;

/// The subset of `frozen.json` the watch needs. Unknown fields are ignored on purpose.
#[derive(Debug, Clone, Deserialize)]
pub struct WatchRunConfig {
    pub workflow: Workflow,
    #[serde(default)]
    pub warn_stall_secs: Option<u64>,
    #[serde(default)]
    pub execution_mode: ExecutionMode,
    #[serde(default)]
    pub expected_build_secs: Option<u64>,
    pub workspace: WatchWorkspace,
}

#[derive(Debug, Clone, Deserialize)]
pub struct WatchWorkspace {
    pub workspace_path: PathBuf,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WatchOptions {
    pub poll_interval: Duration,
    pub tail_lines: usize,
    /// Stop after this many renders even if the run is still running (tests/diagnostics).
    pub max_polls: Option<usize>,
}

impl Default for WatchOptions {
    fn default() -> Self {
        Self {
            poll_interval: Duration::from_millis(DEFAULT_POLL_INTERVAL_MS),
            tail_lines: DEFAULT_TAIL_LINES,
            max_polls: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LiveSnapshot {
    pub run_id: String,
    pub status: RunStatus,
    pub failure_kind: Option<String>,
    pub cycle: u32,
    pub max_cycles: u32,
    pub stage_id: Option<String>,
    pub role: Option<String>,
    pub provider: Option<String>,
    pub model: Option<String>,
    pub mode: String,
    pub running_tools: Vec<String>,
    pub elapsed_ms: Option<u64>,
    pub heartbeat_age_ms: Option<u64>,
    pub idle_ms: Option<u64>,
    pub warn_stall_ms: Option<u64>,
    pub model_timeout_ms: Option<u64>,
    pub tool_timeout_cap_ms: Option<u64>,
    pub extensions_granted: u32,
    pub recent_lines: Vec<String>,
}

impl LiveSnapshot {
    pub fn is_final(&self) -> bool {
        self.status.is_final()
    }
}

pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX) as i64)
        .unwrap_or(0)
}

/// Reads `frozen.json`; a run can be inspected after its directory was cleaned, so this is
/// best effort and the watch degrades to the data available in `state.json`.
pub fn load_watch_config(run_dir: &Path) -> Result<Option<WatchRunConfig>> {
    let path = run_dir.join("frozen.json");
    let meta = match fs::symlink_metadata(&path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err).with_context(|| format!("falha ao ler {}", path.display())),
    };
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Ok(None);
    }
    let raw =
        fs::read_to_string(&path).with_context(|| format!("falha ao ler {}", path.display()))?;
    let config = serde_json::from_str(&raw)
        .with_context(|| format!("frozen.json inválido em {}", path.display()))?;
    Ok(Some(config))
}

fn sanitize_tool(raw: &str) -> Option<String> {
    let clean = sanitize_line(raw, Some(64), &[]);
    (!clean.is_empty() && clean != "tchelvis").then_some(clean)
}

/// Tools that the structured interactive protocol announced as open in the log tail.
pub fn tools_from_log_lines(lines: &[String]) -> Vec<String> {
    let mut open: Vec<String> = Vec::new();
    for line in lines {
        if let Some(name) = line.split("[tool] início:").nth(1) {
            if let Some(name) = sanitize_tool(name) {
                if !open.iter().any(|existing| existing == &name) {
                    open.push(name);
                }
            }
        } else if let Some(name) = line.split("[tool] fim:").nth(1) {
            if let Some(name) = sanitize_tool(name) {
                open.retain(|existing| existing != &name);
            }
        }
    }
    open
}

/// Merges stream evidence with the live process tree under the engine.
pub fn merge_tools(detected: Vec<String>, log_lines: &[String]) -> Vec<String> {
    let from_log = tools_from_log_lines(log_lines);
    let mut out: Vec<String> = Vec::new();
    for name in from_log.iter().chain(detected.iter()) {
        if let Some(name) = sanitize_tool(name) {
            if !out.iter().any(|existing| existing == &name) {
                out.push(name);
            }
            if out.len() >= MAX_TOOL_NAMES {
                break;
            }
        }
    }
    out
}

/// Best-effort `/proc` view of the tools the engine currently has open. Only a running run is
/// probed, and the engine PID must still be the same process (never a reused PID).
pub fn detect_running_tools(state: &RunState, config: Option<&WatchRunConfig>) -> Vec<String> {
    if state.status != RunStatus::Running {
        return Vec::new();
    }
    let (Some(pid), Some(config)) = (state.engine_pid, config) else {
        return Vec::new();
    };
    if !process_matches_start_ticks(pid as i32, state.engine_start_ticks) {
        return Vec::new();
    }
    let processes = snapshot_process_tree(pid as i32, &config.workspace.workspace_path);
    let mut names: Vec<String> = Vec::new();
    for process in processes {
        if let Some(name) = sanitize_tool(&process.name) {
            if !names.iter().any(|existing| existing == &name) {
                names.push(name);
            }
        }
        if names.len() >= MAX_TOOL_NAMES {
            break;
        }
    }
    names
}

fn stage_model(config: &WatchRunConfig, state: &RunState, stage_id: &str) -> Option<String> {
    state
        .executions
        .iter()
        .rev()
        .find(|exec| exec.stage_id == stage_id && exec.provider.is_some())
        .and_then(|exec| exec.model.clone())
        .or_else(|| {
            config
                .workflow
                .stages
                .iter()
                .find(|stage| stage.id == stage_id)
                .and_then(|stage| stage.model.clone())
        })
}

/// Builds the deterministic part of the watch. The caller supplies the process/log probes so
/// the snapshot itself can be tested without a running engine.
pub fn snapshot(
    state: &RunState,
    config: Option<&WatchRunConfig>,
    now_ms: i64,
    running_tools: Vec<String>,
    recent_lines: Vec<String>,
) -> LiveSnapshot {
    let active = state
        .active_stage
        .as_ref()
        .filter(|_| state.status == RunStatus::Running);
    let stage_id = active.map(|stage| stage.stage_id.clone());
    let role = active.map(|stage| stage.role.clone());
    let provider = active.and_then(|stage| stage.provider.map(|p| p.as_str().to_string()));
    let model = stage_id
        .as_deref()
        .zip(config)
        .and_then(|(stage, config)| stage_model(config, state, stage));
    let mode = config
        .map(|config| config.execution_mode.as_str().to_string())
        .unwrap_or_else(|| ExecutionMode::Headless.as_str().to_string());

    let timeouts = stage_id.as_deref().zip(config).map(|(stage, config)| {
        config
            .workflow
            .effective_stage_timeouts(stage, config.expected_build_secs)
    });
    let elapsed_ms = active.map(|stage| now_ms.saturating_sub(stage.started_at_ms).max(0) as u64);
    let heartbeat_age_ms = (state.heartbeat_at_ms > 0)
        .then(|| now_ms.saturating_sub(state.heartbeat_at_ms).max(0) as u64);
    let idle_ms = active
        .filter(|_| state.last_activity_at_ms > 0)
        .map(|_| now_ms.saturating_sub(state.last_activity_at_ms).max(0) as u64);
    let warn_stall_ms = config
        .map(|config| {
            config
                .warn_stall_secs
                .unwrap_or_else(|| {
                    effective_warn_stall_secs(&config.workflow, DEFAULT_WARN_STALL_SECS)
                })
                .saturating_mul(1000)
        })
        .filter(|&ms| ms > 0);
    let model_timeout_ms = timeouts.map(|budget| budget.model_timeout_secs.saturating_mul(1000));
    let tool_timeout_cap_ms =
        timeouts.map(|budget| budget.tool_timeout_cap_secs.saturating_mul(1000));
    let extensions_granted = match (elapsed_ms, timeouts) {
        (Some(elapsed), Some(budget)) => {
            let model_ms = budget.model_timeout_secs.saturating_mul(1000);
            if elapsed > model_ms {
                let slice_ms = budget.tool_extension_slice_secs.max(1).saturating_mul(1000);
                u32::try_from(elapsed.saturating_sub(model_ms) / slice_ms).unwrap_or(u32::MAX)
            } else {
                0
            }
        }
        _ => 0,
    };

    // A finished run must not report a tool as still running, neither from `/proc` nor from the
    // last `[tool] início:` lines the stage left in its log.
    let mut tools = if state.status == RunStatus::Running {
        merge_tools(running_tools, &recent_lines)
    } else {
        Vec::new()
    };
    tools.sort();

    LiveSnapshot {
        run_id: state.run_id.clone(),
        status: state.status,
        failure_kind: state.failure_kind.map(|kind| kind.as_str().to_string()),
        cycle: state.current_cycle,
        max_cycles: state.max_cycles,
        stage_id,
        role,
        provider,
        model,
        mode,
        running_tools: tools,
        elapsed_ms,
        heartbeat_age_ms,
        idle_ms,
        warn_stall_ms,
        model_timeout_ms,
        tool_timeout_cap_ms,
        extensions_granted,
        recent_lines,
    }
}

fn format_budget(value: Option<u64>) -> String {
    value
        .map(format_duration_ms)
        .unwrap_or_else(|| "N/A".to_string())
}

pub fn render_snapshot(snapshot: &LiveSnapshot, extra_secrets: &[&str]) -> String {
    let mut out = String::new();
    let run_id = sanitize_line(&snapshot.run_id, None, extra_secrets);
    let _ = writeln!(out, "Run: {run_id}");
    let _ = writeln!(
        out,
        "Status: {} | Ciclo {}/{}",
        snapshot.status, snapshot.cycle, snapshot.max_cycles
    );
    let stage = snapshot
        .stage_id
        .as_deref()
        .map(|stage| sanitize_line(stage, None, extra_secrets))
        .unwrap_or_else(|| "(nenhuma etapa ativa)".to_string());
    let role = snapshot
        .role
        .as_deref()
        .map(|role| sanitize_line(role, None, extra_secrets))
        .unwrap_or_else(|| "-".to_string());
    let provider = snapshot.provider.as_deref().unwrap_or("command");
    let model = snapshot
        .model
        .as_deref()
        .map(|model| sanitize_line(model, None, extra_secrets))
        .filter(|model| !model.is_empty())
        .unwrap_or_else(|| "-".to_string());
    let _ = writeln!(
        out,
        "Etapa: {stage} ({role}) | Provider: {provider} | Modelo: {model} | Modo: {}",
        snapshot.mode
    );
    let tools = if snapshot.running_tools.is_empty() {
        "nenhuma detectada".to_string()
    } else {
        snapshot
            .running_tools
            .iter()
            .map(|tool| sanitize_line(tool, None, extra_secrets))
            .collect::<Vec<_>>()
            .join(", ")
    };
    let _ = writeln!(out, "Ferramenta em execução: {tools}");
    let heartbeat = snapshot
        .heartbeat_age_ms
        .map(|age| format!("há {}", format_duration_ms(age)))
        .unwrap_or_else(|| "N/A".to_string());
    let _ = writeln!(out, "Último heartbeat: {heartbeat}");
    if let (Some(idle), Some(warn_stall)) = (snapshot.idle_ms, snapshot.warn_stall_ms) {
        if idle >= warn_stall {
            let _ = writeln!(
                out,
                "[tchelvis] aviso: etapa '{}' sem atividade há {} — loop continua rodando",
                sanitize_line(&stage, Some(240), extra_secrets),
                format_duration_ms(idle),
            );
        }
    }
    let elapsed = format_budget(snapshot.elapsed_ms);
    let _ = writeln!(
        out,
        "Tempo da etapa: {elapsed} / model_timeout {} (tool_timeout_cap {}) | extensões concedidas: +{}",
        format_budget(snapshot.model_timeout_ms),
        format_budget(snapshot.tool_timeout_cap_ms),
        snapshot.extensions_granted,
    );
    let _ = writeln!(out, "Últimas linhas do log:");
    if snapshot.recent_lines.is_empty() {
        let _ = writeln!(out, "  (nenhuma)");
    } else {
        for line in &snapshot.recent_lines {
            let clean = sanitize_line(line, Some(240), extra_secrets);
            let _ = writeln!(out, "  {clean}");
        }
    }
    if snapshot.is_final() {
        let _ = writeln!(out, "\nSTATUS FINAL: {}", snapshot.status);
        if let Some(kind) = &snapshot.failure_kind {
            let _ = writeln!(out, "failure_kind: {kind}");
        }
    }
    out
}

/// Matches the plain stage log and the per-check logs of a `command` stage
/// (`c{cycle}-{seq}-{stage_id}-k{index}.log`).
fn log_belongs_to_stage(parsed_stage: Option<&str>, active_stage: &str) -> bool {
    let Some(parsed_stage) = parsed_stage else {
        return false;
    };
    if parsed_stage == active_stage {
        return true;
    }
    let Some(index) = parsed_stage
        .strip_prefix(active_stage)
        .and_then(|rest| rest.strip_prefix("-k"))
    else {
        return false;
    };
    !index.is_empty() && index.bytes().all(|byte| byte.is_ascii_digit())
}

/// The log of the active stage, or the most recent one when the run already ended.
pub fn active_log_path(run_dir: &Path, state: &RunState) -> Option<PathBuf> {
    let logs_dir = run_dir.join("logs");
    let entries = fs::read_dir(&logs_dir).ok()?;
    let active = state.active_stage.as_ref();
    let mut candidates: Vec<(u32, String, PathBuf)> = Vec::new();
    for entry in entries.flatten() {
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        if !name.ends_with(".log") {
            continue;
        }
        let (cycle, stage_id) = parse_log_filename(&name);
        let matches_active = active.is_some_and(|active| {
            cycle == Some(state.current_cycle)
                && log_belongs_to_stage(stage_id.as_deref(), &active.stage_id)
        });
        if active.is_some() && !matches_active {
            continue;
        }
        let seq = name
            .split_once('-')
            .and_then(|(_, rest)| rest.split_once('-'))
            .and_then(|(seq, _)| seq.parse::<u32>().ok())
            .unwrap_or(0);
        candidates.push((seq, name.clone(), entry.path()));
    }
    candidates.sort_by(|a, b| (a.0, &a.1).cmp(&(b.0, &b.1)));
    candidates.pop().map(|(_, _, path)| path)
}

/// Reads a bounded tail so watching a multi-gigabyte log stays cheap.
pub fn read_log_tail(path: &Path, max_lines: usize) -> Vec<String> {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return Vec::new();
    };
    if meta.file_type().is_symlink() || !meta.is_file() || max_lines == 0 {
        return Vec::new();
    }
    let Ok(mut file) = File::open(path) else {
        return Vec::new();
    };
    let len = meta.len();
    let start = len.saturating_sub(MAX_TAIL_BYTES);
    if file.seek(SeekFrom::Start(start)).is_err() {
        return Vec::new();
    }
    let mut buf = Vec::new();
    if file.read_to_end(&mut buf).is_err() {
        return Vec::new();
    }
    let text = String::from_utf8_lossy(&buf);
    let mut lines: Vec<String> = text
        .lines()
        .map(str::trim_end)
        .filter(|line| !line.is_empty())
        .map(str::to_string)
        .collect();
    if lines.len() > max_lines {
        lines.drain(..lines.len() - max_lines);
    }
    lines
}

/// Polls `state.json` and the active log until the run ends (or `max_polls` is reached).
pub fn watch_loop<I, T, P, E>(
    run_dir: &Path,
    options: &WatchOptions,
    extra_secrets: &[&str],
    mut load: I,
    mut read_tail: T,
    mut detect: P,
    mut emit: E,
) -> Result<LiveSnapshot>
where
    I: FnMut() -> Result<RunState>,
    T: FnMut(&Path, usize) -> Vec<String>,
    P: FnMut(&RunState) -> Vec<String>,
    E: FnMut(&str),
{
    let config = load_watch_config(run_dir).unwrap_or_default();
    let mut polls = 0usize;
    loop {
        polls += 1;
        let state = load()?;
        let recent_lines = active_log_path(run_dir, &state)
            .map(|path| read_tail(&path, options.tail_lines))
            .unwrap_or_default();
        let running_tools = detect(&state);
        let snapshot = snapshot(
            &state,
            config.as_ref(),
            now_ms(),
            running_tools,
            recent_lines,
        );
        emit(&render_snapshot(&snapshot, extra_secrets));
        if snapshot.is_final() || options.max_polls.is_some_and(|max| polls >= max.max(1)) {
            return Ok(snapshot);
        }
        std::thread::sleep(options.poll_interval);
    }
}

/// Convenience used by the CLI: state is reloaded from the run directory on every poll.
pub fn watch_run(
    run_dir: &Path,
    options: &WatchOptions,
    extra_secrets: &[&str],
) -> Result<LiveSnapshot> {
    let run_dir_owned = run_dir.to_path_buf();
    watch_loop(
        run_dir,
        options,
        extra_secrets,
        move || load_state(&run_dir_owned),
        read_log_tail,
        |state| {
            let config = load_watch_config(run_dir).ok().flatten();
            detect_running_tools(state, config.as_ref())
        },
        |rendered| {
            print!("{rendered}");
            let _ = std::io::Write::flush(&mut std::io::stdout());
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::loops::state::{
        ActiveStage, CallerInfo, Execution, FailureKind, RunState, RunStatus, Usage,
        LOOP_STATE_SCHEMA_VERSION,
    };
    use crate::loops::workflow::{parse_workflow, Provider, RoleDefaults};
    use tempfile::TempDir;

    fn sample_state(status: RunStatus) -> RunState {
        RunState {
            schema_version: LOOP_STATE_SCHEMA_VERSION,
            run_id: "20261211-210000-wa7c".to_string(),
            workflow: "worker-reviewer".to_string(),
            status,
            failure_kind: None,
            reason: None,
            sandbox: "bwrap".to_string(),
            sandbox_exposures: Vec::new(),
            preflight: Vec::new(),
            current_cycle: 2,
            max_cycles: 3,
            branch: Some("loop/worker-reviewer-wa7c".to_string()),
            base_commit: Some("deadbeef".to_string()),
            engine_pid: Some(4242),
            engine_start_ticks: Some(99),
            caller: Some(CallerInfo {
                terminal: "t1".to_string(),
                created_ms: 1,
            }),
            heartbeat_at_ms: 35_000,
            last_activity_at_ms: 34_000,
            started_at_ms: 1_000,
            finished_at_ms: None,
            executions: vec![Execution {
                cycle: 1,
                stage_id: "implement".to_string(),
                role: "worker".to_string(),
                provider: Some(Provider::Claude),
                model: Some("haiku".to_string()),
                model_source: None,
                command: None,
                fallback_from: None,
                escalated_from_cycle: None,
                started_at_ms: 1_000,
                finished_at_ms: Some(2_000),
                duration_ms: 1_000,
                usage: Usage::default(),
                verdict: None,
                outcome: "OK".to_string(),
                error: None,
                log_file: None,
                stop: None,
                tool_silence: None,
                gate_retry: None,
                tool_extensions: None,
                confidence: None,
            }],
            files: Vec::new(),
            summary: String::new(),
            active_stage: None,
            resumed_from: None,
            routing_notices: Vec::new(),
            rework: Default::default(),
            scope_violation: None,
            rejected_trees: Vec::new(),
        }
    }

    fn watch_config() -> WatchRunConfig {
        let raw = r#"
name = "worker-reviewer"
max_cycles = 3
stage_timeout_secs = 10
stall_secs = 5
tool_stall_secs = 5
max_duration_secs = 100
tool_timeout_cap = 60
tool_extension_slice = 10

[[stages]]
id = "implement"
role = "worker"
provider = "claude"
model = "haiku"
reads = ["input.md"]
writes = "out.md"
verdict_gate = true
on_pass = "done"
on_retry = "implement"
"#;
        let workflow = parse_workflow(raw, &RoleDefaults::new()).expect("test workflow");
        WatchRunConfig {
            workflow,
            warn_stall_secs: None,
            execution_mode: ExecutionMode::Headless,
            expected_build_secs: None,
            workspace: WatchWorkspace {
                workspace_path: PathBuf::from("/tmp/workspace"),
            },
        }
    }

    #[test]
    fn snapshot_reports_active_stage_budget_extensions_and_tools() {
        let mut state = sample_state(RunStatus::Running);
        state.active_stage = Some(ActiveStage {
            stage_id: "implement".to_string(),
            role: "worker".to_string(),
            provider: Some(Provider::Claude),
            started_at_ms: 1_000,
        });
        let config = watch_config();
        let snapshot = snapshot(
            &state,
            Some(&config),
            36_000,
            vec!["cargo".to_string()],
            vec![
                "[tool] início: bash".to_string(),
                "[tool] fim: bash".to_string(),
                "[tool] início: cargo".to_string(),
                "linha recente".to_string(),
            ],
        );

        assert_eq!(snapshot.stage_id.as_deref(), Some("implement"));
        assert_eq!(snapshot.provider.as_deref(), Some("claude"));
        assert_eq!(snapshot.model.as_deref(), Some("haiku"));
        assert_eq!(snapshot.mode, "headless");
        assert_eq!(snapshot.elapsed_ms, Some(35_000));
        assert_eq!(snapshot.heartbeat_age_ms, Some(1_000));
        assert_eq!(snapshot.model_timeout_ms, Some(10_000));
        assert_eq!(snapshot.tool_timeout_cap_ms, Some(60_000));
        assert_eq!(snapshot.extensions_granted, 2);
        assert_eq!(snapshot.running_tools, vec!["cargo"]);
        assert!(!snapshot.is_final());

        let rendered = render_snapshot(&snapshot, &[]);
        assert!(rendered.contains("Etapa: implement (worker)"), "{rendered}");
        assert!(rendered.contains("model_timeout 10.0s"), "{rendered}");
        assert!(rendered.contains("tool_timeout_cap 1m 0s"), "{rendered}");
        assert!(rendered.contains("extensões concedidas: +2"), "{rendered}");
        assert!(
            rendered.contains("Ferramenta em execução: cargo"),
            "{rendered}"
        );
        assert!(rendered.contains("linha recente"), "{rendered}");
        assert!(!rendered.contains("STATUS FINAL"), "{rendered}");
    }

    #[test]
    fn final_snapshot_renders_status_failure_kind_and_redacts_the_tail() {
        let mut state = sample_state(RunStatus::Escalate);
        state.failure_kind = Some(FailureKind::ReviewRejected);
        state.finished_at_ms = Some(40_000);
        let snapshot = snapshot(
            &state,
            Some(&watch_config()),
            40_000,
            Vec::new(),
            vec!["token ghp_1234567890abcdef1234".to_string()],
        );
        assert!(snapshot.is_final());

        let rendered = render_snapshot(&snapshot, &[]);
        assert!(rendered.contains("STATUS FINAL: ESCALATE"), "{rendered}");
        assert!(
            rendered.contains("failure_kind: review_rejected"),
            "{rendered}"
        );
        assert!(!rendered.contains("ghp_1234567890abcdef1234"), "{rendered}");
        assert!(rendered.contains("[REDACTED]"), "{rendered}");
        assert!(rendered.contains("(nenhuma etapa ativa)"), "{rendered}");
    }

    #[test]
    fn active_log_path_follows_the_checks_of_a_command_stage() {
        let dir = TempDir::new().unwrap();
        let logs = dir.path().join("logs");
        fs::create_dir_all(&logs).unwrap();
        fs::write(logs.join("c2-01-gate-k1.log"), "first").unwrap();
        fs::write(logs.join("c2-02-gate-k2.log"), "second").unwrap();
        fs::write(logs.join("c2-03-implement.log"), "worker").unwrap();
        fs::write(logs.join("c2-04-gateway-k1.log"), "other stage").unwrap();
        let mut state = sample_state(RunStatus::Running);
        state.active_stage = Some(ActiveStage {
            stage_id: "gate".to_string(),
            role: "command".to_string(),
            provider: None,
            started_at_ms: 1_000,
        });

        let path = active_log_path(dir.path(), &state).expect("active check log");
        assert_eq!(path.file_name().unwrap(), "c2-02-gate-k2.log");
    }

    #[test]
    fn a_final_run_reports_no_running_tool() {
        let mut state = sample_state(RunStatus::Pass);
        state.finished_at_ms = Some(40_000);
        assert!(detect_running_tools(&state, Some(&watch_config())).is_empty());

        let snapshot = snapshot(
            &state,
            Some(&watch_config()),
            40_000,
            vec!["cargo".to_string()],
            vec!["[tool] início: bash".to_string(), "linha final".to_string()],
        );
        assert!(snapshot.running_tools.is_empty());
        assert!(snapshot.recent_lines.contains(&"linha final".to_string()));
        let rendered = render_snapshot(&snapshot, &[]);
        assert!(
            rendered.contains("Ferramenta em execução: nenhuma detectada"),
            "{rendered}"
        );
    }

    #[test]
    fn log_tools_track_open_and_closed_tools() {
        let lines = vec![
            "[tool] início: bash".to_string(),
            "[tool] início: read".to_string(),
            "[tool] fim: bash".to_string(),
        ];
        assert_eq!(tools_from_log_lines(&lines), vec!["read"]);

        let merged = merge_tools(vec!["cargo".to_string()], &lines);
        assert_eq!(merged, vec!["read", "cargo"]);
    }

    #[test]
    fn active_log_path_prefers_the_latest_sequence_of_the_active_stage() {
        let dir = TempDir::new().unwrap();
        let logs = dir.path().join("logs");
        fs::create_dir_all(&logs).unwrap();
        fs::write(logs.join("c2-01-implement.log"), "old").unwrap();
        fs::write(logs.join("c2-10-implement.log"), "new").unwrap();
        fs::write(logs.join("c2-03-gate.log"), "gate").unwrap();
        let mut state = sample_state(RunStatus::Running);
        state.active_stage = Some(ActiveStage {
            stage_id: "implement".to_string(),
            role: "worker".to_string(),
            provider: Some(Provider::Claude),
            started_at_ms: 1_000,
        });

        let path = active_log_path(dir.path(), &state).expect("active log");
        assert_eq!(path.file_name().unwrap(), "c2-10-implement.log");

        state.active_stage = None;
        let latest = active_log_path(dir.path(), &state).expect("latest log");
        assert_eq!(latest.file_name().unwrap(), "c2-10-implement.log");
    }

    #[test]
    fn read_log_tail_returns_only_the_last_lines_and_refuses_symlinks() {
        let dir = TempDir::new().unwrap();
        let log = dir.path().join("stage.log");
        fs::write(&log, "one\ntwo\nthree\nfour\n").unwrap();
        assert_eq!(read_log_tail(&log, 2), vec!["three", "four"]);

        let link = dir.path().join("link.log");
        std::os::unix::fs::symlink(&log, &link).unwrap();
        assert!(read_log_tail(&link, 2).is_empty());
    }

    #[test]
    fn watch_loop_emits_running_then_final_and_stops() {
        let dir = TempDir::new().unwrap();
        fs::create_dir_all(dir.path().join("logs")).unwrap();
        let mut running = sample_state(RunStatus::Running);
        running.active_stage = Some(ActiveStage {
            stage_id: "implement".to_string(),
            role: "worker".to_string(),
            provider: Some(Provider::Claude),
            started_at_ms: 1_000,
        });
        let mut final_state = sample_state(RunStatus::Pass);
        final_state.finished_at_ms = Some(50_000);
        let states = [running, final_state];
        let mut index = 0usize;
        let mut rendered = Vec::new();
        let options = WatchOptions {
            poll_interval: Duration::from_millis(1),
            tail_lines: 2,
            max_polls: Some(5),
        };

        let snapshot = watch_loop(
            dir.path(),
            &options,
            &[],
            || {
                let state = states[index.min(states.len() - 1)].clone();
                index += 1;
                Ok(state)
            },
            |_, _| Vec::new(),
            |_| Vec::new(),
            |text| rendered.push(text.to_string()),
        )
        .unwrap();

        assert!(snapshot.is_final());
        assert_eq!(rendered.len(), 2);
        assert!(rendered[0].contains("Status: RUNNING"));
        assert!(rendered[1].contains("STATUS FINAL: PASS"));
    }
    #[test]
    fn live_watch_shows_silence_warning_when_idle_reaches_warn_stall_secs() {
        let mut state = sample_state(RunStatus::Running);
        state.active_stage = Some(ActiveStage {
            stage_id: "implement".to_string(),
            role: "worker".to_string(),
            provider: Some(Provider::Claude),
            started_at_ms: 1_000,
        });
        state.last_activity_at_ms = 34_000;
        let mut config = watch_config();
        config.warn_stall_secs = Some(5);

        let quiet = snapshot(&state, Some(&config), 38_999, Vec::new(), Vec::new());
        let quiet_rendered = render_snapshot(&quiet, &[]);
        assert!(
            !quiet_rendered.contains("sem atividade"),
            "{quiet_rendered}"
        );

        let idle = snapshot(&state, Some(&config), 39_000, Vec::new(), Vec::new());
        assert_eq!(idle.idle_ms, Some(5_000));
        assert_eq!(idle.warn_stall_ms, Some(5_000));
        let rendered = render_snapshot(&idle, &[]);
        assert!(rendered.contains("sem atividade"), "{rendered}");
        assert!(rendered.contains("implement"), "{rendered}");

        // A final run must not keep showing a live silence warning.
        state.status = RunStatus::Pass;
        let done = snapshot(&state, Some(&config), 39_000, Vec::new(), Vec::new());
        let done_rendered = render_snapshot(&done, &[]);
        assert!(!done_rendered.contains("sem atividade"), "{done_rendered}");
    }
}
