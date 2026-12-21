use crate::loops::models::ModelSource;
use crate::loops::preflight::ProbeRecord;
use crate::loops::routing::RoutingNotice;
use crate::loops::verdict::{Confidence, Verdict, MAX_SUMMARY_CHARS};
use crate::loops::workflow::Provider;
use crate::model::{sanitize_terminal_text, LoopProgress};
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::fmt;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::Path;

pub const LOOP_STATE_SCHEMA_VERSION: u32 = 1;
pub const MAX_RESULT_FILES: usize = 10;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum RunStatus {
    Running,
    Pass,
    Error,
    Escalate,
    Cancelled,
    /// The run stopped without failing an assertion: disk/infra trouble, or a global pause.
    /// Legacy `state.json` files wrote `DISK_LOW` here and still deserialize into this variant.
    #[serde(alias = "DISK_LOW")]
    Paused,
}

impl RunStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Running => "RUNNING",
            Self::Pass => "PASS",
            Self::Error => "ERROR",
            Self::Escalate => "ESCALATE",
            Self::Cancelled => "CANCELLED",
            Self::Paused => "PAUSED",
        }
    }

    pub fn exit_code(&self) -> i32 {
        match self {
            Self::Pass => 0,
            Self::Error | Self::Running => 1,
            Self::Escalate => 3,
            Self::Cancelled => 4,
            // Preserves the historical `DISK_LOW` exit code used by scripts.
            Self::Paused => 5,
        }
    }

    pub fn is_final(&self) -> bool {
        !matches!(self, Self::Running)
    }
}

impl fmt::Display for RunStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Why a run ended outside `PASS`. Closed on purpose: dashboards and scripts can rely on it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FailureKind {
    ToolTimeout,
    ModelTimeout,
    Stalled,
    ScopeViolation,
    GateFailed,
    ReviewRejected,
    NoProgress,
    BudgetExceeded,
    Infra,
    Cancelled,
}

impl FailureKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::ToolTimeout => "tool_timeout",
            Self::ModelTimeout => "model_timeout",
            Self::Stalled => "stalled",
            Self::ScopeViolation => "scope_violation",
            Self::GateFailed => "gate_failed",
            Self::ReviewRejected => "review_rejected",
            Self::NoProgress => "no_progress",
            Self::BudgetExceeded => "budget_exceeded",
            Self::Infra => "infra",
            Self::Cancelled => "cancelled",
        }
    }

    pub fn from_db_str(raw: &str) -> Option<Self> {
        match raw {
            "tool_timeout" => Some(Self::ToolTimeout),
            "model_timeout" => Some(Self::ModelTimeout),
            "stalled" => Some(Self::Stalled),
            "scope_violation" => Some(Self::ScopeViolation),
            "gate_failed" => Some(Self::GateFailed),
            "review_rejected" => Some(Self::ReviewRejected),
            "no_progress" => Some(Self::NoProgress),
            "budget_exceeded" => Some(Self::BudgetExceeded),
            "infra" => Some(Self::Infra),
            "cancelled" => Some(Self::Cancelled),
            _ => None,
        }
    }

    /// Best classification when only the final status is known. Callers that know the
    /// terminal path (gate, reviewer, timeout, ...) should pass the precise kind instead.
    pub fn for_status(status: RunStatus) -> Option<Self> {
        match status {
            RunStatus::Running | RunStatus::Pass => None,
            RunStatus::Cancelled => Some(Self::Cancelled),
            RunStatus::Paused | RunStatus::Error | RunStatus::Escalate => Some(Self::Infra),
        }
    }
}

impl fmt::Display for FailureKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct Usage {
    pub turns: Option<u64>,
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    pub cache_read_tokens: Option<u64>,
    pub cost_usd: Option<f64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Total {
    pub value: u64,
    pub partial: bool,
}

pub fn format_thousands_pt(n: u64) -> String {
    let digits = n.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (idx, ch) in digits.chars().rev().enumerate() {
        if idx > 0 && idx % 3 == 0 {
            out.push('.');
        }
        out.push(ch);
    }
    out.chars().rev().collect()
}

impl Total {
    pub fn format_pt(&self) -> String {
        let num = format_thousands_pt(self.value);
        if self.partial {
            format!("≥ {num}")
        } else {
            num
        }
    }
}

impl fmt::Display for Total {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.format_pt())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct CostTotal {
    pub value: f64,
    pub partial: bool,
}

impl CostTotal {
    pub fn format_usd(&self) -> String {
        if self.partial {
            format!("≥ ${:.4}", self.value)
        } else {
            format!("${:.4}", self.value)
        }
    }
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct UsageTotals {
    pub turns: Total,
    pub input_tokens: Total,
    pub output_tokens: Total,
    pub cache_read_tokens: Total,
    pub cost_usd: Option<CostTotal>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CallerInfo {
    pub terminal: String,
    pub created_ms: i64,
}

/// One process found in a stopped stage, named only by its kernel `comm`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StopProcess {
    pub name: String,
    pub age_ms: u64,
    pub cpu_ms: u64,
    pub after_last_output: bool,
}

/// Which silence limit ended a stalled stage.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StopLimit {
    Stall,
    ToolStall,
}

/// How an open tool was seen.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolSource {
    Events,
    Processes,
}

impl ToolSource {
    /// Text of the report: "eventos do CLI" or "processos do passo atual".
    pub fn label_pt(self) -> &'static str {
        match self {
            Self::Events => "eventos do CLI",
            Self::Processes => "processos do passo atual",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolSignal {
    pub source: ToolSource,
    #[serde(default)]
    pub names: Vec<String>,
}

/// The longest silence past `stall_secs` that an open tool made acceptable.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolSilence {
    pub longest_ms: u64,
    pub source: ToolSource,
}

/// What the loop saw when it cut a stage short, so a wedged run can be diagnosed later.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StopDiagnostic {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_event: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_output_at_ms: Option<i64>,
    pub silent_ms: u64,
    pub cli_alive: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub running_tools: Option<Vec<String>>,
    #[serde(default)]
    pub processes: Vec<StopProcess>,
    pub processes_total: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<StopLimit>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit_secs: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_signal: Option<ToolSignal>,
}

/// Most names shown in one hint line.
const MAX_HINT_NAMES: usize = 3;

impl StopDiagnostic {
    /// Whether the diagnostic points at an open tool, used to split timeouts into
    /// `tool_timeout` (tool wedged) and `model_timeout` (model never answered).
    pub fn has_open_tool(&self) -> bool {
        if self
            .running_tools
            .as_ref()
            .is_some_and(|tools| tools.iter().any(|t| !t.trim().is_empty()))
        {
            return true;
        }
        if let Some(signal) = &self.tool_signal {
            if signal.source == ToolSource::Processes
                && signal.names.iter().any(|n| !n.trim().is_empty())
            {
                return true;
            }
        }
        self.processes.iter().any(|p| p.after_last_output)
    }

    /// One line explaining what most likely kept the stage from finishing.
    pub fn hint(&self) -> String {
        let tools = unique_names(self.running_tools.iter().flatten().map(|s| s.as_str()));
        if !tools.is_empty() {
            return format!("ferramenta em execução: {}", tools.join(", "));
        }
        if let Some(signal) = self
            .tool_signal
            .as_ref()
            .filter(|s| s.source == ToolSource::Processes)
        {
            let names = unique_names(signal.names.iter().map(|s| s.as_str()));
            if !names.is_empty() {
                return format!(
                    "possível ferramenta em execução: {} (processos iniciados no passo atual)",
                    names.join(", ")
                );
            }
        }
        let started = unique_names(
            self.processes
                .iter()
                .filter(|p| p.after_last_output)
                .map(|p| p.name.as_str()),
        );
        if !started.is_empty() {
            return format!(
                "possível ferramenta em execução: {} (processos iniciados depois da última saída)",
                started.join(", ")
            );
        }
        if self.last_event.is_none() {
            return "o CLI não emitiu nenhum evento".to_string();
        }
        "nenhuma ferramenta detectada em execução (provável espera pelo modelo)".to_string()
    }
}

fn unique_names<'a>(names: impl Iterator<Item = &'a str>) -> Vec<String> {
    let mut seen: Vec<String> = Vec::new();
    for name in names {
        if name.trim().is_empty() || seen.len() >= MAX_HINT_NAMES {
            continue;
        }
        if !seen.iter().any(|s| s == name) {
            seen.push(name.to_string());
        }
    }
    seen
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Execution {
    pub cycle: u32,
    pub stage_id: String,
    pub role: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<Provider>,
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_source: Option<ModelSource>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fallback_from: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub escalated_from_cycle: Option<u32>,
    pub started_at_ms: i64,
    pub finished_at_ms: Option<i64>,
    pub duration_ms: u64,
    pub usage: Usage,
    pub verdict: Option<Verdict>,
    pub outcome: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub log_file: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop: Option<StopDiagnostic>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_silence: Option<ToolSilence>,
    /// Tool-timeout extensions granted while a child process kept making progress.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_extensions: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub confidence: Option<Confidence>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gate_retry: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActiveStage {
    pub stage_id: String,
    pub role: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<Provider>,
    pub started_at_ms: i64,
}

/// Files edited outside the ticket's `files:` scope, with the evidence the report
/// needs to make the fix obvious: diffstat, a bounded diff excerpt and a ready-to-paste
/// `files:` frontmatter block.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScopeViolationDetail {
    pub stage_id: String,
    #[serde(default)]
    pub allowed: Vec<String>,
    pub violations: Vec<String>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub stat: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub diff_excerpt: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub suggestion: String,
}

/// Build-system agnostic "work redone" counters. They make the real gain of the caches
/// and of resume observable without parsing any compiler-specific log.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReworkMetrics {
    /// How many `command`/gate stage executions were reruns of a stage already run.
    pub command_stage_reruns: u64,
    /// Cache components reused by the run (`build_cache`, `[caches]`, resume inheritance).
    pub cache_hits: u64,
    /// Cache components configured but not reusable by the run.
    pub cache_misses: u64,
    /// Runs that had to build without any warm cache.
    pub cold_builds: u64,
    /// Times the engine had to advance to a new cycle to retry the same work.
    pub cycle_retries: u64,
    /// How many resumed runs precede this one in its resume chain (0 for a fresh run).
    pub resume_chain_depth: u64,
}

impl ReworkMetrics {
    pub fn is_zero(&self) -> bool {
        *self == Self::default()
    }

    /// Marks one execution of a `command`/gate stage that had already run in this run.
    pub fn record_command_stage_rerun(&mut self) {
        self.command_stage_reruns = self.command_stage_reruns.saturating_add(1);
    }

    /// Recomputes the counters that can be derived from the execution list, preserving
    /// the cache/resume values seeded by the caller.
    pub fn refresh_derived(
        &mut self,
        executions: &[Execution],
        start_cycle: u32,
        current_cycle: u32,
    ) {
        let mut seen_command_stages: Vec<(&str, &str)> = Vec::new();
        self.command_stage_reruns = 0;
        for exec in executions.iter().filter(|exec| exec.provider.is_none()) {
            let key = (
                exec.stage_id.as_str(),
                exec.command.as_deref().unwrap_or_default(),
            );
            if seen_command_stages.contains(&key) {
                self.record_command_stage_rerun();
            } else {
                seen_command_stages.push(key);
            }
        }
        self.cycle_retries = current_cycle.saturating_sub(start_cycle) as u64;
    }

    pub fn merge(&mut self, other: &Self) {
        self.command_stage_reruns = self
            .command_stage_reruns
            .saturating_add(other.command_stage_reruns);
        self.cache_hits = self.cache_hits.saturating_add(other.cache_hits);
        self.cache_misses = self.cache_misses.saturating_add(other.cache_misses);
        self.cold_builds = self.cold_builds.saturating_add(other.cold_builds);
        self.cycle_retries = self.cycle_retries.saturating_add(other.cycle_retries);
        self.resume_chain_depth = self
            .resume_chain_depth
            .saturating_add(other.resume_chain_depth);
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(from = "RunStateRaw")]
pub struct RunState {
    pub schema_version: u32,
    pub run_id: String,
    pub workflow: String,
    pub status: RunStatus,
    /// Why the run left `PASS`. `None` while `RUNNING` and on a successful run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure_kind: Option<FailureKind>,
    #[serde(default)]
    pub reason: Option<String>,
    pub sandbox: String,
    #[serde(default)]
    pub sandbox_exposures: Vec<String>,
    #[serde(default)]
    pub preflight: Vec<ProbeRecord>,
    pub current_cycle: u32,
    pub max_cycles: u32,
    #[serde(default)]
    pub branch: Option<String>,
    #[serde(default)]
    pub base_commit: Option<String>,
    #[serde(default)]
    pub engine_pid: Option<u32>,
    #[serde(default)]
    pub engine_start_ticks: Option<u64>,
    #[serde(default)]
    pub caller: Option<CallerInfo>,
    pub heartbeat_at_ms: i64,
    pub last_activity_at_ms: i64,
    pub started_at_ms: i64,
    #[serde(default)]
    pub finished_at_ms: Option<i64>,
    #[serde(default)]
    pub executions: Vec<Execution>,
    #[serde(default)]
    pub files: Vec<String>,
    #[serde(default)]
    pub summary: String,
    /// The stage currently executing. Absent between stages and once the run is final.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_stage: Option<ActiveStage>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resumed_from: Option<String>,
    /// Evidence-based model demotions applied before this run started.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub routing_notices: Vec<RoutingNotice>,
    /// Build-system agnostic work-redone counters for this run.
    #[serde(default)]
    pub rework: ReworkMetrics,
    /// Actionable detail for a `scope_violation`; absent for every other failure kind.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope_violation: Option<ScopeViolationDetail>,
    /// Deduplicated git tree hashes rejected by a failed gate or `VERDICT: RETRY`, carried across `loop resume`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub rejected_trees: Vec<String>,
}

/// Deserialization mirror of [`RunState`], so a legacy `DISK_LOW` status can normalize
/// `failure_kind` to `infra` without a second parse pass by every caller.
#[derive(Deserialize)]
struct RunStateRaw {
    schema_version: u32,
    run_id: String,
    workflow: String,
    status: RunStatus,
    #[serde(default)]
    failure_kind: Option<FailureKind>,
    #[serde(default)]
    reason: Option<String>,
    sandbox: String,
    #[serde(default)]
    sandbox_exposures: Vec<String>,
    #[serde(default)]
    preflight: Vec<ProbeRecord>,
    current_cycle: u32,
    max_cycles: u32,
    #[serde(default)]
    branch: Option<String>,
    #[serde(default)]
    base_commit: Option<String>,
    #[serde(default)]
    engine_pid: Option<u32>,
    #[serde(default)]
    engine_start_ticks: Option<u64>,
    #[serde(default)]
    caller: Option<CallerInfo>,
    heartbeat_at_ms: i64,
    last_activity_at_ms: i64,
    started_at_ms: i64,
    #[serde(default)]
    finished_at_ms: Option<i64>,
    #[serde(default)]
    executions: Vec<Execution>,
    #[serde(default)]
    files: Vec<String>,
    #[serde(default)]
    summary: String,
    #[serde(default)]
    active_stage: Option<ActiveStage>,
    #[serde(default)]
    resumed_from: Option<String>,
    #[serde(default)]
    routing_notices: Vec<RoutingNotice>,
    #[serde(default)]
    rework: ReworkMetrics,
    #[serde(default)]
    scope_violation: Option<ScopeViolationDetail>,
    #[serde(default)]
    rejected_trees: Vec<String>,
}

impl From<RunStateRaw> for RunState {
    fn from(raw: RunStateRaw) -> Self {
        let mut state = RunState {
            schema_version: raw.schema_version,
            run_id: raw.run_id,
            workflow: raw.workflow,
            status: raw.status,
            failure_kind: raw.failure_kind,
            reason: raw.reason,
            sandbox: raw.sandbox,
            sandbox_exposures: raw.sandbox_exposures,
            preflight: raw.preflight,
            current_cycle: raw.current_cycle,
            max_cycles: raw.max_cycles,
            branch: raw.branch,
            base_commit: raw.base_commit,
            engine_pid: raw.engine_pid,
            engine_start_ticks: raw.engine_start_ticks,
            caller: raw.caller,
            heartbeat_at_ms: raw.heartbeat_at_ms,
            last_activity_at_ms: raw.last_activity_at_ms,
            started_at_ms: raw.started_at_ms,
            finished_at_ms: raw.finished_at_ms,
            executions: raw.executions,
            files: raw.files,
            summary: raw.summary,
            active_stage: raw.active_stage,
            resumed_from: raw.resumed_from,
            routing_notices: raw.routing_notices,
            rework: raw.rework,
            scope_violation: raw.scope_violation,
            rejected_trees: raw.rejected_trees,
        };
        if state.status == RunStatus::Paused && state.failure_kind.is_none() {
            state.failure_kind = Some(FailureKind::Infra);
        }
        state
    }
}

pub fn loop_progress_from_state(s: &RunState) -> LoopProgress {
    let stage = if s.status == RunStatus::Running {
        s.active_stage.as_ref()
    } else {
        None
    };
    LoopProgress {
        status: s.status.as_str().to_string(),
        cycle: s.current_cycle,
        max_cycles: s.max_cycles,
        role: stage.map(|st| match st.provider {
            Some(_) => st.role.clone(),
            None => st.stage_id.clone(),
        }),
        provider: stage.map(|st| match st.provider {
            Some(p) => p.as_str().to_string(),
            None => "command".to_string(),
        }),
    }
}

pub fn redact_loop_text(raw: &str, extra_secrets: &[&str]) -> String {
    let mut out = crate::logging::redact_secrets(raw);
    for secret in extra_secrets {
        if !secret.is_empty() {
            out = out.replace(secret, "[REDACTED]");
        }
    }
    out
}

pub fn sanitize_single_line(raw: &str, max_chars: Option<usize>) -> String {
    let single = raw.replace(['\r', '\n'], " ");
    let cleaned = sanitize_terminal_text(&single);
    match max_chars {
        Some(limit) => cleaned
            .chars()
            .take(limit)
            .collect::<String>()
            .trim()
            .to_string(),
        None => cleaned,
    }
}

fn sum_u64_field_refs(executions: &[&Execution], extract: impl Fn(&Usage) -> Option<u64>) -> Total {
    let mut total = Total::default();
    for exec in executions {
        match extract(&exec.usage) {
            Some(v) => total.value = total.value.saturating_add(v),
            None => total.partial = true,
        }
    }
    total
}

pub fn sum_usage(executions: &[Execution]) -> UsageTotals {
    let executions: Vec<&Execution> = executions
        .iter()
        .filter(|exec| exec.outcome != "SKIPPED")
        .collect();
    let turns = sum_u64_field_refs(&executions, |u| u.turns);
    let input_tokens = sum_u64_field_refs(&executions, |u| u.input_tokens);
    let output_tokens = sum_u64_field_refs(&executions, |u| u.output_tokens);
    let cache_read_tokens = sum_u64_field_refs(&executions, |u| u.cache_read_tokens);

    let mut cost_sum = 0.0_f64;
    let mut cost_any = false;
    let mut cost_partial = false;
    for exec in &executions {
        match exec.usage.cost_usd {
            Some(c) if c.is_finite() => {
                cost_any = true;
                cost_sum += c;
            }
            _ => {
                cost_partial = true;
            }
        }
    }
    let cost_usd = if cost_any {
        Some(CostTotal {
            value: cost_sum,
            partial: cost_partial,
        })
    } else {
        None
    };

    UsageTotals {
        turns,
        input_tokens,
        output_tokens,
        cache_read_tokens,
        cost_usd,
    }
}

pub fn save_state(dir: &Path, s: &RunState) -> Result<()> {
    let tmp_path = dir.join("state.json.tmp");
    let final_path = dir.join("state.json");
    let json = serde_json::to_vec_pretty(s).context("falha ao serializar state.json")?;

    {
        let mut file = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(&tmp_path)
            .with_context(|| format!("falha ao abrir {}", tmp_path.display()))?;
        file.write_all(&json)?;
        file.sync_all()?;
    }

    fs::rename(&tmp_path, &final_path).with_context(|| {
        format!(
            "falha ao renomear {} para {}",
            tmp_path.display(),
            final_path.display()
        )
    })?;

    if let Ok(dir_handle) = fs::File::open(dir) {
        let _ = dir_handle.sync_all();
    }

    Ok(())
}

pub fn parse_state(raw: &str) -> Result<RunState> {
    let val: serde_json::Value =
        serde_json::from_str(raw).context("JSON inválido em state.json")?;
    let Some(version) = val.get("schema_version").and_then(|v| v.as_u64()) else {
        bail!("campo obrigatório 'schema_version' ausente ou inválido em state.json");
    };
    if version != u64::from(LOOP_STATE_SCHEMA_VERSION) {
        bail!(
            "schema_version desconhecida em state.json: {version} (suportada: {LOOP_STATE_SCHEMA_VERSION})"
        );
    }
    serde_json::from_value(val).context("falha ao desserializar RunState")
}

pub fn load_state(dir: &Path) -> Result<RunState> {
    let path = dir.join("state.json");
    let raw =
        fs::read_to_string(&path).with_context(|| format!("falha ao ler {}", path.display()))?;
    parse_state(&raw)
}

/// Line 1 of `loop result` and of `loop status`. The unsandboxed mode must never be silent.
pub fn result_line_one(
    status: &RunStatus,
    workflow: &str,
    cycle: u32,
    max: u32,
    sandbox: &str,
) -> String {
    let line = format!("STATUS: {status} | LOOP: {workflow} | CICLOS: {cycle}/{max}");
    if sandbox == "none" {
        format!("{line} | SEM SANDBOX")
    } else {
        line
    }
}

pub fn format_result(s: &RunState) -> String {
    let workflow = sanitize_single_line(&s.workflow, None);
    let run_id = sanitize_single_line(&s.run_id, None);
    let branch = s
        .branch
        .as_deref()
        .map(|b| sanitize_single_line(b, None))
        .filter(|b| !b.is_empty())
        .unwrap_or_else(|| "(nenhuma)".to_string());

    let files_line = if s.files.is_empty() {
        "(nenhum)".to_string()
    } else {
        let shown: Vec<String> = s
            .files
            .iter()
            .take(MAX_RESULT_FILES)
            .map(|f| sanitize_single_line(f, None))
            .collect();
        if s.files.len() > MAX_RESULT_FILES {
            format!(
                "{} (+{})",
                shown.join(", "),
                s.files.len() - MAX_RESULT_FILES
            )
        } else {
            shown.join(", ")
        }
    };

    let raw_summary = if s.summary.trim().is_empty() {
        s.reason.as_deref().unwrap_or("")
    } else {
        &s.summary
    };
    let summary = sanitize_single_line(raw_summary, Some(MAX_SUMMARY_CHARS));

    format!(
        "{}\nRUN_ID: {}\nBRANCH: {}\nARQUIVOS: {}\nRESUMO: {}",
        result_line_one(
            &s.status,
            &workflow,
            s.current_cycle,
            s.max_cycles,
            &s.sandbox
        ),
        run_id,
        branch,
        files_line,
        summary
    )
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResultGateReceipt {
    pub stage_id: String,
    pub kind: String,
    pub outcome: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verdict: Option<String>,
    pub cycle: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResultReceipt {
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure_kind: Option<FailureKind>,
    pub workflow: String,
    pub run_id: String,
    pub current_cycle: u32,
    pub max_cycles: u32,
    pub sandbox: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub report_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resumed_from: Option<String>,
    pub gates: Vec<ResultGateReceipt>,
    pub files: Vec<String>,
    pub summary: String,
}

pub fn build_result_receipt(s: &RunState, report_path: Option<&Path>) -> ResultReceipt {
    let workflow = sanitize_single_line(&s.workflow, None);
    let run_id = sanitize_single_line(&s.run_id, None);
    let sandbox = sanitize_single_line(&s.sandbox, None);
    let branch = s
        .branch
        .as_deref()
        .map(|b| sanitize_single_line(b, None))
        .filter(|b| !b.is_empty());
    let report_path = report_path
        .map(|p| sanitize_single_line(&p.display().to_string(), None))
        .filter(|p| !p.is_empty());
    let resumed_from = s
        .resumed_from
        .as_deref()
        .map(|r| sanitize_single_line(r, None))
        .filter(|r| !r.is_empty());

    let mut gates: Vec<ResultGateReceipt> = Vec::new();
    for exec in &s.executions {
        let kind = if exec.command.is_some() {
            "command"
        } else if exec.verdict.is_some() {
            "verdict"
        } else {
            continue;
        };
        let stage_id = sanitize_single_line(&exec.stage_id, None);
        let entry = ResultGateReceipt {
            stage_id: stage_id.clone(),
            kind: kind.to_string(),
            outcome: sanitize_single_line(&exec.outcome, None),
            verdict: exec.verdict.map(|v| sanitize_single_line(v.as_str(), None)),
            cycle: exec.cycle,
        };
        if let Some(pos) = gates.iter().position(|g| g.stage_id == stage_id) {
            gates[pos] = entry;
        } else {
            gates.push(entry);
        }
    }

    let files = s
        .files
        .iter()
        .map(|f| sanitize_single_line(f, None))
        .collect();

    let raw_summary = if s.summary.trim().is_empty() {
        s.reason.as_deref().unwrap_or("")
    } else {
        &s.summary
    };
    let summary = sanitize_single_line(raw_summary, Some(MAX_SUMMARY_CHARS));

    ResultReceipt {
        status: sanitize_single_line(s.status.as_str(), None),
        failure_kind: s.failure_kind,
        workflow,
        run_id,
        current_cycle: s.current_cycle,
        max_cycles: s.max_cycles,
        sandbox,
        branch,
        report_path,
        resumed_from,
        gates,
        files,
        summary,
    }
}

pub fn format_result_json(receipt: &ResultReceipt) -> String {
    serde_json::to_string_pretty(receipt)
        .unwrap_or_else(|_| serde_json::to_string(receipt).unwrap_or_else(|_| "{}".to_string()))
}

fn format_yaml_scalar(s: &str) -> String {
    let needs_quotes = s.is_empty()
        || s.starts_with(char::is_whitespace)
        || s.ends_with(char::is_whitespace)
        || s.chars().any(|c| {
            c.is_control()
                || matches!(
                    c,
                    ':' | '#'
                        | '"'
                        | '\''
                        | '{'
                        | '}'
                        | '['
                        | ']'
                        | ','
                        | '&'
                        | '*'
                        | '?'
                        | '|'
                        | '-'
                        | '<'
                        | '>'
                        | '='
                        | '!'
                        | '%'
                        | '@'
                        | '`'
                        | '\\'
                )
        });
    if !needs_quotes {
        return s.to_string();
    }
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c.is_control() => {
                use std::fmt::Write as _;
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

pub fn format_result_yaml(receipt: &ResultReceipt) -> String {
    use std::fmt::Write as _;

    let mut out = String::new();
    let _ = writeln!(out, "status: {}", format_yaml_scalar(&receipt.status));
    if let Some(failure_kind) = &receipt.failure_kind {
        let _ = writeln!(
            out,
            "failure_kind: {}",
            format_yaml_scalar(failure_kind.as_str())
        );
    }
    let _ = writeln!(out, "workflow: {}", format_yaml_scalar(&receipt.workflow));
    let _ = writeln!(out, "run_id: {}", format_yaml_scalar(&receipt.run_id));
    let _ = writeln!(out, "current_cycle: {}", receipt.current_cycle);
    let _ = writeln!(out, "max_cycles: {}", receipt.max_cycles);
    let _ = writeln!(out, "sandbox: {}", format_yaml_scalar(&receipt.sandbox));
    if let Some(branch) = &receipt.branch {
        let _ = writeln!(out, "branch: {}", format_yaml_scalar(branch));
    }
    if let Some(report_path) = &receipt.report_path {
        let _ = writeln!(out, "report_path: {}", format_yaml_scalar(report_path));
    }
    if let Some(resumed_from) = &receipt.resumed_from {
        let _ = writeln!(out, "resumed_from: {}", format_yaml_scalar(resumed_from));
    }
    if receipt.gates.is_empty() {
        let _ = writeln!(out, "gates: []");
    } else {
        let _ = writeln!(out, "gates:");
        for gate in &receipt.gates {
            let _ = writeln!(out, "  - stage_id: {}", format_yaml_scalar(&gate.stage_id));
            let _ = writeln!(out, "    kind: {}", format_yaml_scalar(&gate.kind));
            let _ = writeln!(out, "    outcome: {}", format_yaml_scalar(&gate.outcome));
            if let Some(verdict) = &gate.verdict {
                let _ = writeln!(out, "    verdict: {}", format_yaml_scalar(verdict));
            }
            let _ = writeln!(out, "    cycle: {}", gate.cycle);
        }
    }
    if receipt.files.is_empty() {
        let _ = writeln!(out, "files: []");
    } else {
        let _ = writeln!(out, "files:");
        for file in &receipt.files {
            let _ = writeln!(out, "  - {}", format_yaml_scalar(file));
        }
    }
    let _ = write!(out, "summary: {}", format_yaml_scalar(&receipt.summary));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_state(status: RunStatus) -> RunState {
        RunState {
            schema_version: LOOP_STATE_SCHEMA_VERSION,
            run_id: "20261123-182500-a1b2".to_string(),
            workflow: "worker-reviewer-critic".to_string(),
            status,
            failure_kind: None,
            reason: Some("motivo de teste".to_string()),
            sandbox: "bwrap".to_string(),
            sandbox_exposures: vec![],
            preflight: vec![],
            current_cycle: 2,
            max_cycles: 3,
            branch: Some("loop/worker-reviewer-critic-20261123-182500-a1b2".to_string()),
            base_commit: Some("deadbeef".to_string()),
            engine_pid: Some(1234),
            engine_start_ticks: Some(5678),
            caller: Some(CallerInfo {
                terminal: "t1".to_string(),
                created_ms: 1000,
            }),
            heartbeat_at_ms: 2000,
            last_activity_at_ms: 2000,
            started_at_ms: 1000,
            finished_at_ms: Some(3000),
            executions: vec![],
            files: vec!["src/a.rs".to_string(), "src/b.rs".to_string()],
            summary: "Tudo implementado e verificado.".to_string(),
            active_stage: None,
            resumed_from: None,
            routing_notices: Vec::new(),
            rework: ReworkMetrics::default(),
            scope_violation: None,
            rejected_trees: Vec::new(),
        }
    }

    #[test]
    fn format_result_is_five_lines_for_every_status() {
        let expected_codes = [
            (RunStatus::Running, 1, false),
            (RunStatus::Pass, 0, true),
            (RunStatus::Error, 1, true),
            (RunStatus::Escalate, 3, true),
            (RunStatus::Cancelled, 4, true),
            (RunStatus::Paused, 5, true),
        ];

        for (status, code, is_final) in expected_codes {
            assert_eq!(status.exit_code(), code);
            assert_eq!(status.is_final(), is_final);

            let mut s = sample_state(status);
            s.files = (0..500)
                .map(|i| format!("src/f{i}\n\x1b[31m.rs\x1b[0m"))
                .collect();
            s.summary = format!(
                "\x1b[33mLinha 1\nLinha 2\x1b]7501;state=done\x1b\\\x1b[0m {}",
                "a".repeat(1024 * 1024)
            );

            let out = format_result(&s);
            let lines: Vec<&str> = out.split('\n').collect();
            assert_eq!(
                lines.len(),
                5,
                "expected 5 lines for {status:?}, got:\n{out}"
            );
            assert_eq!(out.lines().count(), 5);
            assert!(lines[0].starts_with(&format!("STATUS: {status} | LOOP: ")));
            assert!(lines[1].starts_with("RUN_ID: "));
            assert!(lines[2].starts_with("BRANCH: "));
            assert!(lines[3].starts_with("ARQUIVOS: "));
            assert!(lines[3].ends_with(" (+490)"), "line 4 was: {}", lines[3]);
            assert!(!lines[3].contains('\x1b'));
            assert!(lines[4].starts_with("RESUMO: "));
            let resumo_body = lines[4].strip_prefix("RESUMO: ").unwrap();
            assert!(
                resumo_body.chars().count() <= 140,
                "resumo too long: {}",
                resumo_body.chars().count()
            );
            assert!(!resumo_body.contains('\x1b'));
        }
    }

    #[test]
    fn totals_with_null_are_partial() {
        let execs = vec![
            Execution {
                cycle: 1,
                stage_id: "implement".into(),
                role: "worker".into(),
                provider: Some(Provider::Opencode),
                model: None,
                model_source: None,
                command: None,
                fallback_from: None,
                escalated_from_cycle: None,
                started_at_ms: 1,
                finished_at_ms: Some(2),
                duration_ms: 1,
                usage: Usage {
                    turns: Some(3),
                    input_tokens: Some(18_420),
                    output_tokens: Some(500),
                    cache_read_tokens: None,
                    cost_usd: Some(0.12),
                },
                verdict: None,
                outcome: "OK".into(),
                error: None,
                log_file: None,
                stop: None,
                tool_silence: None,
                gate_retry: None,
                tool_extensions: None,
                confidence: None,
            },
            Execution {
                cycle: 1,
                stage_id: "review".into(),
                role: "reviewer".into(),
                provider: Some(Provider::Agy),
                model: None,
                model_source: None,
                command: None,
                fallback_from: None,
                escalated_from_cycle: None,
                started_at_ms: 2,
                finished_at_ms: Some(3),
                duration_ms: 1,
                usage: Usage {
                    turns: Some(2),
                    input_tokens: None,
                    output_tokens: Some(100),
                    cache_read_tokens: None,
                    cost_usd: None,
                },
                verdict: Some(Verdict::Pass),
                outcome: "OK".into(),
                error: None,
                log_file: None,
                stop: None,
                tool_silence: None,
                gate_retry: None,
                tool_extensions: None,
                confidence: None,
            },
        ];

        let totals = sum_usage(&execs);
        assert_eq!(
            totals.input_tokens,
            Total {
                value: 18_420,
                partial: true
            }
        );
        assert_eq!(totals.input_tokens.format_pt(), "≥ 18.420");
        assert_eq!(
            totals.output_tokens,
            Total {
                value: 600,
                partial: false
            }
        );
        assert_eq!(totals.output_tokens.format_pt(), "600");
        assert_eq!(
            totals.turns,
            Total {
                value: 5,
                partial: false
            }
        );
    }

    fn usage_exec(outcome: &str, usage: Usage) -> Execution {
        Execution {
            cycle: 1,
            stage_id: "critic".into(),
            role: "critic".into(),
            provider: None,
            model: None,
            model_source: None,
            command: None,
            fallback_from: None,
            escalated_from_cycle: None,
            started_at_ms: 1,
            finished_at_ms: Some(2),
            duration_ms: 1,
            usage,
            verdict: None,
            outcome: outcome.into(),
            error: None,
            log_file: None,
            stop: None,
            tool_silence: None,
            gate_retry: None,
            tool_extensions: None,
            confidence: None,
        }
    }

    #[test]
    fn sum_usage_ignores_skipped_executions_without_marking_partial() {
        let execs = vec![
            usage_exec(
                "PASS",
                Usage {
                    turns: Some(2),
                    input_tokens: Some(100),
                    output_tokens: Some(20),
                    cache_read_tokens: Some(5),
                    cost_usd: Some(0.25),
                },
            ),
            usage_exec("SKIPPED", Usage::default()),
        ];
        let totals = sum_usage(&execs);
        assert_eq!(
            totals.turns,
            Total {
                value: 2,
                partial: false
            }
        );
        assert_eq!(
            totals.input_tokens,
            Total {
                value: 100,
                partial: false
            }
        );
        assert_eq!(
            totals.output_tokens,
            Total {
                value: 20,
                partial: false
            }
        );
        assert_eq!(
            totals.cache_read_tokens,
            Total {
                value: 5,
                partial: false
            }
        );
        assert_eq!(
            totals.cost_usd,
            Some(CostTotal {
                value: 0.25,
                partial: false
            })
        );
    }

    #[test]
    fn state_round_trips_and_survives_a_leftover_temp_file() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("state.json.tmp"), "corrupt leftover").unwrap();

        let mut state = sample_state(RunStatus::Pass);
        state.rework = ReworkMetrics {
            command_stage_reruns: 3,
            cache_hits: 2,
            cache_misses: 1,
            cold_builds: 1,
            cycle_retries: 2,
            resume_chain_depth: 4,
        };
        save_state(dir.path(), &state).unwrap();
        assert!(!dir.path().join("state.json.tmp").exists());

        let loaded = load_state(dir.path()).unwrap();
        assert_eq!(loaded, state);
        assert_eq!(loaded.rework.command_stage_reruns, 3);
        assert_eq!(loaded.rework.resume_chain_depth, 4);
    }

    #[test]
    fn rework_metrics_derive_command_reruns_and_cycle_retries_without_losing_seeded_cache() {
        let command_exec = |cycle: u32, stage: &str, command: &str| Execution {
            cycle,
            stage_id: stage.to_string(),
            role: "command".to_string(),
            provider: None,
            model: None,
            model_source: None,
            command: Some(command.to_string()),
            fallback_from: None,
            escalated_from_cycle: None,
            started_at_ms: 1,
            finished_at_ms: Some(2),
            duration_ms: 1,
            usage: Usage::default(),
            verdict: None,
            outcome: "PASS".to_string(),
            error: None,
            log_file: None,
            stop: None,
            tool_silence: None,
            gate_retry: None,
            tool_extensions: None,
            confidence: None,
        };
        let mut rework = ReworkMetrics {
            cache_hits: 5,
            cache_misses: 2,
            cold_builds: 1,
            resume_chain_depth: 3,
            ..ReworkMetrics::default()
        };
        rework.refresh_derived(
            &[
                command_exec(1, "gate", "cargo test"),
                command_exec(1, "gate", "cargo test"),
                command_exec(2, "gate", "cargo test"),
                // Another check of the same gate invocation is not a rerun.
                command_exec(1, "gate", "cargo clippy"),
                command_exec(1, "smoke", "smoke.sh"),
            ],
            1,
            2,
        );
        assert_eq!(rework.command_stage_reruns, 2);
        assert_eq!(rework.cycle_retries, 1);
        assert_eq!(rework.cache_hits, 5);
        assert_eq!(rework.cache_misses, 2);
        assert_eq!(rework.cold_builds, 1);
        assert_eq!(rework.resume_chain_depth, 3);
    }

    #[test]
    fn unknown_schema_version_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("state.json"), r#"{"schema_version": 99}"#).unwrap();
        let err = load_state(dir.path()).unwrap_err();
        assert!(err.to_string().contains("schema_version"), "got: {err}");

        std::fs::write(dir.path().join("state.json"), r#"{"schema_version": 0}"#).unwrap();
        let err = load_state(dir.path()).unwrap_err();
        assert!(err.to_string().contains("schema_version"), "got: {err}");
    }

    #[test]
    fn old_state_json_without_model_source_or_preflight_loads_and_new_fields_round_trip() {
        let legacy_json = r#"{
  "schema_version": 1,
  "run_id": "20261123-182500-a1b2",
  "workflow": "worker-reviewer-critic",
  "status": "PASS",
  "sandbox": "bwrap",
  "current_cycle": 1,
  "max_cycles": 3,
  "heartbeat_at_ms": 2000,
  "last_activity_at_ms": 2000,
  "started_at_ms": 1000,
  "executions": [
    {
      "cycle": 1,
      "stage_id": "implement",
      "role": "worker",
      "provider": "claude",
      "model": null,
      "started_at_ms": 1000,
      "finished_at_ms": 1500,
      "duration_ms": 500,
      "usage": {
        "turns": 1,
        "input_tokens": 10,
        "output_tokens": 5,
        "cache_read_tokens": 0,
        "cost_usd": 0.01
      },
      "verdict": null,
      "outcome": "OK"
    }
  ]
}"#;
        let legacy =
            parse_state(legacy_json).expect("legacy JSON without model_source/preflight must load");
        assert!(legacy.preflight.is_empty());
        assert_eq!(legacy.executions[0].model_source, None);
        assert_eq!(legacy.executions[0].stop, None);
        assert_eq!(legacy.executions[0].gate_retry, None);

        let mut modern = sample_state(RunStatus::Pass);
        modern.preflight.push(ProbeRecord {
            provider: Provider::Claude,
            model: Some("haiku".to_string()),
            method: crate::loops::preflight::ProbeMethod::Probe,
            usage: Usage {
                turns: Some(1),
                input_tokens: Some(3500),
                output_tokens: Some(10),
                cache_read_tokens: Some(0),
                cost_usd: Some(0.0006),
            },
            duration_ms: 2400,
        });
        modern.executions.push(Execution {
            cycle: 1,
            stage_id: "implement".into(),
            role: "worker".into(),
            provider: Some(Provider::Claude),
            model: Some("haiku".into()),
            model_source: Some(ModelSource::ProjectStage),
            command: None,
            fallback_from: None,
            escalated_from_cycle: None,
            started_at_ms: 1000,
            finished_at_ms: Some(2000),
            duration_ms: 1000,
            usage: Usage::default(),
            verdict: None,
            outcome: "OK".into(),
            error: None,
            log_file: None,
            stop: None,
            tool_silence: None,
            gate_retry: None,
            tool_extensions: None,
            confidence: None,
        });
        let dir = tempfile::tempdir().unwrap();
        save_state(dir.path(), &modern).unwrap();
        let reloaded = load_state(dir.path()).unwrap();
        assert_eq!(reloaded, modern);
    }

    #[test]
    fn format_result_flags_unsandboxed_runs() {
        for status in [
            RunStatus::Running,
            RunStatus::Pass,
            RunStatus::Error,
            RunStatus::Escalate,
            RunStatus::Cancelled,
            RunStatus::Paused,
        ] {
            let mut s = sample_state(status);
            s.sandbox = "none".to_string();
            let out = format_result(&s);
            assert!(
                out.lines().next().unwrap().ends_with(" | SEM SANDBOX"),
                "{out}"
            );
            assert_eq!(out.lines().count(), 5, "{out}");
        }

        let out = format_result(&sample_state(RunStatus::Pass));
        assert!(!out.contains("SEM SANDBOX"), "{out}");
    }

    fn wedged_stop() -> StopDiagnostic {
        StopDiagnostic {
            last_event: Some("tool_execution_update (bash)".to_string()),
            last_output_at_ms: Some(1_000),
            silent_ms: 1_500,
            cli_alive: true,
            running_tools: Some(vec![
                "bash".to_string(),
                "bash".to_string(),
                "read".to_string(),
            ]),
            processes: vec![
                StopProcess {
                    name: "early_tool.sh".into(),
                    age_ms: 900,
                    cpu_ms: 0,
                    after_last_output: false,
                },
                StopProcess {
                    name: "late_tool.sh".into(),
                    age_ms: 100,
                    cpu_ms: 5,
                    after_last_output: true,
                },
            ],
            processes_total: 3,
            limit: None,
            limit_secs: None,
            tool_signal: None,
        }
    }

    #[test]
    fn hint_follows_the_spec_order() {
        let mut stop = wedged_stop();
        assert_eq!(stop.hint(), "ferramenta em execução: bash, read");

        stop.running_tools = None;
        assert_eq!(
            stop.hint(),
            "possível ferramenta em execução: late_tool.sh (processos iniciados depois da última saída)"
        );

        stop.processes.clear();
        stop.last_event = None;
        assert_eq!(stop.hint(), "o CLI não emitiu nenhum evento");

        stop.last_event = Some("message_end".into());
        assert_eq!(
            stop.hint(),
            "nenhuma ferramenta detectada em execução (provável espera pelo modelo)"
        );

        // An open tool wins over a process started after the last output.
        stop.last_event = None;
        stop.running_tools = Some(vec!["bash".into()]);
        assert_eq!(stop.hint(), "ferramenta em execução: bash");

        // A provider that reports tools but has none open falls back to the process hint.
        stop.processes.push(StopProcess {
            name: "late_tool.sh".into(),
            age_ms: 100,
            cpu_ms: 5,
            after_last_output: true,
        });
        stop.running_tools = Some(vec![]);
        assert_eq!(
            stop.hint(),
            "possível ferramenta em execução: late_tool.sh (processos iniciados depois da última saída)"
        );
    }

    #[test]
    fn execution_stop_round_trips_and_is_absent_when_unset() {
        let mut state = sample_state(RunStatus::Escalate);
        state.executions.push(Execution {
            cycle: 1,
            stage_id: "implement".into(),
            role: "worker".into(),
            provider: Some(Provider::Pi),
            model: Some("openrouter/x".into()),
            model_source: None,
            command: None,
            fallback_from: None,
            escalated_from_cycle: None,
            started_at_ms: 1_000,
            finished_at_ms: Some(2_500),
            duration_ms: 1_500,
            usage: Usage::default(),
            verdict: None,
            outcome: "STALLED".into(),
            error: None,
            log_file: Some("implement.log".into()),
            stop: Some(wedged_stop()),
            tool_silence: None,
            gate_retry: None,
            tool_extensions: None,
            confidence: None,
        });

        let json = serde_json::to_string(&state).unwrap();
        assert!(json.contains("\"stop\""), "{json}");
        assert_eq!(parse_state(&json).unwrap(), state);

        let mut clean = state.clone();
        clean.executions[0].stop = None;
        let json = serde_json::to_string(&clean).unwrap();
        assert!(!json.contains("\"stop\""), "{json}");
        assert_eq!(parse_state(&json).unwrap().executions[0].stop, None);
    }

    #[test]
    fn hint_names_processes_of_the_current_step() {
        let mut stop = wedged_stop();
        stop.running_tools = None;
        stop.tool_signal = Some(ToolSignal {
            source: ToolSource::Processes,
            names: vec!["run_tests.sh".into(), " ".into(), "run_tests.sh".into()],
        });
        assert_eq!(
            stop.hint(),
            "possível ferramenta em execução: run_tests.sh (processos iniciados no passo atual)"
        );

        stop.running_tools = Some(vec!["bash".into()]);
        assert_eq!(stop.hint(), "ferramenta em execução: bash");

        stop.running_tools = None;
        stop.tool_signal = Some(ToolSignal {
            source: ToolSource::Processes,
            names: Vec::new(),
        });
        assert_eq!(
            stop.hint(),
            "possível ferramenta em execução: late_tool.sh (processos iniciados depois da última saída)"
        );
    }

    #[test]
    fn tool_stall_fields_round_trip_and_are_absent_when_unset() {
        let mut state = sample_state(RunStatus::Escalate);
        let mut stop = wedged_stop();
        stop.limit = Some(StopLimit::ToolStall);
        stop.limit_secs = Some(1200);
        stop.tool_signal = Some(ToolSignal {
            source: ToolSource::Events,
            names: vec!["bash".into()],
        });
        state.executions.push(Execution {
            cycle: 1,
            stage_id: "implement".into(),
            role: "worker".into(),
            provider: Some(Provider::Pi),
            model: None,
            model_source: None,
            command: None,
            fallback_from: None,
            escalated_from_cycle: None,
            started_at_ms: 1_000,
            finished_at_ms: Some(2_500),
            duration_ms: 1_500,
            usage: Usage::default(),
            verdict: None,
            outcome: "STALLED".into(),
            error: None,
            log_file: None,
            stop: Some(stop),
            tool_silence: Some(ToolSilence {
                longest_ms: 700_000,
                source: ToolSource::Events,
            }),
            gate_retry: None,
            tool_extensions: None,
            confidence: None,
        });

        let json = serde_json::to_string(&state).unwrap();
        for needle in [
            "\"limit\":\"tool_stall\"",
            "\"limit_secs\":1200",
            "\"source\":\"events\"",
            "\"longest_ms\":700000",
        ] {
            assert!(json.contains(needle), "missing {needle} in {json}");
        }
        assert_eq!(parse_state(&json).unwrap(), state);

        let mut clean = state.clone();
        let exec = &mut clean.executions[0];
        exec.stop.as_mut().unwrap().limit = None;
        exec.stop.as_mut().unwrap().limit_secs = None;
        exec.stop.as_mut().unwrap().tool_signal = None;
        exec.tool_silence = None;
        let json = serde_json::to_string(&clean).unwrap();
        for needle in [
            "\"limit\"",
            "\"limit_secs\"",
            "\"tool_signal\"",
            "\"tool_silence\"",
        ] {
            assert!(!json.contains(needle), "unexpected {needle} in {json}");
        }
        assert_eq!(parse_state(&json).unwrap(), clean);
    }

    #[test]
    fn active_stage_round_trips_and_is_absent_when_unset() {
        let dir = tempfile::tempdir().unwrap();
        let mut state = sample_state(RunStatus::Running);
        state.active_stage = Some(ActiveStage {
            stage_id: "implement".to_string(),
            role: "worker".to_string(),
            provider: Some(Provider::Pi),
            started_at_ms: 1500,
        });
        save_state(dir.path(), &state).unwrap();
        assert_eq!(load_state(dir.path()).unwrap(), state);
        let raw = std::fs::read_to_string(dir.path().join("state.json")).unwrap();
        assert!(raw.contains("\"provider\": \"pi\""), "{raw}");

        state.active_stage = None;
        save_state(dir.path(), &state).unwrap();
        let raw = std::fs::read_to_string(dir.path().join("state.json")).unwrap();
        assert!(!raw.contains("active_stage"), "{raw}");
        // A file written before this field existed loads as "no stage".
        assert_eq!(parse_state(&raw).unwrap().active_stage, None);
    }

    #[test]
    fn progress_in_a_stage_names_role_and_provider() {
        let mut state = sample_state(RunStatus::Running);
        state.active_stage = Some(ActiveStage {
            stage_id: "implement".to_string(),
            role: "worker".to_string(),
            provider: Some(Provider::Pi),
            started_at_ms: 1500,
        });
        let progress = loop_progress_from_state(&state);
        assert_eq!(progress.status, "RUNNING");
        assert_eq!(progress.cycle, 2);
        assert_eq!(progress.max_cycles, 3);
        assert_eq!(progress.role.as_deref(), Some("worker"));
        assert_eq!(progress.provider.as_deref(), Some("pi"));
    }

    #[test]
    fn progress_without_active_stage_is_between_stages() {
        let mut state = sample_state(RunStatus::Running);
        state.active_stage = None;
        let progress = loop_progress_from_state(&state);
        assert_eq!(progress.status, "RUNNING");
        assert_eq!(progress.role, None);
        assert_eq!(progress.provider, None);
    }

    #[test]
    fn progress_of_a_final_run_ignores_a_leftover_stage() {
        for status in [
            RunStatus::Pass,
            RunStatus::Escalate,
            RunStatus::Error,
            RunStatus::Cancelled,
        ] {
            let mut state = sample_state(status);
            state.active_stage = Some(ActiveStage {
                stage_id: "implement".to_string(),
                role: "worker".to_string(),
                provider: Some(Provider::Pi),
                started_at_ms: 1500,
            });
            let progress = loop_progress_from_state(&state);
            assert_eq!(progress.status, status.as_str());
            assert_eq!(progress.role, None);
            assert_eq!(progress.provider, None);
        }
    }

    #[test]
    fn progress_for_command_stage_reports_stage_id_and_command_provider() {
        let mut state = sample_state(RunStatus::Running);
        state.active_stage = Some(ActiveStage {
            stage_id: "gate".to_string(),
            role: "command".to_string(),
            provider: None,
            started_at_ms: 1500,
        });
        let progress = loop_progress_from_state(&state);
        assert_eq!(progress.role.as_deref(), Some("gate"));
        assert_eq!(progress.provider.as_deref(), Some("command"));
    }

    #[test]
    fn legacy_state_json_without_new_execution_fields_deserializes() {
        let legacy_json = r#"{
            "schema_version": 1,
            "run_id": "2026-11-30-legacy",
            "workflow": "wf",
            "status": "RUNNING",
            "sandbox": "bwrap",
            "current_cycle": 1,
            "max_cycles": 3,
            "heartbeat_at_ms": 1000,
            "last_activity_at_ms": 1000,
            "started_at_ms": 1000,
            "executions": [
                {
                    "cycle": 1,
                    "stage_id": "implement",
                    "role": "worker",
                    "provider": "claude",
                    "model": "haiku",
                    "started_at_ms": 1000,
                    "finished_at_ms": 2000,
                    "duration_ms": 1000,
                    "usage": {},
                    "verdict": null,
                    "outcome": "OK"
                }
            ],
            "active_stage": {
                "stage_id": "review",
                "role": "reviewer",
                "provider": "claude",
                "started_at_ms": 2000
            }
        }"#;
        let parsed = parse_state(legacy_json).unwrap();
        assert_eq!(parsed.executions.len(), 1);
        assert_eq!(parsed.executions[0].provider, Some(Provider::Claude));
        assert_eq!(parsed.executions[0].command, None);
        assert_eq!(parsed.executions[0].fallback_from, None);
        assert_eq!(parsed.executions[0].escalated_from_cycle, None);
        assert_eq!(parsed.executions[0].gate_retry, None);
        assert_eq!(
            parsed.active_stage.as_ref().and_then(|s| s.provider),
            Some(Provider::Claude)
        );
    }

    #[test]
    fn execution_gate_retry_round_trips_and_is_absent_when_none() {
        let mut state = sample_state(RunStatus::Running);
        state.executions.push(Execution {
            cycle: 1,
            stage_id: "gate".into(),
            role: String::new(),
            provider: None,
            model: None,
            model_source: None,
            command: Some("cargo test".into()),
            fallback_from: None,
            escalated_from_cycle: None,
            started_at_ms: 100,
            finished_at_ms: Some(200),
            duration_ms: 100,
            usage: Usage::default(),
            verdict: None,
            outcome: "FAIL".into(),
            error: Some("comando retornou código 101".into()),
            log_file: Some("gate.log".into()),
            stop: None,
            tool_silence: None,
            gate_retry: Some(2),
            tool_extensions: None,
            confidence: None,
        });
        let json = serde_json::to_string(&state).unwrap();
        assert!(json.contains("\"gate_retry\":2"), "{json}");
        assert_eq!(parse_state(&json).unwrap(), state);

        state.executions[0].gate_retry = None;
        let json_none = serde_json::to_string(&state).unwrap();
        assert!(!json_none.contains("gate_retry"), "{json_none}");
    }

    #[test]
    fn execution_confidence_round_trips_and_is_absent_when_none() {
        let mut state = sample_state(RunStatus::Running);
        state.executions.push(make_test_execution(
            1,
            "review",
            None,
            Some(Verdict::Pass),
            "OK",
        ));

        let json_none = serde_json::to_string(&state).unwrap();
        assert!(!json_none.contains("confidence"), "{json_none}");
        assert_eq!(
            parse_state(&json_none).unwrap().executions[0].confidence,
            None
        );

        state.executions[0].confidence = Some(Confidence::Low);
        let json_low = serde_json::to_string(&state).unwrap();
        assert!(json_low.contains("\"confidence\":\"LOW\""), "{json_low}");
        assert_eq!(
            parse_state(&json_low).unwrap().executions[0].confidence,
            Some(Confidence::Low)
        );
    }

    fn make_test_execution(
        cycle: u32,
        stage_id: &str,
        command: Option<&str>,
        verdict: Option<Verdict>,
        outcome: &str,
    ) -> Execution {
        Execution {
            cycle,
            stage_id: stage_id.to_string(),
            role: if command.is_some() {
                String::new()
            } else {
                "reviewer".to_string()
            },
            provider: if command.is_some() {
                None
            } else {
                Some(Provider::Claude)
            },
            model: None,
            model_source: None,
            command: command.map(str::to_string),
            fallback_from: None,
            escalated_from_cycle: None,
            started_at_ms: 100,
            finished_at_ms: Some(200),
            duration_ms: 100,
            usage: Usage::default(),
            verdict,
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

    #[test]
    fn build_result_receipt_keeps_all_files_and_latest_gates_preserving_order() {
        let mut s = sample_state(RunStatus::Pass);
        s.sandbox = "none".to_string();
        s.files = (0..15).map(|i| format!("src/file_{i}.rs")).collect();
        s.executions = vec![
            make_test_execution(1, "implement", None, None, "OK"),
            make_test_execution(1, "cmd_gate", Some("cargo test"), None, "FAIL"),
            make_test_execution(1, "review", None, Some(Verdict::Retry), "OK"),
            make_test_execution(2, "implement", None, None, "OK"),
            make_test_execution(2, "cmd_gate", Some("cargo test"), None, "PASS"),
            make_test_execution(2, "review", None, Some(Verdict::Pass), "OK"),
        ];

        let report_path = Path::new("/tmp/run-123/report.md");
        let receipt = build_result_receipt(&s, Some(report_path));

        assert_eq!(receipt.status, "PASS");
        assert_eq!(receipt.sandbox, "none");
        assert_eq!(
            receipt.report_path.as_deref(),
            Some("/tmp/run-123/report.md")
        );
        assert_eq!(receipt.files.len(), 15);
        assert_eq!(receipt.files[0], "src/file_0.rs");
        assert_eq!(receipt.files[14], "src/file_14.rs");

        assert_eq!(receipt.gates.len(), 2);
        assert_eq!(receipt.gates[0].stage_id, "cmd_gate");
        assert_eq!(receipt.gates[0].kind, "command");
        assert_eq!(receipt.gates[0].outcome, "PASS");
        assert_eq!(receipt.gates[0].verdict, None);
        assert_eq!(receipt.gates[0].cycle, 2);

        assert_eq!(receipt.gates[1].stage_id, "review");
        assert_eq!(receipt.gates[1].kind, "verdict");
        assert_eq!(receipt.gates[1].outcome, "OK");
        assert_eq!(receipt.gates[1].verdict.as_deref(), Some("PASS"));
        assert_eq!(receipt.gates[1].cycle, 2);
    }

    #[test]
    fn format_result_json_round_trips() {
        let mut s = sample_state(RunStatus::Pass);
        s.executions.push(make_test_execution(
            1,
            "cmd_gate",
            Some("cargo test"),
            None,
            "PASS",
        ));
        s.executions.push(make_test_execution(
            1,
            "review",
            None,
            Some(Verdict::Pass),
            "OK",
        ));

        let receipt = build_result_receipt(&s, Some(Path::new("/repo/.loops/r1/report.md")));
        let json = format_result_json(&receipt);
        let parsed: ResultReceipt = serde_json::from_str(&json).expect("valid JSON");
        assert_eq!(parsed, receipt);
    }

    #[test]
    fn format_result_yaml_escapes_special_characters_and_empty_strings() {
        let mut s = sample_state(RunStatus::Error);
        s.branch = None;
        s.files = vec![];
        s.summary = "falha: \"erro\" no passo #1".to_string();
        s.executions.push(make_test_execution(
            1,
            "cmd_gate",
            Some("cargo test"),
            None,
            "FAIL",
        ));

        let receipt = build_result_receipt(&s, None);
        let yaml = format_result_yaml(&receipt);

        assert!(yaml.contains("status: ERROR\n"), "{yaml}");
        assert!(!yaml.contains("branch:"), "{yaml}");
        assert!(!yaml.contains("report_path:"), "{yaml}");
        assert!(yaml.contains("files: []\n"), "{yaml}");
        assert!(
            yaml.contains("summary: \"falha: \\\"erro\\\" no passo #1\""),
            "{yaml}"
        );

        let mut empty_receipt = receipt;
        empty_receipt.summary = String::new();
        let empty_yaml = format_result_yaml(&empty_receipt);
        assert!(empty_yaml.contains("summary: \"\""), "{empty_yaml}");
    }

    #[test]
    fn resumed_from_deserializes_backward_compatibly_and_serializes_when_some() {
        let mut s = sample_state(RunStatus::Pass);
        s.resumed_from = None;
        let json_without = serde_json::to_string(&s).expect("serialize");
        assert!(
            !json_without.contains("resumed_from"),
            "None resumed_from should be omitted: {json_without}"
        );

        let parsed_without = parse_state(&json_without).expect("parse without resumed_from");
        assert_eq!(parsed_without.resumed_from, None);

        s.resumed_from = Some("20261201-120000-prev".to_string());
        let json_with = serde_json::to_string(&s).expect("serialize with resumed_from");
        assert!(
            json_with.contains("\"resumed_from\":\"20261201-120000-prev\""),
            "{json_with}"
        );
        let parsed_with = parse_state(&json_with).expect("parse with resumed_from");
        assert_eq!(
            parsed_with.resumed_from.as_deref(),
            Some("20261201-120000-prev")
        );

        let receipt = build_result_receipt(&s, None);
        assert_eq!(
            receipt.resumed_from.as_deref(),
            Some("20261201-120000-prev")
        );
        let yaml = format_result_yaml(&receipt);
        assert!(
            yaml.contains("resumed_from: \"20261201-120000-prev\"\n"),
            "{yaml}"
        );
    }

    #[test]
    fn legacy_disk_low_status_loads_as_paused_with_infra_failure_kind() {
        assert_eq!(RunStatus::Paused.exit_code(), 5);
        assert_eq!(RunStatus::Paused.as_str(), "PAUSED");

        let mut legacy = serde_json::to_value(sample_state(RunStatus::Error)).unwrap();
        legacy["status"] = serde_json::json!("DISK_LOW");
        legacy.as_object_mut().unwrap().remove("failure_kind");
        let raw = serde_json::to_string(&legacy).unwrap();

        let parsed = parse_state(&raw).expect("legacy DISK_LOW state must load");
        assert_eq!(parsed.status, RunStatus::Paused);
        assert_eq!(parsed.failure_kind, Some(FailureKind::Infra));

        let direct: RunState = serde_json::from_str(&raw).expect("direct serde must normalize too");
        assert_eq!(direct.status, RunStatus::Paused);
        assert_eq!(direct.failure_kind, Some(FailureKind::Infra));

        let serialized = serde_json::to_string(&parsed).unwrap();
        assert!(serialized.contains("\"status\":\"PAUSED\""), "{serialized}");
        assert!(
            serialized.contains("\"failure_kind\":\"infra\""),
            "{serialized}"
        );
    }

    #[test]
    fn failure_kind_round_trips_in_state_and_result_receipts() {
        assert_eq!(FailureKind::ToolTimeout.as_str(), "tool_timeout");
        assert_eq!(FailureKind::ModelTimeout.as_str(), "model_timeout");
        assert_eq!(FailureKind::Stalled.as_str(), "stalled");
        assert_eq!(FailureKind::ScopeViolation.as_str(), "scope_violation");
        assert_eq!(FailureKind::GateFailed.as_str(), "gate_failed");
        assert_eq!(FailureKind::ReviewRejected.as_str(), "review_rejected");
        assert_eq!(FailureKind::Infra.as_str(), "infra");
        assert_eq!(FailureKind::Cancelled.as_str(), "cancelled");

        let mut s = sample_state(RunStatus::Escalate);
        s.failure_kind = Some(FailureKind::ScopeViolation);
        let json = serde_json::to_string(&s).unwrap();
        assert!(
            json.contains("\"failure_kind\":\"scope_violation\""),
            "{json}"
        );
        assert_eq!(parse_state(&json).unwrap().failure_kind, s.failure_kind);

        let receipt = build_result_receipt(&s, None);
        assert_eq!(receipt.failure_kind, Some(FailureKind::ScopeViolation));
        let receipt_json = format_result_json(&receipt);
        assert!(
            receipt_json.contains("\"failure_kind\": \"scope_violation\""),
            "{receipt_json}"
        );
        let yaml = format_result_yaml(&receipt);
        assert!(yaml.contains("failure_kind: scope_violation\n"), "{yaml}");

        let pass = build_result_receipt(&sample_state(RunStatus::Pass), None);
        assert_eq!(pass.failure_kind, None);
        assert!(
            !format_result_yaml(&pass).contains("failure_kind"),
            "a PASS receipt must not expose a failure kind"
        );
        assert!(
            !format_result_json(&pass).contains("failure_kind"),
            "a PASS receipt must not expose a failure kind"
        );
    }

    #[test]
    fn stop_diagnostic_splits_open_tools_from_model_silence() {
        let mut stop = wedged_stop();
        assert!(stop.has_open_tool(), "running_tools names a tool");

        stop.running_tools = Some(Vec::new());
        stop.processes.clear();
        assert!(!stop.has_open_tool(), "no tool and no late process");

        stop.processes.push(StopProcess {
            name: "late_tool.sh".into(),
            age_ms: 100,
            cpu_ms: 5,
            after_last_output: true,
        });
        assert!(stop.has_open_tool(), "a late process hints at a tool");
    }

    #[test]
    fn failure_kind_no_progress_and_budget_exceeded_roundtrip_and_from_db_str() {
        for (kind, expected) in [
            (FailureKind::NoProgress, "no_progress"),
            (FailureKind::BudgetExceeded, "budget_exceeded"),
            (FailureKind::ToolTimeout, "tool_timeout"),
            (FailureKind::ModelTimeout, "model_timeout"),
            (FailureKind::Stalled, "stalled"),
            (FailureKind::ScopeViolation, "scope_violation"),
            (FailureKind::GateFailed, "gate_failed"),
            (FailureKind::ReviewRejected, "review_rejected"),
            (FailureKind::Infra, "infra"),
            (FailureKind::Cancelled, "cancelled"),
        ] {
            assert_eq!(kind.as_str(), expected);
            assert_eq!(FailureKind::from_db_str(expected), Some(kind));
            let json = serde_json::to_string(&kind).unwrap();
            assert_eq!(json, format!("\"{expected}\""));
            let back: FailureKind = serde_json::from_str(&json).unwrap();
            assert_eq!(back, kind);
        }
        assert_eq!(FailureKind::from_db_str("unknown"), None);
    }
}
