use crate::config::CockpitConfig;
use crate::config::CockpitPaths;
use crate::herdr::HerdrClient;
use crate::loops::agy_notice::{agy_gate, is_yes, workflow_uses_agy, AgyGate, AGY_NOTICE};
use crate::loops::artifacts::{
    CAMPAIGN_CONTEXT_ARTIFACT, MAX_ARTIFACT_BYTES, MAX_CAMPAIGN_CONTEXT_BYTES,
};
use crate::loops::build_cache::{
    acquire_cache_lease, cargo_registry_src_dirs, clean_all_caches, clean_project_cache,
    detect_rustc_version, inspect_cache_status, project_id_for_git_dir, promote_from_overlay,
    BuildCacheLease, BUILD_CACHE_MOUNT_POINT,
};
use crate::loops::caches::{
    clean_all_project_caches, clean_project_caches, clone_caches_from_parent_run,
    compute_cache_key, inspect_project_cache_status, load_run_cache_overlays,
    promote_workspace_caches, save_run_cache_overlays, seed_workspace_caches, ProjectCacheLease,
    WorkspaceCacheOverlay, CACHE_OVERLAYS_DIR_NAME,
};
use crate::loops::config::{
    allow_unsandboxed_warning, build_cache_warning, check_home_ro_does_not_reach,
    effective_max_project_size_bytes, load_project_loops_config, parse_duration_secs,
    parse_loops_config, BuildCacheConfig, BuildCachePromote, DirtyTreeCheck, LoopsConfig,
    PreflightConfig, PreflightMode, ProjectCachesConfig, RetentionConfig, RoutingConfig,
    SandboxConfig, DEFAULT_MAX_CONCURRENT, DEFAULT_MAX_HEAVY, DEFAULT_WARN_BEFORE_TIMEOUT_SECS,
    DEFAULT_WARN_STALL_SECS,
};
use crate::loops::disk::{
    apply_on_finish_retention, check_loops_dir_warnings, check_min_free_disk,
    discover_orphan_run_dirs, format_bytes_human, free_disk_bytes, measure_path_disk_usage,
    prune_runs, render_du_table, run_gc, GcActionKind, GcRunCandidate, LoopDuReport, RunDuEntry,
    SystemDiskSpaceProbe,
};
use crate::loops::engine::{
    Engine, EngineConfig, EvidenceRecorder, ExecutionMode, ProcessStageRunner,
};
use crate::loops::evidence::{
    compute_account_identity, compute_executable_identity, hex_decode_32, hex_encode,
    AccountIdentityInput, CliIdentity, EvidenceStore,
};
use crate::loops::free_check::{
    is_model_listed, plan_preflight, run_free_checks_with_options, ClaudeStatus, FreeCheck, Listed,
    PiAccount, PlanAction, PlannedCheck, ProviderFreeOutcome, AGY_ABSENT_REASON,
    AGY_ABSENT_REASON_UNSANDBOXED,
};
use crate::loops::heavy_queue::FlockHeavyQueue;
use crate::loops::home_promote::{promote_home_downloads, prune_regenerable_home_overlay_dirs};
use crate::loops::infra::{self, InfraPause, InfraPauseSink, PauseLatch};
use crate::loops::inspect::{build_logs_json, build_run_inspect, render_run_inspect_human};
use crate::loops::layout::{
    detect_worktree_divergences, format_worktree_divergence_warnings,
    load_project_models_with_fallback, open_dir_nofollow_from_root, read_regular_file_at,
    LoopsRoots,
};
use crate::loops::live_watch::{
    detect_running_tools, load_watch_config, read_log_tail, watch_loop, WatchOptions,
};
use crate::loops::models::{
    check_project_models_references, is_confirmed, parse_use_flag, record_confirmation,
    resolve_workflow, write_default_in_toml_file, ModelChoice, ModelSource, ProjectModels,
    StageResolution, WorkflowOrigin,
};
use crate::loops::preflight::{
    probe_targets_split, probe_targets_split_for_start, run_preflight_with_options, ProbeFailure,
    ProbeMethod, ProbeRecord, ProbeTarget,
};
use crate::loops::process::SystemClock;
use crate::loops::report::render_report_with_secrets;
use crate::loops::routing::{apply_auto_demote, RoutingNotice};
use crate::loops::sandbox::{
    pi_managed_install, resolve_agy_credential, unsandboxed_agy_env, wrap_for_command,
    AgyCredentialSource, BuildCacheMount, BwrapSandbox, InheritedSandbox, NoSandbox, PiInstall,
    Sandbox, AGY_TOKEN_FILE,
};
use crate::loops::state::{
    build_result_receipt, format_result, format_result_json, format_result_yaml, load_state,
    redact_loop_text, result_line_one, sanitize_single_line, CallerInfo, FailureKind,
    ResultReceipt, ReworkMetrics, RunState, RunStatus, Usage,
};
use crate::loops::usage_report::{
    compute_cost_benefit, compute_loop_stats_with_filter, load_stats_runs, parse_since_ms,
    parse_until_ms, render_cost_benefit_csv, render_cost_benefit_table, render_loop_stats_csv,
    render_loop_stats_table, stop_kind_for_execution, StatsFilter, StatsGroupBy,
};
use crate::loops::watch::{
    current_process_identity, reconcile_run_state, LinuxProcTable, ProcTable, ENGINE_START_GRACE_MS,
};
use crate::loops::workflow::{
    effective_warn_stall_secs, is_valid_role_name, is_valid_slug, is_valid_stage_id,
    parse_workflow_unresolved, Provider, RoleDefaults, UnresolvedWorkflow, Workflow,
    DEFAULT_MAX_CYCLES, DEFAULT_MAX_DURATION_SECS, DEFAULT_ROLES, DEFAULT_STAGE_TIMEOUT_SECS,
    DEFAULT_STALL_SECS, DEFAULT_TOOL_STALL_SECS, PRESET_WORKFLOWS,
};
use crate::loops::workspace::{FrozenWorkspaceMeta, GitWorkspace, Workspace};
use crate::model::{IpcOp, IpcRequest};
use crate::orch::store::{
    LoopRunHistoryRecord, LoopRunRecord, LoopStageExecutionRecord, OrchStore,
};
use crate::runtime::{Multiplexer, SpawnRequest};
use anyhow::{bail, Context, Result};
use clap::Subcommand;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::CString;
use std::fmt::Write as _;
use std::fs::{self, File, OpenOptions};
use std::io::{IsTerminal, Read, Write};
use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub const EXIT_PASS: i32 = 0;
pub const EXIT_ERROR: i32 = 1;
pub const EXIT_USAGE: i32 = 2;
pub const EXIT_ESCALATE: i32 = 3;
pub const EXIT_CANCELLED: i32 = 4;
pub const EXIT_DISK_LOW: i32 = 5;

const MAX_INPUT_FILE_BYTES: usize = 1024 * 1024;
const MAX_WORKFLOW_TOML_BYTES: usize = 256 * 1024;
const MAX_ROLE_MD_BYTES: usize = 1024 * 1024;
const MAX_FROZEN_BYTES: usize = 8 * 1024 * 1024;
const MAX_LOG_PRINT_BYTES: usize = 64 * 1024 * 1024;
const OPENCODE_KEY_START: &str = "\x1eTCHELVIS_OPENCODE_KEY_START\x1e";
const OPENCODE_KEY_END: &str = "\x1eTCHELVIS_OPENCODE_KEY_END\x1e";
const OPENCODE_SHELL_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, Subcommand)]
pub enum LoopCommands {
    /// Initialize <repo>/.loops/ (or ~/.config/tchelvis/loops.toml with --global)
    Init {
        /// Initialize only <repo>/.loops/ (default)
        #[arg(long, conflicts_with = "global")]
        local: bool,
        /// Initialize ~/.config/tchelvis/loops.toml (and <repo>/.loops/ when inside a git repo)
        #[arg(long, conflicts_with = "local")]
        global: bool,
    },
    /// Create a new loop in .loops/loops/<name>.toml
    New {
        /// Loop name ([a-z0-9-]+)
        name: String,
        /// Comma-separated list of stage roles in order
        #[arg(long, required = true, value_delimiter = ',')]
        stages: Vec<String>,
    },
    /// List available loops or recorded runs (--runs / --active)
    List {
        /// List recorded runs instead of loops
        #[arg(long)]
        runs: bool,
        /// List only currently active runs
        #[arg(long)]
        active: bool,
        /// Include runs from every project (and orphan runs whose origin worktree is gone)
        #[arg(long)]
        all: bool,
    },
    /// Validate loop, config, models, and sandbox (no tokens spent unless --live)
    Check {
        /// Loop name
        workflow: String,
        /// Also run live preflight probes on the loop models
        #[arg(long)]
        live: bool,
        /// Override CLI/model for a stage (stage=cli[:model])
        #[arg(long = "use")]
        use_overrides: Vec<String>,
        /// Validate that the workflow providers expose the structured interactive protocol
        #[arg(long)]
        interactive: bool,
    },
    /// Inspect or configure models per loop and role
    #[command(args_conflicts_with_subcommands = true)]
    Models {
        #[command(subcommand)]
        action: Option<ModelsSubcommand>,
        /// Loop name (`tchelvis loop models <workflow>`)
        workflow: Option<String>,
    },
    /// Check CLI accounts or open official login via Herdr
    #[command(args_conflicts_with_subcommands = true)]
    Auth {
        #[command(subcommand)]
        action: Option<AuthSubcommand>,
    },
    /// Run a multi-agent loop in a sandbox
    Run {
        /// Loop name (optional when --ticket or --input-file defines workflow/loop_profile)
        workflow: Option<String>,
        /// Task/prompt (mutually exclusive with --input-file)
        prompt: Option<String>,
        /// Read the task/prompt from a file (mutually exclusive with prompt)
        #[arg(long, conflicts_with = "prompt")]
        input_file: Option<PathBuf>,
        /// Start from HEAD commit even with uncommitted changes
        #[arg(long)]
        from_head: bool,
        /// Start from a specific git reference (branch, tag, or commit)
        #[arg(long, conflicts_with = "from_head")]
        from_ref: Option<String>,
        /// Require a completely clean working tree (disables dirty_tree_ignore / from_head)
        #[arg(long, conflicts_with = "from_head")]
        strict: bool,
        /// Maximum number of cycles (1..=20)
        #[arg(long)]
        max_cycles: Option<u32>,
        /// Maximum total turns across LLM stages in this run (>= 1)
        #[arg(long)]
        max_turns: Option<u64>,
        /// Maximum total tokens (input + output) across LLM stages in this run (>= 1)
        #[arg(long)]
        max_tokens: Option<u64>,
        /// Maximum total USD cost across LLM stages in this run (> 0)
        #[arg(long)]
        max_cost_usd: Option<f64>,
        /// Override CLI/model for a stage (stage=cli[:model])
        #[arg(long = "use")]
        use_overrides: Vec<String>,
        /// Run LLM stages as long-lived structured sessions (no PTY)
        #[arg(long)]
        interactive: bool,
        /// Start the engine in a Herdr terminal and return only the RUN_ID
        #[arg(long)]
        detach: bool,
        /// Terminal/pane to notify when the loop finishes (or set TCHELVIS_CALLER)
        #[arg(long)]
        caller: Option<String>,
        /// Show extra progress details during execution
        #[arg(long)]
        verbose: bool,
        /// Link the run to a ticket in orch.db (loads briefing and gate_cmds)
        #[arg(long)]
        ticket: Option<String>,
        /// Extra commands to inject into the loop gate stage (repeatable)
        #[arg(long = "gate-cmd")]
        gate_cmds: Vec<String>,
        /// Also run `[[gate.smoke]]` gates with scope = "integration_only"
        #[arg(long)]
        smoke: bool,
        /// Publica/commita a branch do loop apenas se o loop terminar em PASS
        #[arg(long)]
        commit_on_pass: bool,
        /// Use this run id instead of generating one (internal: workflow executor)
        #[arg(long, hide = true)]
        run_id: Option<String>,
    },
    /// Resume an unfinished run (ESCALATE, ERROR, STALLED, PAUSED, or CANCELLED) from its saved branch/state
    Resume {
        /// Previous run ID (omit with --all-paused)
        #[arg(required_unless_present = "all_paused", conflicts_with = "all_paused")]
        run_id: Option<String>,
        /// Clear resolved infrastructure pauses and resume every PAUSED run
        #[arg(long)]
        all_paused: bool,
        /// Number of extra cycles beyond the previous limit (conflicts with --max-cycles)
        #[arg(long, conflicts_with = "max_cycles")]
        extra_cycles: Option<u32>,
        /// New maximum cycle limit (1..=20; conflicts with --extra-cycles)
        #[arg(long, conflicts_with = "extra_cycles")]
        max_cycles: Option<u32>,
        /// Override CLI/model for a stage (stage=cli[:model])
        #[arg(long = "use")]
        use_overrides: Vec<String>,
        /// Manual guidance to inject alongside the last feedback (conflicts with --note-file)
        #[arg(long, conflicts_with = "note_file")]
        note: Option<String>,
        /// File with manual guidance to inject alongside the last feedback (conflicts with --note)
        #[arg(long, conflicts_with = "note")]
        note_file: Option<PathBuf>,
        /// Explicitly resume starting from this loop stage
        #[arg(long)]
        from_stage: Option<String>,
        /// Run LLM stages as long-lived structured sessions (no PTY)
        #[arg(long)]
        interactive: bool,
        /// Start the engine in a Herdr terminal and return only the new RUN_ID
        #[arg(long)]
        detach: bool,
        /// Terminal/pane to notify when the loop finishes (or set TCHELVIS_CALLER)
        #[arg(long)]
        caller: Option<String>,
        /// Show extra progress details during execution
        #[arg(long)]
        verbose: bool,
    },
    /// Show the status of a run
    Status {
        /// Run ID (optional; uses the most recent run if omitted)
        run_id: Option<String>,
        /// Output as JSON
        #[arg(long)]
        json: bool,
    },
    /// Inspect detailed state, artifacts, logs, and diagnostics for a run
    Inspect {
        /// Run ID (optional; uses the most recent run if omitted)
        run_id: Option<String>,
        /// Output as JSON
        #[arg(long)]
        json: bool,
    },
    /// Print the 5-line summary output (or structured receipt --json/--yaml) for a run
    Result {
        /// Run ID (optional; uses the most recent run if omitted)
        run_id: Option<String>,
        /// Emit compact structured receipt in JSON
        #[arg(long, conflicts_with = "yaml")]
        json: bool,
        /// Emit compact structured receipt in YAML
        #[arg(long, conflicts_with = "json")]
        yaml: bool,
    },
    /// Aggregate usage, cost, cache hits, and stalls from .loops/loop-usage/
    Stats {
        /// Filter runs starting from this date (YYYY-MM-DD or RFC3339)
        #[arg(long)]
        since: Option<String>,
        /// Filter runs starting up to this date (YYYY-MM-DD or RFC3339)
        #[arg(long)]
        until: Option<String>,
        /// Filter by project root or project directory name
        #[arg(long)]
        project: Option<String>,
        /// Filter by campaign ID
        #[arg(long)]
        campaign: Option<String>,
        /// Filter by workflow name
        #[arg(long)]
        workflow: Option<String>,
        /// Filter by model used in at least one stage
        #[arg(long)]
        model: Option<String>,
        /// Filter by final status (PASS, ERROR, ESCALATE, CANCELLED, ...)
        #[arg(long)]
        status: Option<String>,
        /// Filter by failure kind (tool_timeout, gate_failed, ...)
        #[arg(long = "failure-kind")]
        failure_kind: Option<String>,
        /// Grouping dimension
        #[arg(long, value_enum, default_value_t = StatsGroupByArg::Workflow)]
        by: StatsGroupByArg,
        /// Show PASS rate, median duration, average cycles and average cost per PASS
        #[arg(long = "cost-benefit")]
        cost_benefit: bool,
        /// Output as JSON
        #[arg(long, conflicts_with = "csv")]
        json: bool,
        /// Output as CSV
        #[arg(long, conflicts_with = "json")]
        csv: bool,
    },
    /// Show the logs of a run
    Logs {
        /// Run ID (optional; uses the most recent run if omitted)
        run_id: Option<String>,
        /// Filter by stage ID
        #[arg(long)]
        stage: Option<String>,
        /// Output as JSON
        #[arg(long)]
        json: bool,
    },
    /// Show the generated report.md for a run
    Report {
        /// Run ID (optional; uses the most recent run if omitted)
        run_id: Option<String>,
    },
    /// Follow a running loop live: active stage, tool, time budget and last log lines
    Watch {
        /// Run ID (optional; uses the most recent run if omitted)
        run_id: Option<String>,
    },
    /// Request cancellation of an in-progress run (SIGINT to the engine)
    Stop {
        /// Run ID (optional; if omitted, uses the single active run in the current repository)
        run_id: Option<String>,
    },
    /// Remove disk artifacts and workspaces of finished runs (keeps branches and build cache)
    Clean {
        /// Specific run ID to clean (optional; cleans all finished runs if omitted)
        run_id: Option<String>,
        /// Confirm without interactive prompt
        #[arg(long)]
        yes: bool,
        /// Also remove the run's structured records from orch.db
        #[arg(long)]
        purge: bool,
    },
    /// Warm the build cache for the current project by running configured warm_cmds
    Warm {
        /// Git reference (branch, tag, or commit) to build from (defaults to HEAD)
        #[arg(long = "ref")]
        git_ref: Option<String>,
    },
    /// Inspect or explicitly clear/promote the build cache
    Cache {
        #[command(subcommand)]
        action: CacheSubcommand,
    },
    /// Apply retention policy and reclaim caches from old runs
    Gc {
        /// Show what would be removed without deleting anything
        #[arg(long)]
        dry_run: bool,
    },
    /// Remove old finished loop state directories (keeps logs/metadata in orch.db and .loops/runs)
    Prune {
        /// Keep at most the N most recent finished runs
        #[arg(long)]
        keep_last: Option<usize>,
        /// Remove finished runs older than this duration (e.g. 7d, 48h, 2w)
        #[arg(long)]
        older_than: Option<String>,
        /// Also include orphan directories in <state_dir>/loops/ missing from orch.db
        #[arg(long)]
        include_orphans: bool,
        /// Show what would be removed without deleting anything
        #[arg(long)]
        dry_run: bool,
    },
    /// Show real disk usage (accounting for compression and reflinks), reclaimable size, and age per run
    Du {
        /// Output as JSON
        #[arg(long)]
        json: bool,
    },
    /// Internal entry point for detached execution via Herdr
    #[command(hide = true)]
    Engine {
        /// Previously prepared run ID
        run_id: String,
    },
}

#[derive(Debug, Subcommand)]
pub enum CacheSubcommand {
    /// Show build cache status for the current project
    Status,
    /// Promote caches from a finished run into the project's base cache
    Promote {
        /// Run ID whose caches should be promoted
        run_id: String,
    },
    /// Explicitly remove the build cache for the current project (or --all projects)
    Clean {
        /// Remove build caches for all projects
        #[arg(long)]
        all: bool,
        /// Confirm without interactive prompt
        #[arg(long)]
        yes: bool,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum StatsGroupByArg {
    Workflow,
    Provider,
    Model,
    #[value(name = "failure_kind", alias = "failure-kind")]
    FailureKind,
    Project,
    Campaign,
}

impl From<StatsGroupByArg> for StatsGroupBy {
    fn from(v: StatsGroupByArg) -> Self {
        match v {
            StatsGroupByArg::Workflow => Self::Workflow,
            StatsGroupByArg::Provider => Self::Provider,
            StatsGroupByArg::Model => Self::Model,
            StatsGroupByArg::FailureKind => Self::FailureKind,
            StatsGroupByArg::Project => Self::Project,
            StatsGroupByArg::Campaign => Self::Campaign,
        }
    }
}

#[derive(Debug, Subcommand)]
pub enum ModelsSubcommand {
    /// Set a role default in .loops/models.toml (--project) or ~/.config/tchelvis/loops.toml (--global)
    Set {
        /// Specification role=cli[:model]
        spec: String,
        /// Write to <repo>/.loops/models.toml
        #[arg(long, conflicts_with = "global")]
        project: bool,
        /// Write to ~/.config/tchelvis/loops.toml
        #[arg(long, conflicts_with = "project")]
        global: bool,
    },
    /// Record confirmation for repository-defined models in this loop
    Confirm {
        /// Loop name
        workflow: String,
    },
}

#[derive(Debug, Subcommand)]
pub enum AuthSubcommand {
    /// Open an official login session in a Herdr terminal for <cli> (claude|agy|opencode|pi)
    Login {
        /// Target CLI (claude|agy|opencode|pi)
        cli: String,
        /// Provider for 'pi' (e.g. opencode-go); required only with cli = pi
        #[arg(value_name = "provider")]
        provider: Option<String>,
    },
}

fn default_frozen_max_heavy() -> u32 {
    DEFAULT_MAX_HEAVY
}

fn default_warn_before_timeout_secs() -> u64 {
    DEFAULT_WARN_BEFORE_TIMEOUT_SECS
}

#[derive(Debug, Serialize, Deserialize)]
struct FrozenRunConfig {
    run_id: String,
    workflow: Workflow,
    roles: BTreeMap<String, String>,
    input_prompt: String,
    sandbox_kind: String,
    sandbox: SandboxConfig,
    env_pass: Vec<String>,
    sandbox_exposures: Vec<String>,
    branch: String,
    base_commit: Option<String>,
    caller: Option<CallerInfo>,
    model_sources: BTreeMap<String, ModelSource>,
    preflight: Vec<ProbeRecord>,
    #[serde(default)]
    evidence_identities: BTreeMap<Provider, CliIdentity>,
    #[serde(default)]
    evidence_salt: Option<String>,
    workspace: FrozenWorkspaceMeta,
    /// `PATH` the CLIs were verified with: a Herdr terminal has its own.
    path: Option<String>,
    #[serde(default)]
    execution_mode: ExecutionMode,
    #[serde(default = "default_warn_before_timeout_secs")]
    warn_before_timeout_secs: u64,
    #[serde(default)]
    warn_stall_secs: u64,
    #[serde(default)]
    expected_build_secs: Option<u64>,
    #[serde(default)]
    start_cycle: Option<u32>,
    #[serde(default)]
    start_stage: Option<String>,
    #[serde(default)]
    resumed_from: Option<String>,
    #[serde(default)]
    parent_branch: Option<String>,
    #[serde(default)]
    allowed_files: Vec<String>,
    #[serde(default)]
    scope_ignore: Vec<String>,
    #[serde(default)]
    domain_skills: BTreeMap<String, String>,
    #[serde(default)]
    build_cache: Option<BuildCacheConfig>,
    #[serde(default)]
    build_cache_project_id: Option<String>,
    #[serde(default)]
    project_caches: Option<ProjectCachesConfig>,
    #[serde(default)]
    project_id: Option<String>,
    #[serde(default)]
    retention: RetentionConfig,
    #[serde(default = "default_frozen_max_heavy")]
    max_heavy: u32,
    #[serde(default)]
    inherited_caches: bool,
    #[serde(default)]
    routing_notices: Vec<RoutingNotice>,
    #[serde(default)]
    sticky_stages: Vec<String>,
    #[serde(default)]
    force_start_stage: bool,
    #[serde(default)]
    rejected_trees: Vec<String>,
    #[serde(default)]
    had_prior_retry: bool,
    #[serde(default)]
    critic_sensitive_paths: Vec<String>,
}

struct TempDirGuard(PathBuf);

impl TempDirGuard {
    fn create(path: PathBuf) -> Result<Self> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let mut builder = fs::DirBuilder::new();
        builder.mode(0o700);
        builder
            .create(&path)
            .with_context(|| format!("falha ao criar diretório temporário {}", path.display()))?;
        Ok(Self(path))
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = remove_tree_forcing_perms(&self.0);
    }
}

struct FlockGuard {
    file: File,
}

impl FlockGuard {
    fn try_lock_exclusive(path: &Path) -> Result<Self> {
        let mut file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .mode(0o600)
            .open(path)
            .with_context(|| format!("falha ao abrir trava {}", path.display()))?;
        let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if rc != 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::WouldBlock {
                bail!("já existe um motor em execução para este loop");
            }
            bail!("falha ao adquirir trava em {}: {err}", path.display());
        }
        let (pid, ticks) = current_process_identity();
        let _ = file.set_len(0);
        let _ = writeln!(file, "{pid}:{}", ticks.unwrap_or(0));
        let _ = file.flush();
        Ok(Self { file })
    }

    fn is_locked(path: &Path) -> bool {
        let Ok(file) = OpenOptions::new().read(true).write(true).open(path) else {
            return false;
        };
        let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if rc == 0 {
            let _ = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_UN) };
            false
        } else {
            std::io::Error::last_os_error().kind() == std::io::ErrorKind::WouldBlock
        }
    }
}

impl Drop for FlockGuard {
    fn drop(&mut self) {
        let _ = unsafe { libc::flock(self.file.as_raw_fd(), libc::LOCK_UN) };
    }
}

#[derive(Debug)]
struct LoopError {
    code: i32,
    message: String,
}

impl LoopError {
    fn usage(msg: impl Into<String>) -> Self {
        Self {
            code: EXIT_USAGE,
            message: msg.into(),
        }
    }

    fn err(msg: impl Into<String>) -> Self {
        Self {
            code: EXIT_ERROR,
            message: msg.into(),
        }
    }

    fn cancelled(msg: impl Into<String>) -> Self {
        Self {
            code: EXIT_CANCELLED,
            message: msg.into(),
        }
    }

    fn disk_low(msg: impl Into<String>) -> Self {
        Self {
            code: EXIT_DISK_LOW,
            message: msg.into(),
        }
    }
}

pub fn validate_run_id(run_id: &str) -> Result<(), String> {
    if run_id.is_empty()
        || run_id.len() > 64
        || !run_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return Err(format!(
            "run_id inválido '{run_id}' (use apenas [a-zA-Z0-9_-], até 64 caracteres)"
        ));
    }
    Ok(())
}

fn unix_now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn generate_run_id() -> String {
    let ts = chrono::Local::now().format("%Y%m%d-%H%M%S");
    let mut bytes = [0u8; 2];
    if let Ok(mut f) = File::open("/dev/urandom") {
        let _ = f.read_exact(&mut bytes);
    } else {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.subsec_nanos())
            .unwrap_or(0);
        bytes[0] = (nanos & 0xff) as u8;
        bytes[1] = ((nanos >> 8) ^ std::process::id()) as u8;
    }
    format!("{ts}-{:02x}{:02x}", bytes[0], bytes[1])
}

fn find_git_repo_root() -> Result<PathBuf> {
    let mut cmd = Command::new("git");
    for (name, _) in std::env::vars_os() {
        let s = name.to_string_lossy();
        if s.starts_with("GIT_")
            && !matches!(
                s.as_ref(),
                "GIT_CONFIG_GLOBAL" | "GIT_CONFIG_SYSTEM" | "GIT_CONFIG_NOSYSTEM"
            )
        {
            cmd.env_remove(name);
        }
    }
    cmd.args(["rev-parse", "--show-toplevel"]);
    let out = cmd.output().context("falha ao executar git rev-parse")?;
    if !out.status.success() {
        bail!("diretório atual não está dentro de um repositório git");
    }
    let root = PathBuf::from(String::from_utf8_lossy(&out.stdout).trim());
    Ok(fs::canonicalize(&root).unwrap_or(root))
}

fn try_find_git_repo_root() -> Option<PathBuf> {
    find_git_repo_root().ok()
}

fn find_in_path(bin: &str) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let cand = dir.join(bin);
        if let Ok(meta) = fs::metadata(&cand) {
            if meta.is_file() && (meta.permissions().mode() & 0o111) != 0 {
                return Some(cand);
            }
        }
    }
    None
}

fn read_regular_file_nofollow(path: &Path, max_bytes: usize) -> Result<String> {
    String::from_utf8(read_regular_bytes_nofollow(path, max_bytes)?)
        .with_context(|| format!("'{}' não é UTF-8 válido", path.display()))
}

fn read_regular_bytes_nofollow(path: &Path, max_bytes: usize) -> Result<Vec<u8>> {
    let raw_path = path.to_str().context("caminho não UTF-8")?;
    let c_path = CString::new(raw_path)?;
    let fd = unsafe {
        libc::open(
            c_path.as_ptr(),
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        let err = std::io::Error::last_os_error();
        if err.raw_os_error() == Some(libc::ELOOP) {
            bail!("'{}' é um link simbólico e foi recusado", path.display());
        }
        return Err(err).with_context(|| format!("falha ao abrir '{}'", path.display()));
    }
    let owned = unsafe { OwnedFd::from_raw_fd(fd) };
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(owned.as_raw_fd(), &mut st) } < 0 {
        return Err(std::io::Error::last_os_error())
            .with_context(|| format!("falha ao inspecionar '{}'", path.display()));
    }
    if (st.st_mode & libc::S_IFMT) != libc::S_IFREG {
        bail!("'{}' não é um arquivo regular", path.display());
    }
    if st.st_size < 0 || st.st_size as usize > max_bytes {
        bail!(
            "'{}' excede o tamanho máximo permitido ({max_bytes} bytes)",
            path.display()
        );
    }
    let file = File::from(owned);
    let mut buf = Vec::with_capacity(st.st_size as usize);
    file.take((max_bytes + 1) as u64)
        .read_to_end(&mut buf)
        .with_context(|| format!("falha ao ler '{}'", path.display()))?;
    if buf.len() > max_bytes {
        bail!(
            "'{}' excede o tamanho máximo permitido ({max_bytes} bytes)",
            path.display()
        );
    }
    Ok(buf)
}

/// Directory holding a ticket's feature files, taken from its source markdown path.
fn feature_context_dir(ticket: &crate::tickets::TicketRecord) -> Option<PathBuf> {
    ticket
        .source_path
        .as_deref()
        .and_then(|src| Path::new(src).parent())
        .filter(|dir| dir.is_dir())
        .map(Path::to_path_buf)
}

/// Renders the shared context of a feature: `_common.md` plus sibling files whose
/// frontmatter declares `kind: context`. Underscore-prefixed files are never tickets.
fn collect_campaign_context(feature_dir: &Path) -> Result<Option<String>> {
    if !feature_dir.is_dir() {
        return Ok(None);
    }
    let mut parts: Vec<(String, String)> = Vec::new();
    let common = feature_dir.join("_common.md");
    if common.symlink_metadata().is_ok() {
        let content = read_regular_file_nofollow(&common, MAX_CAMPAIGN_CONTEXT_BYTES)
            .with_context(|| format!("falha ao ler contexto compartilhado {}", common.display()))?;
        parts.push(("_common.md".to_string(), content));
    }

    let mut candidates: Vec<PathBuf> = fs::read_dir(feature_dir)
        .with_context(|| {
            format!(
                "falha ao listar diretório da feature {}",
                feature_dir.display()
            )
        })?
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            path.extension().and_then(|e| e.to_str()) == Some("md")
                && path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| !n.starts_with('_'))
        })
        .collect();
    candidates.sort();

    for path in candidates {
        // A regular ticket that cannot be read is not context: leave it to `ticket sync`.
        let Ok(raw) = read_regular_file_nofollow(&path, MAX_CAMPAIGN_CONTEXT_BYTES) else {
            continue;
        };
        if !crate::tickets::markdown::declares_shared_context(&raw) {
            continue;
        }
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("context.md")
            .to_string();
        parts.push((name, raw));
    }

    if parts.is_empty() {
        return Ok(None);
    }
    let mut rendered = String::from("# Contexto compartilhado da feature\n\n");
    for (name, content) in parts {
        let _ = writeln!(rendered, "## {name}\n\n{}\n", content.trim_end());
    }
    if rendered.len() > MAX_CAMPAIGN_CONTEXT_BYTES {
        bail!(
            "contexto compartilhado da feature excede o limite de {MAX_CAMPAIGN_CONTEXT_BYTES} bytes"
        );
    }
    Ok(Some(rendered))
}

/// Writes the feature's shared context into the run directory so every stage receives it.
/// Returns `true` when a `campaign-context.md` artifact was created.
fn write_campaign_context(run_dir: &Path, ticket: &crate::tickets::TicketRecord) -> Result<bool> {
    let Some(feature_dir) = feature_context_dir(ticket) else {
        return Ok(false);
    };
    let Some(context) = collect_campaign_context(&feature_dir)? else {
        return Ok(false);
    };
    write_private_atomic(&run_dir.join(CAMPAIGN_CONTEXT_ARTIFACT), context.as_bytes())
        .with_context(|| "falha ao gravar campaign-context.md")?;
    Ok(true)
}

fn ensure_dir_no_symlink(root: &Path, segments: &[&str]) -> Result<PathBuf> {
    let mut cur = root.to_path_buf();
    for seg in segments {
        cur = cur.join(seg);
        match fs::symlink_metadata(&cur) {
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    bail!("'{}' é um link simbólico e foi recusado", cur.display());
                }
                if !meta.file_type().is_dir() {
                    bail!("'{}' já existe e não é um diretório", cur.display());
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                fs::create_dir(&cur)
                    .with_context(|| format!("falha ao criar diretório {}", cur.display()))?;
            }
            Err(err) => {
                return Err(err).with_context(|| format!("falha ao verificar {}", cur.display()));
            }
        }
    }
    Ok(cur)
}

fn write_if_absent_nofollow(path: &Path, content: &str, mode: u32) -> Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                bail!("'{}' é um link simbólico e foi recusado", path.display());
            }
            return Ok(false);
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => {
            return Err(err).with_context(|| format!("falha ao verificar {}", path.display()));
        }
    }
    let mut file = OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(mode)
        .open(path)
        .with_context(|| format!("falha ao criar {}", path.display()))?;
    file.write_all(content.as_bytes())?;
    file.sync_all()?;
    Ok(true)
}

fn write_private_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .context("caminho inválido")?;
    fs::create_dir_all(parent)?;
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .context("nome de arquivo inválido")?;
    let tmp_path = parent.join(format!(".{file_name}.tmp.{}", std::process::id()));
    let mut file = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .mode(0o600)
        .open(&tmp_path)
        .with_context(|| format!("falha ao criar temporário {}", tmp_path.display()))?;
    file.write_all(bytes)?;
    file.sync_all()?;
    fs::set_permissions(&tmp_path, fs::Permissions::from_mode(0o600))?;
    fs::rename(&tmp_path, path).with_context(|| {
        let _ = fs::remove_file(&tmp_path);
        format!("falha ao gravar {}", path.display())
    })?;
    Ok(())
}

fn load_loops_config_required(paths: &CockpitPaths) -> Result<LoopsConfig> {
    let cfg_path = paths.config_dir.join("loops.toml");
    if fs::symlink_metadata(&cfg_path).is_err() {
        bail!(
            "arquivo '{}' não encontrado (rode 'tchelvis loop init' e configure auto_approve_in_sandbox = true)",
            cfg_path.display()
        );
    }
    let raw = read_regular_file_nofollow(&cfg_path, MAX_WORKFLOW_TOML_BYTES)?;
    parse_loops_config(&raw).with_context(|| format!("erro em '{}'", cfg_path.display()))
}

fn load_loops_config_optional(paths: &CockpitPaths) -> Result<Option<LoopsConfig>> {
    let cfg_path = paths.config_dir.join("loops.toml");
    match fs::symlink_metadata(&cfg_path) {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => {
            Err(err).with_context(|| format!("falha ao verificar '{}'", cfg_path.display()))
        }
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                bail!(
                    "'{}' é um link simbólico e foi recusado",
                    cfg_path.display()
                );
            }
            let raw = read_regular_file_nofollow(&cfg_path, MAX_WORKFLOW_TOML_BYTES)?;
            let cfg = parse_loops_config(&raw)
                .with_context(|| format!("erro em '{}'", cfg_path.display()))?;
            Ok(Some(cfg))
        }
    }
}

fn load_workflow_unresolved(
    name: &str,
    repo_root: Option<&Path>,
    paths: &CockpitPaths,
    max_cycles_override: Option<u32>,
) -> Result<(UnresolvedWorkflow, WorkflowOrigin)> {
    if !is_valid_slug(name, 48) {
        bail!("nome de workflow inválido '{name}' (use apenas [a-z0-9-]+)");
    }
    let filename = format!("{name}.toml");

    let mut found: Option<(String, WorkflowOrigin)> = None;
    if let Some(repo) = repo_root {
        let roots = LoopsRoots::for_repo(repo);
        for root in roots.lookup_roots() {
            if let Some(wf_dir) = open_dir_nofollow_from_root(root, &[".loops", "loops"])? {
                if let Some(raw) =
                    read_regular_file_at(wf_dir.as_fd(), &filename, MAX_WORKFLOW_TOML_BYTES)?
                {
                    found = Some((raw, WorkflowOrigin::Repo));
                    break;
                }
            }
        }
    }
    if found.is_none() {
        if let Some(wf_dir) =
            open_dir_nofollow_from_root(&paths.config_dir, &["loops", "workflows"])?
        {
            if let Some(raw) =
                read_regular_file_at(wf_dir.as_fd(), &filename, MAX_WORKFLOW_TOML_BYTES)?
            {
                found = Some((raw, WorkflowOrigin::Global));
            }
        }
    }
    if found.is_none() {
        if let Some((_, raw)) = PRESET_WORKFLOWS.iter().find(|(p_name, _)| *p_name == name) {
            found = Some(((*raw).to_string(), WorkflowOrigin::Preset));
        }
    }

    let Some((raw, origin)) = found else {
        bail!("workflow '{name}' não encontrado no projeto, em ~/.config/tchelvis/loops/workflows/ nem nos presets");
    };

    let mut parsed = parse_workflow_unresolved(&raw)
        .map_err(|errs| anyhow::anyhow!("workflow '{name}' inválido:\n- {}", errs.join("\n- ")))?;
    if let Some(mc) = max_cycles_override {
        if !(1..=20).contains(&mc) {
            bail!("--max-cycles deve ficar entre 1 e 20");
        }
        parsed.max_cycles = mc;
    }
    Ok((parsed, origin))
}

fn load_roles_for_workflow(
    wf: &Workflow,
    repo_root: Option<&Path>,
    paths: &CockpitPaths,
) -> Result<BTreeMap<String, String>> {
    let mut roles = BTreeMap::new();
    for st in &wf.stages {
        if st.is_command() {
            continue;
        }
        if roles.contains_key(&st.role) {
            continue;
        }
        if !is_valid_role_name(&st.role) {
            bail!("nome de role inválido '{}'", st.role);
        }
        let filename = format!("{}.md", st.role);
        let mut content: Option<String> = None;

        if let Some(repo) = repo_root {
            let roots = LoopsRoots::for_repo(repo);
            for root in roots.lookup_roots() {
                if let Some(dir) = open_dir_nofollow_from_root(root, &[".loops", "roles"])? {
                    if let Some(raw) =
                        read_regular_file_at(dir.as_fd(), &filename, MAX_ROLE_MD_BYTES)?
                    {
                        content = Some(raw);
                        break;
                    }
                }
            }
        }
        if content.is_none() {
            if let Some(dir) = open_dir_nofollow_from_root(&paths.config_dir, &["loops", "roles"])?
            {
                if let Some(raw) = read_regular_file_at(dir.as_fd(), &filename, MAX_ROLE_MD_BYTES)?
                {
                    content = Some(raw);
                }
            }
        }
        if content.is_none() {
            if let Some((_, default_md)) = DEFAULT_ROLES.iter().find(|(r, _)| *r == st.role) {
                content = Some((*default_md).to_string());
            }
        }

        let Some(text) = content else {
            bail!("role '{}' não encontrado em .loops/roles/, ~/.config/tchelvis/loops/roles/ ou padrões", st.role);
        };
        roles.insert(st.role.clone(), text);
    }
    Ok(roles)
}

fn build_sandbox(cfg: &LoopsConfig, paths: &CockpitPaths) -> Box<dyn Sandbox + Sync> {
    let build_cache = (cfg.build_cache.enabled
        && matches!(cfg.sandbox, SandboxConfig::Bwrap { .. }))
    .then(|| BuildCacheMount {
        env_var: cfg.build_cache.env.clone(),
        mount_point: PathBuf::from(BUILD_CACHE_MOUNT_POINT),
        lower_dir: None,
        overlay_root: None,
    });
    sandbox_from_config_with_build_cache(&cfg.sandbox, &cfg.env_pass, paths, None, build_cache)
}

fn sandbox_from_config(
    sandbox: &SandboxConfig,
    env_pass: &[String],
    paths: &CockpitPaths,
    overlay_root: Option<PathBuf>,
) -> Box<dyn Sandbox + Sync> {
    sandbox_from_config_with_build_cache(sandbox, env_pass, paths, overlay_root, None)
}

fn sandbox_from_config_with_build_cache(
    sandbox: &SandboxConfig,
    env_pass: &[String],
    paths: &CockpitPaths,
    overlay_root: Option<PathBuf>,
    build_cache: Option<BuildCacheMount>,
) -> Box<dyn Sandbox + Sync> {
    sandbox_from_config_full(
        sandbox,
        env_pass,
        paths,
        overlay_root,
        build_cache,
        Vec::new(),
    )
}

fn sandbox_from_config_full(
    sandbox: &SandboxConfig,
    env_pass: &[String],
    paths: &CockpitPaths,
    overlay_root: Option<PathBuf>,
    build_cache: Option<BuildCacheMount>,
    workspace_cache_overlays: Vec<WorkspaceCacheOverlay>,
) -> Box<dyn Sandbox + Sync> {
    match sandbox {
        SandboxConfig::Inherited => Box::new(InheritedSandbox::new(env_pass.to_vec())),
        SandboxConfig::Bwrap {
            home_ro,
            home_overlay,
            home_promote: _,
            command_network,
        } => Box::new(
            bwrap_sandbox(
                home_ro,
                home_overlay,
                *command_network,
                env_pass,
                paths,
                overlay_root,
                build_cache,
            )
            .with_workspace_cache_overlays(workspace_cache_overlays),
        ),
        SandboxConfig::Unsandboxed => Box::new(NoSandbox::new(
            env_pass.to_vec(),
            unsandboxed_agy_env(
                &|k| std::env::var(k).ok(),
                unsafe { libc::geteuid() },
                Path::new("/"),
            ),
        )),
    }
}

fn bwrap_sandbox(
    home_ro: &[String],
    home_overlay: &[String],
    command_network: bool,
    env_pass: &[String],
    paths: &CockpitPaths,
    overlay_root: Option<PathBuf>,
    build_cache: Option<BuildCacheMount>,
) -> BwrapSandbox {
    let mut sb = BwrapSandbox::new(home_ro.to_vec(), env_pass.to_vec(), paths.state_dir.clone())
        .with_home_overlay(home_overlay.to_vec())
        .with_command_network(command_network)
        .with_private_dirs(vec![paths.config_dir.clone(), paths.data_dir.clone()]);
    if let Some(root) = overlay_root {
        sb = sb.with_overlay_root(root);
    }
    if let Some(bc) = build_cache {
        sb = sb.with_build_cache(bc);
    }
    sb
}

fn ensure_sandbox_prereqs(cfg: &LoopsConfig) -> Result<(), LoopError> {
    if matches!(cfg.sandbox, SandboxConfig::Bwrap { .. }) && find_in_path("bwrap").is_none() {
        return Err(LoopError::err(
            "bubblewrap ('bwrap') não encontrado no PATH; instale o pacote 'bubblewrap' (ex.: 'sudo apt install bubblewrap' ou 'sudo pacman -S bubblewrap') — bwrap é o sandbox padrão e nunca é substituído automaticamente",
        ));
    }
    Ok(())
}

/// `opencode-go/` always needs `OPENCODE_API_KEY`, even for its free models. `opencode/` answers
/// without one, and other providers have their own credentials: the model check decides.
pub fn needs_opencode_key(model: Option<&str>) -> bool {
    model.is_some_and(|m| m.starts_with("opencode-go/"))
}

pub fn resolve_opencode_api_key() -> Option<String> {
    let env_val = std::env::var("OPENCODE_API_KEY").ok();
    let shell = std::env::var_os("SHELL");
    resolve_opencode_api_key_with(env_val.as_deref(), shell.as_deref(), OPENCODE_SHELL_TIMEOUT)
}

pub fn resolve_opencode_api_key_with(
    env_val: Option<&str>,
    shell: Option<&std::ffi::OsStr>,
    timeout: Duration,
) -> Option<String> {
    if let Some(val) = env_val {
        let trimmed = val.trim();
        if !trimmed.is_empty() {
            return Some(trimmed.to_string());
        }
    }

    let shell = shell?;
    if shell.is_empty() {
        return None;
    }

    let snippet = "printf '\\036TCHELVIS_OPENCODE_KEY_START\\036%s\\036TCHELVIS_OPENCODE_KEY_END\\036' \"$OPENCODE_API_KEY\"";
    let mut cmd = Command::new(shell);
    cmd.args(["-ic", snippet])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    // SAFETY: only async-signal-safe `setsid` runs between fork and exec so we can reap any
    // grandchildren if the interactive shell hangs.
    unsafe {
        cmd.pre_exec(|| {
            if libc::setsid() < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }

    let mut child = cmd.spawn().ok()?;
    let pid = child.id() as libc::pid_t;
    let mut stdout = child.stdout.take()?;
    let (tx, rx) = std::sync::mpsc::channel::<Vec<u8>>();
    // A process started by the shell files may keep the output open after the shell ends, so the
    // end of the stream cannot be waited for: the closing marker is what ends the answer.
    std::thread::spawn(move || {
        let mut buf = [0u8; 8192];
        while let Ok(n) = stdout.read(&mut buf) {
            if n == 0 || tx.send(buf[..n].to_vec()).is_err() {
                break;
            }
        }
    });

    let deadline = Instant::now() + timeout;
    let mut seen: Vec<u8> = Vec::new();
    let mut key = None;
    while seen.len() < 1024 * 1024 {
        let Ok(chunk) = rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) else {
            break;
        };
        seen.extend_from_slice(&chunk);
        let text = String::from_utf8_lossy(&seen);
        let between = text
            .split_once(OPENCODE_KEY_START)
            .and_then(|(_, rest)| rest.split_once(OPENCODE_KEY_END))
            .map(|(value, _)| value.trim().to_string());
        if let Some(value) = between {
            key = Some(value).filter(|v| !v.is_empty());
            break;
        }
    }
    // SAFETY: the shell leads its own session, created above.
    unsafe {
        libc::kill(-pid, libc::SIGKILL);
    }
    let _ = child.wait();
    key
}

fn workflow_uses_provider(workflow: &Workflow, target: Provider) -> bool {
    workflow.stages.iter().any(|s| {
        !s.is_command()
            && (s.provider == Some(target)
                || s.escalate.iter().any(|e| e.choice.provider == target)
                || s.fallback.iter().any(|f| f.provider == target))
    })
}

/// The key, when some stage needs it: asking for it may start the user's shell.
fn opencode_key_for(workflow: &Workflow) -> Option<String> {
    workflow_uses_provider(workflow, Provider::Opencode)
        .then(resolve_opencode_api_key)
        .flatten()
}

fn non_empty_regular_file(path: &Path) -> bool {
    let Ok(meta) = fs::metadata(path) else {
        return false;
    };
    meta.is_file() && meta.len() > 0
}

fn evidence_store_path(paths: &CockpitPaths) -> PathBuf {
    paths.state_dir.join("loops/model_evidence.json")
}

fn distinct_providers(targets: &[ProbeTarget]) -> Vec<Provider> {
    let mut out = Vec::new();
    for t in targets {
        if !out.contains(&t.choice.provider) {
            out.push(t.choice.provider);
        }
    }
    out
}

/// One status line for `tchelvis loop auth`, from the free check outcome and the install probe.
pub fn pi_auth_line(
    outcome: Option<&ProviderFreeOutcome>,
    install: &Result<PiInstall, String>,
) -> String {
    if let Err(reason) = install {
        return format!("pi:       {reason}");
    }
    let Some(out) = outcome else {
        return "pi:       indeterminado ('pi --offline --list-models' indisponível)".to_string();
    };
    if out.list_known && !out.models.is_empty() {
        let mut prefixes: Vec<&str> = out
            .models
            .iter()
            .filter_map(|m| m.split_once('/').map(|(p, _)| p))
            .collect();
        prefixes.sort_unstable();
        prefixes.dedup();
        return match prefixes.as_slice() {
            [p] => format!(
                "pi:       {} modelo(s) de {p} (pi --list-models)",
                out.models.len()
            ),
            _ => format!(
                "pi:       {} modelo(s) de {} provedor(es) (pi --list-models)",
                out.models.len(),
                prefixes.len()
            ),
        };
    }
    "pi:       nenhum provedor com credencial (rode 'tchelvis loop auth login pi <provedor>')"
        .to_string()
}

/// Notes for `loop check`/`loop run`: refuses an unrecognised install and warns that a `pi` stage
/// sees every credential of the real `~/.pi/agent/auth.json`.
pub fn pi_check_notes(
    workflow: &Workflow,
    install: &Result<PiInstall, String>,
    sandbox_kind: &str,
) -> Result<Vec<String>, String> {
    if !workflow_uses_provider(workflow, Provider::Pi) {
        return Ok(Vec::new());
    }
    // Only `bwrap` mounts the managed install; `inherited` and `none` run the user's real pi.
    if sandbox_kind == "bwrap" {
        if let Err(reason) = install {
            return Err(reason.clone());
        }
    }
    Ok(vec![
        "aviso: pi: a etapa vê todas as credenciais de ~/.pi/agent/auth.json".to_string(),
    ])
}

/// `loop run` refuses what `loop check` refuses, without `pi_check_notes`' informational notes.
fn pi_run_gate(
    workflow: &Workflow,
    install: &Result<PiInstall, String>,
    sandbox_kind: &str,
) -> Result<(), String> {
    pi_check_notes(workflow, install, sandbox_kind).map(|_| ())
}

fn auth_header(kind: &str) -> Option<&'static str> {
    if kind == "none" {
        Some("modo sem sandbox: os CLIs usam os logins normais do HOME")
    } else {
        None
    }
}

const AGY_BWRAP_MISSING: &str = "bubblewrap ('bwrap') não encontrado no PATH; instale o pacote 'bubblewrap' (ex.: 'sudo apt install bubblewrap' ou 'sudo pacman -S bubblewrap') para separar o login do 'agy'";

/// `agy` login argv. Without a sandbox there is no separate login: the CLI uses the HOME login.
fn agy_login_argv(
    cfg_sandbox: &SandboxConfig,
    bwrap: Option<&Path>,
    login_dir: &Path,
    target_dir: &Path,
) -> Result<Vec<String>, LoopError> {
    if matches!(cfg_sandbox, SandboxConfig::Unsandboxed) {
        return Ok(vec!["agy".to_string()]);
    }
    let bwrap = bwrap.ok_or_else(|| LoopError::err(AGY_BWRAP_MISSING))?;
    Ok(vec![
        bwrap.to_string_lossy().into_owned(),
        "--dev-bind".into(),
        "/".into(),
        "/".into(),
        "--bind".into(),
        login_dir.to_string_lossy().into_owned(),
        target_dir.to_string_lossy().into_owned(),
        "--die-with-parent".into(),
        "--".into(),
        "/usr/bin/env".into(),
        "AGY_CLI_FORCE_FILE_TOKEN_STORAGE=1".into(),
        "agy".into(),
    ])
}

/// Absolute argv of `loop auth login` for the CLIs that need no extra wiring. `agy` is built by
/// `cmd_auth` instead, because it needs the `bwrap` path and the loop login directory.
fn login_argv(cli: &str, provider: Option<&str>) -> Result<Vec<String>, LoopError> {
    match cli {
        "claude" | "opencode" => {
            let argv = vec![cli.to_string(), "auth".into(), "login".into()];
            if provider.is_some() {
                return Err(LoopError::usage(format!(
                    "'{cli}' não aceita provedor; use 'tchelvis loop auth login {cli}'"
                )));
            }
            Ok(argv)
        }
        "pi" => {
            let Some(provider) = provider else {
                return Err(LoopError::usage(
                    "informe o provedor: tchelvis loop auth login pi <provedor>".to_string(),
                ));
            };
            if provider.is_empty()
                || provider.chars().any(char::is_whitespace)
                || provider.starts_with('-')
            {
                return Err(LoopError::usage(format!(
                    "provedor inválido '{provider}'; use 'tchelvis loop auth login pi <provedor>'"
                )));
            }
            Ok(vec![
                "pi".to_string(),
                "auth".into(),
                "login".into(),
                provider.to_string(),
            ])
        }
        other => Err(LoopError::usage(format!(
            "CLI desconhecido '{other}' (use claude, agy, opencode ou pi)"
        ))),
    }
}

fn pi_providers_of(targets: &[ProbeTarget]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for t in targets.iter().filter(|t| t.choice.provider == Provider::Pi) {
        let prefix = t
            .choice
            .model
            .as_deref()
            .and_then(|m| m.split_once('/'))
            .map(|(p, _)| p.to_string());
        if let Some(p) = prefix {
            if !out.contains(&p) {
                out.push(p);
            }
        }
    }
    out
}

#[allow(clippy::too_many_arguments)]
fn build_cli_identity_for_provider(
    provider: Provider,
    free_outcomes: &BTreeMap<Provider, ProviderFreeOutcome>,
    home_dir: &Path,
    agy_state_dir: Option<&Path>,
    opencode_api_key: Option<&str>,
    sandbox_kind: &str,
    salt: &[u8; 32],
    path_var: Option<&std::ffi::OsStr>,
) -> Option<CliIdentity> {
    let executable = compute_executable_identity(provider.as_str(), path_var);
    let account = match provider {
        Provider::Claude => match free_outcomes
            .get(&Provider::Claude)
            .and_then(|o| o.claude_status.as_ref())
        {
            Some(ClaudeStatus::LoggedIn {
                email,
                org_id,
                org_name,
                login_expires_at,
            }) if org_id.is_some() || email.is_some() || login_expires_at.is_some() => {
                compute_account_identity(
                    salt,
                    AccountIdentityInput::ClaudeKnown {
                        org_id: org_id.as_deref(),
                        org_name: org_name.as_deref(),
                        email: email.as_deref(),
                        login_expires_at: login_expires_at.as_deref(),
                    },
                )
            }
            // Inside the sandbox some logins report nothing that tells accounts apart. A new login
            // rewrites the credential file, and so does a renewal, which costs one more probe.
            Some(ClaudeStatus::LoggedIn { .. }) => {
                let meta = fs::metadata(home_dir.join(".claude/.credentials.json"))
                    .ok()
                    .filter(|meta| meta.is_file() && meta.len() > 0)?;
                compute_account_identity(salt, AccountIdentityInput::ClaudeCredentialFile(&meta))
            }
            // No known account: evidence would be shared by every account.
            _ => return None,
        },
        Provider::Opencode => {
            compute_account_identity(salt, AccountIdentityInput::OpencodeKey(opencode_api_key))
        }
        Provider::Pi => {
            let install = pi_managed_install(home_dir, path_var).ok()?;
            let meta = fs::metadata(home_dir.join(".pi/agent/auth.json"))
                .ok()
                .filter(|meta| meta.is_file())?;
            return Some(CliIdentity {
                executable: format!(
                    "{}:{}",
                    compute_executable_identity(Provider::Pi.as_str(), path_var),
                    install.version
                ),
                account: compute_account_identity(salt, AccountIdentityInput::PiAuthFile(&meta)),
                sandbox: sandbox_kind.to_string(),
            });
        }
        Provider::Agy => {
            let cred = resolve_agy_credential(home_dir, agy_state_dir);
            match cred {
                Some(cred) if cred.source == AgyCredentialSource::LoopLogin => {
                    let meta = fs::symlink_metadata(&cred.path).ok()?;
                    compute_account_identity(salt, AccountIdentityInput::AgyLoopLogin(&meta))
                }
                cred => compute_account_identity(
                    salt,
                    AccountIdentityInput::AgyDefaultFile(cred.is_some()),
                ),
            }
        }
    };
    Some(CliIdentity {
        executable,
        account,
        sandbox: sandbox_kind.to_string(),
    })
}

#[allow(clippy::too_many_arguments)]
fn build_cli_identities(
    providers: &[Provider],
    free_outcomes: &BTreeMap<Provider, ProviderFreeOutcome>,
    home_dir: &Path,
    agy_state_dir: Option<&Path>,
    opencode_api_key: Option<&str>,
    sandbox_kind: &str,
    salt: &[u8; 32],
    path_var: Option<&std::ffi::OsStr>,
) -> BTreeMap<Provider, CliIdentity> {
    let mut map = BTreeMap::new();
    for &provider in providers {
        if let Some(identity) = build_cli_identity_for_provider(
            provider,
            free_outcomes,
            home_dir,
            agy_state_dir,
            opencode_api_key,
            sandbox_kind,
            salt,
            path_var,
        ) {
            map.insert(provider, identity);
        }
    }
    map
}

fn build_free_checks_for_targets(
    targets: &[ProbeTarget],
    free_outcomes: &BTreeMap<Provider, ProviderFreeOutcome>,
    home_dir: &Path,
    agy_state_dir: Option<&Path>,
    opencode_api_key: Option<&str>,
    sandbox_kind: &str,
) -> Vec<FreeCheck> {
    targets
        .iter()
        .map(|target| match target.choice.provider {
            Provider::Claude => {
                let outcome = free_outcomes.get(&Provider::Claude);
                match outcome.and_then(|o| o.claude_status.as_ref()) {
                    Some(ClaudeStatus::LoggedIn { .. }) => FreeCheck {
                        account_ok: Ok(()),
                        listed: Listed::Yes,
                    },
                    Some(ClaudeStatus::LoggedOut) => FreeCheck {
                        account_ok: Err(
                            "conta do 'claude' desconectada; rode 'tchelvis loop auth login claude'"
                                .to_string(),
                        ),
                        listed: Listed::No,
                    },
                    _ => {
                        if !non_empty_regular_file(&home_dir.join(".claude/.credentials.json")) {
                            FreeCheck {
                                account_ok: Err(
                                    "conta do 'claude' ausente (~/.claude/.credentials.json); rode 'tchelvis loop auth login claude'"
                                        .to_string(),
                                ),
                                listed: Listed::Unknown,
                            }
                        } else {
                            FreeCheck {
                                account_ok: Ok(()),
                                listed: Listed::Unknown,
                            }
                        }
                    }
                }
            }
            Provider::Agy => {
                let outcome = free_outcomes.get(&Provider::Agy);
                let token_present = resolve_agy_credential(home_dir, agy_state_dir).is_some();
                let listed_by_cli = outcome.is_some_and(|out| out.list_known);
                let account_ok = if sandbox_kind == "none" {
                    // No loop login here: any login the user has is the one `agy` finds itself.
                    if !token_present && !listed_by_cli {
                        Err(AGY_ABSENT_REASON_UNSANDBOXED.to_string())
                    } else if let Some(out) = outcome {
                        out.account_ok.clone()
                    } else {
                        Ok(())
                    }
                } else if !token_present {
                    Err(AGY_ABSENT_REASON.to_string())
                } else if let Some(out) = outcome {
                    out.account_ok.clone()
                } else {
                    Ok(())
                };
                let listed = match outcome {
                    Some(out) if out.list_known => is_model_listed(
                        Provider::Agy,
                        target.choice.model.as_deref(),
                        &out.models,
                    ),
                    _ => Listed::Unknown,
                };
                FreeCheck { account_ok, listed }
            }
            Provider::Opencode => {
                let outcome = free_outcomes.get(&Provider::Opencode);
                let account_ok =
                    if needs_opencode_key(target.choice.model.as_deref()) && opencode_api_key.is_none()
                    {
                        Err(
                            "chave OPENCODE_API_KEY ausente para um modelo 'opencode-go/' (exporte OPENCODE_API_KEY ou use um modelo gratuito 'opencode/...')"
                                .to_string(),
                        )
                    } else if let Some(out) = outcome {
                        out.account_ok.clone()
                    } else {
                        Ok(())
                    };
                let listed = match outcome {
                    Some(out) if out.list_known => is_model_listed(
                        Provider::Opencode,
                        target.choice.model.as_deref(),
                        &out.models,
                    ),
                    _ => Listed::Unknown,
                };
                FreeCheck { account_ok, listed }
            }
            Provider::Pi => {
                let outcome = free_outcomes.get(&Provider::Pi);
                let prefix = target
                    .choice
                    .model
                    .as_deref()
                    .and_then(|m| m.split_once('/'))
                    .map(|(p, _)| p.to_string());
                let account_ok = match (prefix.as_deref(), outcome) {
                    (Some(p), Some(out)) => match out.pi_accounts.get(p) {
                        Some(PiAccount::NotReady(reason)) => Err(format!(
                            "provedor '{p}' do pi sem credencial ({reason}); rode 'tchelvis loop auth login pi {p}'"
                        )),
                        _ => Ok(()),
                    },
                    _ => Ok(()),
                };
                let listed = match outcome {
                    Some(out) if out.list_known => is_model_listed(
                        Provider::Pi,
                        target.choice.model.as_deref(),
                        &out.models,
                    ),
                    _ => Listed::Unknown,
                };
                FreeCheck { account_ok, listed }
            }
        })
        .collect()
}

fn format_plan_failures(planned: &[PlannedCheck], extra_secrets: &[String]) -> Option<String> {
    let fails: Vec<&PlannedCheck> = planned
        .iter()
        .filter(|p| matches!(p.action, PlanAction::Fail(_)))
        .collect();
    if fails.is_empty() {
        return None;
    }
    let refs: Vec<&str> = extra_secrets.iter().map(|s| s.as_str()).collect();
    let mut msg = String::from("pré-verificação falhou (nada foi criado):\n");
    for fail in fails {
        if let PlanAction::Fail(reason) = &fail.action {
            let _ = writeln!(
                msg,
                "  - {} (etapas: {}): {}",
                fail.target.choice.display(),
                fail.target.stage_ids.join(", "),
                reason
            );
        }
    }
    Some(redact_loop_text(msg.trim_end(), &refs))
}

fn format_probe_failures(failures: &[ProbeFailure], extra_secrets: &[String]) -> String {
    let mut msg = String::from("pré-teste de modelos falhou (nada foi criado):\n");
    for fail in failures {
        let _ = writeln!(
            msg,
            "  - {} (etapas: {}): {}",
            fail.choice.display(),
            fail.stage_ids.join(", "),
            fail.reason
        );
    }
    let refs: Vec<&str> = extra_secrets.iter().map(|s| s.as_str()).collect();
    redact_loop_text(msg.trim_end(), &refs)
}

#[allow(clippy::too_many_arguments)]
fn record_probe_evidence(
    evidence: &mut EvidenceStore,
    records: &[ProbeRecord],
    free_outcomes: &BTreeMap<Provider, ProviderFreeOutcome>,
    home_dir: &Path,
    agy_state_dir: Option<&Path>,
    opencode_api_key: Option<&str>,
    sandbox_kind: &str,
    now_ms: i64,
    extra_secrets: &[String],
) {
    let path_var = std::env::var_os("PATH");
    for rec in records {
        let choice = ModelChoice {
            provider: rec.provider,
            model: rec.model.clone(),
        };
        if let Err(err) = evidence.record_with(&choice, now_ms, |salt| {
            build_cli_identity_for_provider(
                rec.provider,
                free_outcomes,
                home_dir,
                agy_state_dir,
                opencode_api_key,
                sandbox_kind,
                salt,
                path_var.as_deref(),
            )
        }) {
            eprint_redacted(
                &format!(
                    "aviso: falha ao gravar evidência de {}: {err:#}",
                    choice.display()
                ),
                extra_secrets,
            );
        }
    }
}

fn discard_failed_probes(
    evidence: &mut EvidenceStore,
    failures: &[ProbeFailure],
    extra_secrets: &[String],
) {
    for fail in failures {
        if let Err(err) = evidence.discard(&fail.choice) {
            eprint_redacted(
                &format!(
                    "aviso: falha ao descartar evidência de {}: {err:#}",
                    fail.choice.display()
                ),
                extra_secrets,
            );
        }
    }
}

fn assemble_preflight_records(
    planned: &[PlannedCheck],
    probed: Vec<ProbeRecord>,
) -> Vec<ProbeRecord> {
    let mut probed_iter = probed.into_iter();
    let mut out = Vec::with_capacity(planned.len());
    for item in planned {
        match &item.action {
            PlanAction::Evidence => out.push(ProbeRecord {
                provider: item.target.choice.provider,
                model: item.target.choice.model.clone(),
                method: ProbeMethod::Evidence,
                usage: Usage::default(),
                duration_ms: 0,
            }),
            PlanAction::FreeOnly => out.push(ProbeRecord {
                provider: item.target.choice.provider,
                model: item.target.choice.model.clone(),
                method: ProbeMethod::FreeOnly,
                usage: Usage::default(),
                duration_ms: 0,
            }),
            PlanAction::Probe => {
                if let Some(rec) = probed_iter.next() {
                    out.push(rec);
                }
            }
            PlanAction::Fail(_) => {}
        }
    }
    out
}

struct StoreEvidenceRecorder {
    path: PathBuf,
    salt: Option<[u8; 32]>,
    identities: BTreeMap<Provider, CliIdentity>,
}

impl EvidenceRecorder for StoreEvidenceRecorder {
    fn record(&mut self, provider: Provider, model: Option<&str>, now_ms: i64) {
        let Some(identity) = self.identities.get(&provider).cloned() else {
            return;
        };
        let mut store = EvidenceStore::open(&self.path);
        if let Some(salt) = self.salt {
            store.set_salt_if_uninitialized(salt);
        }
        let choice = ModelChoice {
            provider,
            model: model.map(ToString::to_string),
        };
        if self.salt.is_none_or(|s| *store.salt() == s) {
            let _ = store.record(&choice, &identity, now_ms);
        }
    }

    fn discard(&mut self, provider: Provider, model: Option<&str>) {
        let mut store = EvidenceStore::open(&self.path);
        let choice = ModelChoice {
            provider,
            model: model.map(ToString::to_string),
        };
        let _ = store.discard(&choice);
    }
}

struct StoreInfraPauseSink {
    db_path: PathBuf,
}

impl InfraPauseSink for StoreInfraPauseSink {
    fn record(&self, pause: &InfraPause, state: &RunState, now_ms: i64) {
        let Ok(store) = OrchStore::open(&self.db_path) else {
            return;
        };
        let latch = PauseLatch::from_pause(pause, now_ms, Some(state.run_id.clone()));
        let _ = store.record_infra_pause(&latch);
        let Ok(Some(stored)) = store.get_infra_pause(&latch.scope) else {
            return;
        };
        let caller = state.caller.as_ref();
        let _ = store.notify_infra_pause(
            &stored,
            caller.map(|c| c.terminal.as_str()),
            caller.map(|c| c.created_ms),
            now_ms,
        );
    }
}

fn collect_extra_secrets(opencode_api_key: Option<&str>) -> Vec<String> {
    let mut secrets = Vec::new();
    if let Some(k) = opencode_api_key {
        if !k.is_empty() {
            secrets.push(k.to_string());
        }
    }
    if let Ok(env_k) = std::env::var("OPENCODE_API_KEY") {
        let trimmed = env_k.trim();
        if !trimmed.is_empty() && !secrets.iter().any(|s| s == trimmed) {
            secrets.push(trimmed.to_string());
        }
    }
    secrets
}

fn for_terminal(text: &str, extra_secrets: &[String]) -> String {
    let refs: Vec<&str> = extra_secrets.iter().map(|s| s.as_str()).collect();
    crate::loops::report::sanitize_multiline(text, &refs)
}

fn eprint_redacted(msg: &str, extra_secrets: &[String]) {
    eprintln!("{}", for_terminal(msg, extra_secrets));
}

pub fn build_generated_workflow_and_roles(
    name: &str,
    stage_roles: &[String],
) -> Result<(String, BTreeMap<String, String>)> {
    if !is_valid_slug(name, 48) {
        bail!("nome de workflow inválido '{name}' (use apenas [a-z0-9-]+)");
    }
    if stage_roles.is_empty() {
        bail!("--stages requer pelo menos uma etapa");
    }

    struct GenStage {
        id: String,
        role: String,
        edits: bool,
        writes: Option<String>,
        reads: Vec<String>,
        next: Option<String>,
        verdict_gate: bool,
        on_pass: Option<String>,
        on_retry: Option<String>,
    }

    let mut role_counts: BTreeMap<String, usize> = BTreeMap::new();
    let mut stem_counts: BTreeMap<String, usize> = BTreeMap::new();
    let mut stages: Vec<GenStage> = Vec::with_capacity(stage_roles.len());

    for raw_role in stage_roles {
        let role = raw_role.trim();
        if !is_valid_role_name(role) {
            bail!("nome de role inválido '{role}' (use apenas [a-z0-9-]+)");
        }
        let count = {
            let entry = role_counts.entry(role.to_string()).or_insert(0);
            *entry += 1;
            *entry
        };
        let id = if count == 1 {
            role.to_string()
        } else {
            format!("{role}-{count}")
        };
        if !is_valid_stage_id(&id) {
            bail!("id de etapa gerado '{id}' é inválido ou excede 32 caracteres");
        }

        let edits = matches!(role, "worker" | "tester");
        let writes = if role == "worker" {
            None
        } else {
            let stem = match role {
                "designer" | "planner" => "design",
                "reviewer" => "review",
                "tester" => "test-report",
                other => other,
            };
            let s_count = {
                let entry = stem_counts.entry(stem.to_string()).or_insert(0);
                *entry += 1;
                *entry
            };
            Some(if s_count == 1 {
                format!("{stem}.md")
            } else {
                format!("{stem}-{s_count}.md")
            })
        };

        stages.push(GenStage {
            id,
            role: role.to_string(),
            edits,
            writes,
            reads: Vec::new(),
            next: None,
            verdict_gate: false,
            on_pass: None,
            on_retry: None,
        });
    }

    let Some(first_edit_idx) = stages.iter().position(|s| s.edits) else {
        bail!("o workflow precisa de pelo menos uma etapa que edita (worker ou tester)");
    };
    if stages.last().is_some_and(|s| s.edits) {
        bail!("a última etapa do workflow não pode ter edits = true (precisa ser um portão de veredito)");
    }

    let total = stages.len();
    for i in 0..total {
        let mut reads = vec!["input.md".to_string()];
        let mut saw_editor = false;
        for (j, prev) in stages.iter().enumerate().take(i) {
            if let Some(w) = &prev.writes {
                if !reads.contains(w) {
                    reads.push(w.clone());
                }
            }
            if prev.edits && !saw_editor {
                saw_editor = true;
                // Place `current.diff` right where edits become visible.
                if j < i && !reads.iter().any(|r| r == "current.diff") {
                    reads.push("current.diff".to_string());
                }
            }
        }
        if i == first_edit_idx {
            for later in stages.iter().skip(i + 1) {
                if let Some(w) = &later.writes {
                    if !reads.contains(w) {
                        reads.push(w.clone());
                    }
                }
            }
        }
        stages[i].reads = reads;

        if i + 1 < total {
            stages[i].next = Some(stages[i + 1].id.clone());
        } else {
            stages[i].verdict_gate = true;
            stages[i].on_pass = Some("done".to_string());
            stages[i].on_retry = Some(stages[first_edit_idx].id.clone());
        }
    }

    let mut toml = String::new();
    let _ = writeln!(toml, "name = {:?}", name);
    let _ = writeln!(
        toml,
        "description = {:?}",
        format!("Workflow gerado: {}", stage_roles.join(" -> "))
    );
    let _ = writeln!(toml, "max_cycles = {DEFAULT_MAX_CYCLES}");
    let _ = writeln!(toml, "stage_timeout_secs = {DEFAULT_STAGE_TIMEOUT_SECS}");
    let _ = writeln!(toml, "stall_secs = {DEFAULT_STALL_SECS}");
    let _ = writeln!(toml, "tool_stall_secs = {DEFAULT_TOOL_STALL_SECS}");
    let _ = writeln!(toml, "max_duration_secs = {DEFAULT_MAX_DURATION_SECS}");

    let mut new_roles = BTreeMap::new();
    for st in &stages {
        let _ = writeln!(toml, "\n[[stages]]");
        let _ = writeln!(toml, "id = {:?}", st.id);
        let _ = writeln!(toml, "role = {:?}", st.role);
        let _ = writeln!(toml, "reads = {:?}", st.reads);
        if let Some(w) = &st.writes {
            let _ = writeln!(toml, "writes = {:?}", w);
        }
        if st.edits {
            let _ = writeln!(toml, "edits = true");
        }
        if let Some(next) = &st.next {
            let _ = writeln!(toml, "next = {:?}", next);
        }
        if st.verdict_gate {
            let _ = writeln!(toml, "verdict_gate = true");
        }
        if let Some(on_pass) = &st.on_pass {
            let _ = writeln!(toml, "on_pass = {:?}", on_pass);
        }
        if let Some(on_retry) = &st.on_retry {
            let _ = writeln!(toml, "on_retry = {:?}", on_retry);
        }

        let is_builtin = DEFAULT_ROLES.iter().any(|(r, _)| *r == st.role);
        if !is_builtin && !new_roles.contains_key(&st.role) {
            let out_file = st.writes.as_deref().unwrap_or("output.md");
            let mut body = format!(
                "Você atua no papel '{}'.\n\n\
                 Leia os artefatos fornecidos em `.tchelvis-loop/in/`, execute apenas análise em modo somente leitura sem modificar arquivos do repositório e registre sua saída em `.tchelvis-loop/out/{out_file}`.\n",
                st.role
            );
            if st.verdict_gate {
                body.push_str(
                    "\nTermine `.tchelvis-loop/out/` com uma última linha exata: `VERDICT: PASS` ou `VERDICT: RETRY`.\n",
                );
            }
            new_roles.insert(st.role.clone(), body);
        }
    }

    parse_workflow_unresolved(&toml)
        .map_err(|errs| anyhow::anyhow!("TOML gerado inválido:\n- {}", errs.join("\n- ")))?;

    Ok((toml, new_roles))
}

pub(crate) fn default_loops_toml_template() -> &'static str {
    "# Global configuration for tchelvis loop\n\
     max_concurrent = 2\n\
     # Set to true after verifying that CLIs run with auto-approval only inside the sandbox.\n\
     auto_approve_in_sandbox = false\n\
     env_pass = []\n\
     # Prompt before running stages with 'agy' (Google consumer terms risk). Set to false to skip.\n\
     agy_warning = true\n\
     \n\
     [sandbox]\n\
     kind = \"bwrap\"\n\
     # kind = \"none\" runs without a sandbox; also requires allow_unsandboxed = true\n\
     \n\
     [sandbox.bwrap]\n\
     home_ro = [\".cargo\", \".rustup\"]\n\
     # home_overlay = [\".cargo\"]   # cópia gravável por run (downloads de crates); remova \".cargo\" de home_ro\n\
     # command_network = true      # false: etapas de comando (gate) rodam sem rede\n\
     \n\
     # [sandbox.build_cache]\n\
     # enabled = true\n\
     # env = \"CARGO_TARGET_DIR\"   # variável apontada para o overlay do cache de build\n\
     # promote = \"on_pass\"        # \"on_pass\" | \"manual\"\n\
     # max_size_gb = 30\n\
     \n\
     # [preflight]\n\
     # mode = \"auto\"      # \"auto\" | \"always\" | \"free\"\n\
     # valid_hours = 12   # 1..=168\n\
     \n\
     # [defaults.worker]\n\
     # provider = \"claude\"\n\
     # model = \"sonnet\"\n"
}

fn init_usage_dir(repo: &Path) -> Result<PathBuf, LoopError> {
    let _ =
        ensure_dir_no_symlink(repo, &[".loops"]).map_err(|e| LoopError::err(format!("{e:#}")))?;
    let usage_dir = ensure_dir_no_symlink(repo, &[".loops", "loop-usage"])
        .map_err(|e| LoopError::err(format!("{e:#}")))?;
    let _ = write_if_absent_nofollow(&usage_dir.join(".gitignore"), "*\n", 0o644)
        .map_err(|e| LoopError::err(format!("{e:#}")))?;
    Ok(usage_dir)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LoopsConfigInitOutcome {
    Created,
    Overwritten,
    Kept,
}

fn prompt_overwrite_loops_config(path: &Path) -> bool {
    if !std::io::stdin().is_terminal() {
        return false;
    }
    eprint!(
        "loops.toml already exists at {}. Overwrite with defaults? [y/N] ",
        path.display()
    );
    let _ = std::io::stderr().flush();
    let mut answer = String::new();
    if std::io::stdin().read_line(&mut answer).is_err() {
        return false;
    }
    matches!(
        answer.trim().to_ascii_lowercase().as_str(),
        "y" | "yes" | "s" | "sim"
    )
}

fn init_loops_config_with_confirm(
    global_cfg: &Path,
    confirm: impl FnOnce(&Path) -> bool,
) -> Result<LoopsConfigInitOutcome> {
    let created = write_if_absent_nofollow(global_cfg, default_loops_toml_template(), 0o600)?;
    if created {
        return Ok(LoopsConfigInitOutcome::Created);
    }
    if confirm(global_cfg) {
        write_private_atomic(global_cfg, default_loops_toml_template().as_bytes())?;
        Ok(LoopsConfigInitOutcome::Overwritten)
    } else {
        Ok(LoopsConfigInitOutcome::Kept)
    }
}

fn init_repo_loops(repo: &Path) -> Result<(), LoopError> {
    let _ =
        ensure_dir_no_symlink(repo, &[".loops"]).map_err(|e| LoopError::err(format!("{e:#}")))?;
    let wf_dir = ensure_dir_no_symlink(repo, &[".loops", "loops"])
        .map_err(|e| LoopError::err(format!("{e:#}")))?;
    let roles_dir = ensure_dir_no_symlink(repo, &[".loops", "roles"])
        .map_err(|e| LoopError::err(format!("{e:#}")))?;
    let runs_dir = ensure_dir_no_symlink(repo, &[".loops", "runs"])
        .map_err(|e| LoopError::err(format!("{e:#}")))?;
    for seg in ["workflows", "tickets"] {
        let _ = ensure_dir_no_symlink(repo, &[".loops", seg])
            .map_err(|e| LoopError::err(format!("{e:#}")))?;
    }

    let _ = write_if_absent_nofollow(&runs_dir.join(".gitignore"), "*\n", 0o644)
        .map_err(|e| LoopError::err(format!("{e:#}")))?;
    let _ = init_usage_dir(repo)?;

    for (name, content) in PRESET_WORKFLOWS {
        let p = wf_dir.join(format!("{name}.toml"));
        let _ = write_if_absent_nofollow(&p, content, 0o644)
            .map_err(|e| LoopError::err(format!("{e:#}")))?;
    }
    for (name, content) in DEFAULT_ROLES {
        let p = roles_dir.join(format!("{name}.md"));
        let _ = write_if_absent_nofollow(&p, content, 0o644)
            .map_err(|e| LoopError::err(format!("{e:#}")))?;
    }
    Ok(())
}

fn init_global_config(
    paths: &CockpitPaths,
    confirm: impl FnOnce(&Path) -> bool,
) -> Result<LoopsConfigInitOutcome, LoopError> {
    fs::create_dir_all(&paths.config_dir).map_err(|e| {
        LoopError::err(format!(
            "falha ao criar {}: {e:#}",
            paths.config_dir.display()
        ))
    })?;
    let global_cfg = paths.config_dir.join("loops.toml");
    let outcome = init_loops_config_with_confirm(&global_cfg, confirm)
        .map_err(|e| LoopError::err(format!("{e:#}")))?;

    match outcome {
        LoopsConfigInitOutcome::Created => {
            println!(
                "Created: {} (set auto_approve_in_sandbox = true after reviewing)",
                global_cfg.display()
            );
        }
        LoopsConfigInitOutcome::Overwritten => {
            println!(
                "Overwritten: {} (set auto_approve_in_sandbox = true after reviewing)",
                global_cfg.display()
            );
        }
        LoopsConfigInitOutcome::Kept => {
            println!("Kept: {}", global_cfg.display());
        }
    }
    Ok(outcome)
}

fn cmd_init_with(
    paths: &CockpitPaths,
    global: bool,
    repo: Option<PathBuf>,
    confirm: impl FnOnce(&Path) -> bool,
) -> Result<(), LoopError> {
    if global {
        init_global_config(paths, confirm)?;
        match repo {
            Some(repo) => {
                init_repo_loops(&repo)?;
                println!(
                    "Inicializado repositório: {}",
                    repo.join(".loops").display()
                );
            }
            None => {
                println!(
                    "Fora de um repositório git: apenas a configuração global foi verificada."
                );
            }
        }
        return Ok(());
    }

    let repo = repo.ok_or_else(|| {
        LoopError::usage(
            "diretório atual não está dentro de um repositório git (use --global para configurar apenas ~/.config/tchelvis/loops.toml)",
        )
    })?;
    init_repo_loops(&repo)?;
    println!(
        "Inicializado repositório: {}",
        repo.join(".loops").display()
    );

    let global_cfg = paths.config_dir.join("loops.toml");
    if fs::symlink_metadata(&global_cfg).is_err() {
        println!(
            "Aviso: {} não existe; rode 'tchelvis loop init --global' para criá-lo.",
            global_cfg.display()
        );
    }
    Ok(())
}

fn cmd_init(paths: &CockpitPaths, global: bool) -> Result<(), LoopError> {
    cmd_init_with(
        paths,
        global,
        try_find_git_repo_root(),
        prompt_overwrite_loops_config,
    )
}

fn cmd_new(paths: &CockpitPaths, name: &str, stages: &[String]) -> Result<(), LoopError> {
    let repo = find_git_repo_root().map_err(|e| LoopError::usage(format!("{e:#}")))?;
    if !is_valid_slug(name, 48) {
        return Err(LoopError::usage(format!(
            "nome de workflow inválido '{name}' (use apenas [a-z0-9-]+)"
        )));
    }

    if let Some(dir) = open_dir_nofollow_from_root(&repo, &[".loops", "loops"])
        .map_err(|e| LoopError::usage(format!("{e:#}")))?
    {
        if read_regular_file_at(
            dir.as_fd(),
            &format!("{name}.toml"),
            MAX_WORKFLOW_TOML_BYTES,
        )
        .map_err(|e| LoopError::usage(format!("{e:#}")))?
        .is_some()
        {
            return Err(LoopError::usage(format!(
                "workflow '{name}' já existe em {}",
                repo.join(".loops/loops")
                    .join(format!("{name}.toml"))
                    .display()
            )));
        }
    }
    let target_wf_path = repo.join(".loops/loops").join(format!("{name}.toml"));
    if fs::symlink_metadata(&target_wf_path).is_ok() {
        return Err(LoopError::usage(format!(
            "arquivo '{}' já existe",
            target_wf_path.display()
        )));
    }

    let (toml_str, new_roles) = build_generated_workflow_and_roles(name, stages)
        .map_err(|e| LoopError::usage(format!("{e:#}")))?;

    let _ =
        ensure_dir_no_symlink(&repo, &[".loops"]).map_err(|e| LoopError::err(format!("{e:#}")))?;
    let wf_dir = ensure_dir_no_symlink(&repo, &[".loops", "loops"])
        .map_err(|e| LoopError::err(format!("{e:#}")))?;
    let roles_dir = ensure_dir_no_symlink(&repo, &[".loops", "roles"])
        .map_err(|e| LoopError::err(format!("{e:#}")))?;

    for (role_name, role_md) in new_roles {
        let global_exists = open_dir_nofollow_from_root(&paths.config_dir, &["loops", "roles"])
            .ok()
            .flatten()
            .and_then(|d| {
                read_regular_file_at(d.as_fd(), &format!("{role_name}.md"), MAX_ROLE_MD_BYTES).ok()
            })
            .flatten()
            .is_some();
        if !global_exists {
            let role_path = roles_dir.join(format!("{role_name}.md"));
            let _ = write_if_absent_nofollow(&role_path, &role_md, 0o644)
                .map_err(|e| LoopError::err(format!("{e:#}")))?;
        }
    }

    let wf_path = wf_dir.join(format!("{name}.toml"));
    if !write_if_absent_nofollow(&wf_path, &toml_str, 0o644)
        .map_err(|e| LoopError::err(format!("{e:#}")))?
    {
        return Err(LoopError::usage(format!(
            "workflow '{name}' já existe em {}",
            wf_path.display()
        )));
    }

    print!("{toml_str}");
    Ok(())
}

fn collect_workflow_catalog(
    repo_root: Option<&Path>,
    paths: &CockpitPaths,
) -> Result<BTreeMap<String, (WorkflowOrigin, UnresolvedWorkflow)>> {
    let mut catalog = BTreeMap::new();
    for (name, raw) in PRESET_WORKFLOWS {
        if let Ok(wf) = parse_workflow_unresolved(raw) {
            catalog.insert((*name).to_string(), (WorkflowOrigin::Preset, wf));
        }
    }
    if let Some(dir) = open_dir_nofollow_from_root(&paths.config_dir, &["loops", "workflows"])? {
        let global_path = paths.config_dir.join("loops/workflows");
        if let Ok(entries) = fs::read_dir(&global_path) {
            for entry in entries.flatten() {
                let fname = entry.file_name().to_string_lossy().into_owned();
                if let Some(slug) = fname.strip_suffix(".toml") {
                    if is_valid_slug(slug, 48) {
                        if let Ok(Some(raw)) =
                            read_regular_file_at(dir.as_fd(), &fname, MAX_WORKFLOW_TOML_BYTES)
                        {
                            if let Ok(wf) = parse_workflow_unresolved(&raw) {
                                catalog.insert(slug.to_string(), (WorkflowOrigin::Global, wf));
                            }
                        }
                    }
                }
            }
        }
    }
    if let Some(repo) = repo_root {
        let roots = LoopsRoots::for_repo(repo);
        for root in roots.catalog_roots() {
            if let Some(dir) = open_dir_nofollow_from_root(root, &[".loops", "loops"])? {
                let repo_wf_path = root.join(".loops/loops");
                if let Ok(entries) = fs::read_dir(&repo_wf_path) {
                    for entry in entries.flatten() {
                        let fname = entry.file_name().to_string_lossy().into_owned();
                        if let Some(slug) = fname.strip_suffix(".toml") {
                            if is_valid_slug(slug, 48) {
                                if let Ok(Some(raw)) = read_regular_file_at(
                                    dir.as_fd(),
                                    &fname,
                                    MAX_WORKFLOW_TOML_BYTES,
                                ) {
                                    if let Ok(wf) = parse_workflow_unresolved(&raw) {
                                        catalog
                                            .insert(slug.to_string(), (WorkflowOrigin::Repo, wf));
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }
    Ok(catalog)
}

fn cmd_list(paths: &CockpitPaths, runs: bool, active: bool, all: bool) -> Result<(), LoopError> {
    if runs || active {
        let empty_msg = if active {
            "Nenhum loop em execução."
        } else {
            "Nenhuma execução registrada."
        };
        let db_path = paths.orch_db_file();
        if !db_path.exists() {
            println!("{empty_msg}");
            return Ok(());
        }
        let store = OrchStore::open(&db_path).map_err(|e| LoopError::err(format!("{e:#}")))?;
        let mut items = store
            .list_loops()
            .map_err(|e| LoopError::err(format!("{e:#}")))?;
        if active {
            items.retain(is_active);
        } else if !all {
            // Without `--all`, scope the list to the current project when inside a git repo.
            if let Some(repo) = try_find_git_repo_root() {
                items.retain(|rec| run_belongs_to_repo(rec, &repo));
            }
        }
        items.sort_by_key(|rec| std::cmp::Reverse(rec.created_at_ms));
        if items.is_empty() {
            println!("{empty_msg}");
            return Ok(());
        }
        for rec in items {
            println!("{}", format_run_list_line(&rec));
        }
        return Ok(());
    }

    let repo = try_find_git_repo_root();
    let catalog = collect_workflow_catalog(repo.as_deref(), paths)
        .map_err(|e| LoopError::err(format!("{e:#}")))?;
    if catalog.is_empty() {
        println!("Nenhum workflow disponível.");
        return Ok(());
    }
    for (name, (origin, wf)) in catalog {
        let origin_label = match origin {
            WorkflowOrigin::Repo => "projeto",
            WorkflowOrigin::Global => "global",
            WorkflowOrigin::Preset => "preset",
        };
        let desc = if wf.description.is_empty() {
            String::new()
        } else {
            format!(" — {}", sanitize_single_line(&wf.description, Some(200)))
        };
        println!("{name}\t[{origin_label}]{desc}");
    }
    Ok(())
}

fn format_run_list_line(rec: &LoopRunRecord) -> String {
    let notify_note = if rec.notify_state == "undelivered" {
        " [aviso não entregue]"
    } else if rec.notify_state == "pending" {
        " [aviso pendente]"
    } else {
        ""
    };
    let orphan_note = if run_dir_missing(Path::new(&rec.dir)) {
        " [órfã: worktree ausente]"
    } else {
        ""
    };
    format!(
        "{}\t{}\t{}{}{}",
        rec.run_id, rec.workflow, rec.status, notify_note, orphan_note
    )
}

/// Project root that owns a run, derived from `<repo>/.loops/runs/<run_id>`.
fn project_root_from_run_dir(dir: &str) -> Option<PathBuf> {
    let dir = Path::new(dir);
    let runs = dir.parent()?;
    if runs.file_name()? != "runs" {
        return None;
    }
    let loops = runs.parent()?;
    if loops.file_name()? != ".loops" {
        return None;
    }
    let root = loops.parent()?;
    Some(fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf()))
}

fn run_belongs_to_repo(rec: &LoopRunRecord, repo: &Path) -> bool {
    project_root_from_run_dir(&rec.dir).is_some_and(|root| root == repo)
}

fn parse_use_overrides(raw_flags: &[String]) -> Result<Vec<(String, ModelChoice)>, LoopError> {
    let mut parsed = Vec::with_capacity(raw_flags.len());
    for raw in raw_flags {
        let item = parse_use_flag(raw).map_err(|e| LoopError::usage(format!("{e:#}")))?;
        parsed.push(item);
    }
    Ok(parsed)
}

fn stage_resolution_summary(
    st: &StageResolution,
    include_origin_label: bool,
    mark_repo: bool,
) -> String {
    if let Some(cmd) = &st.command {
        let repo_mark = if mark_repo && st.command_from_repo {
            " [repositório]"
        } else {
            ""
        };
        if include_origin_label {
            format!(
                "  {} (command): {} — origem: {}{}",
                st.stage_id, cmd, st.source, repo_mark
            )
        } else {
            format!(
                "  {} (command): {} [{}{}]",
                st.stage_id, cmd, st.source, repo_mark
            )
        }
    } else {
        let repo_mark = if mark_repo && st.from_repo {
            " [repositório]"
        } else {
            ""
        };
        let choice_disp = st
            .choice
            .as_ref()
            .map_or_else(|| "command".to_string(), ModelChoice::display);
        if include_origin_label {
            format!(
                "  {} ({}): {} — origem: {}{}",
                st.stage_id, st.role, choice_disp, st.source, repo_mark
            )
        } else {
            format!(
                "  {} ({}): {} [{}{}]",
                st.stage_id, st.role, choice_disp, st.source, repo_mark
            )
        }
    }
}

fn stage_extra_model_lines(st: &StageResolution, mark_repo: bool) -> Vec<String> {
    let mut lines = Vec::new();
    if !st.fallback.is_empty() {
        let list = st
            .fallback
            .iter()
            .map(ModelChoice::display)
            .collect::<Vec<_>>()
            .join(", ");
        let repo_mark = if mark_repo && st.fallback_from_repo {
            " [repositório]"
        } else {
            ""
        };
        lines.push(format!("    fallback: {list}{repo_mark}"));
    }
    if !st.escalate.is_empty() {
        let list = st
            .escalate
            .iter()
            .map(|e| format!("ciclo {} -> {}", e.from_cycle, e.choice.display()))
            .collect::<Vec<_>>()
            .join(", ");
        let repo_mark = if mark_repo && st.escalate_from_repo {
            " [repositório]"
        } else {
            ""
        };
        lines.push(format!("    escalate: {list}{repo_mark}"));
    }
    lines
}

fn warn_fallback_free_check_failures(fallback_planned: &[PlannedCheck], extra_secrets: &[String]) {
    let mut seen = std::collections::BTreeSet::new();
    for item in fallback_planned {
        if let PlanAction::Fail(reason) = &item.action {
            let msg = format!(
                "aviso: fallback {} indisponível ({})",
                item.target.choice.display(),
                reason
            );
            if seen.insert(msg.clone()) {
                eprint_redacted(&msg, extra_secrets);
            }
        }
    }
}

fn cmd_models(
    paths: &CockpitPaths,
    action: Option<ModelsSubcommand>,
    workflow: Option<String>,
) -> Result<(), LoopError> {
    match action {
        Some(ModelsSubcommand::Set {
            spec,
            project,
            global,
        }) => {
            if !project && !global {
                return Err(LoopError::usage(
                    "informe --project ou --global em 'tchelvis loop models set'",
                ));
            }
            let (role, choice) =
                parse_use_flag(&spec).map_err(|e| LoopError::usage(format!("{e:#}")))?;
            if !is_valid_role_name(&role) {
                return Err(LoopError::usage(format!(
                    "nome de role inválido '{role}' (use apenas [a-z0-9-]+)"
                )));
            }
            if project {
                let repo = find_git_repo_root().map_err(|e| LoopError::usage(format!("{e:#}")))?;
                let loops_dir = ensure_dir_no_symlink(&repo, &[".loops"])
                    .map_err(|e| LoopError::err(format!("{e:#}")))?;
                let models_path = loops_dir.join("models.toml");
                write_default_in_toml_file(&models_path, &role, &choice, true)
                    .map_err(|e| LoopError::err(format!("{e:#}")))?;
                println!(
                    "Atualizado [defaults.{role}] = {} em {}",
                    choice.display(),
                    models_path.display()
                );
            } else {
                fs::create_dir_all(&paths.config_dir).map_err(|e| {
                    LoopError::err(format!(
                        "falha ao criar {}: {e:#}",
                        paths.config_dir.display()
                    ))
                })?;
                let cfg_path = paths.config_dir.join("loops.toml");
                write_default_in_toml_file(&cfg_path, &role, &choice, false)
                    .map_err(|e| LoopError::err(format!("{e:#}")))?;
                println!(
                    "Atualizado [defaults.{role}] = {} em {}",
                    choice.display(),
                    cfg_path.display()
                );
            }
            Ok(())
        }
        Some(ModelsSubcommand::Confirm { workflow }) => {
            let repo = find_git_repo_root().map_err(|e| LoopError::usage(format!("{e:#}")))?;
            let cfg = load_loops_config_optional(paths)
                .map_err(|e| LoopError::usage(format!("{e:#}")))?;
            let defaults: RoleDefaults =
                cfg.as_ref().map(|c| c.defaults.clone()).unwrap_or_default();
            let (unresolved, origin) =
                load_workflow_unresolved(&workflow, Some(&repo), paths, None)
                    .map_err(|e| LoopError::usage(format!("{e:#}")))?;
            let project_models = load_project_models_with_fallback(&repo)
                .map_err(|e| LoopError::usage(format!("{e:#}")))?;
            let resolution =
                resolve_workflow(unresolved, origin, &[], project_models.as_ref(), &defaults)
                    .map_err(|errs| LoopError::usage(errs.join("\n")))?;

            if !resolution.needs_confirmation() {
                println!(
                    "Workflow '{workflow}' não possui escolhas vindas do repositório; confirmação desnecessária."
                );
                return Ok(());
            }

            let confirm_path = paths.state_dir.join("loops/confirmed.json");
            record_confirmation(&confirm_path, &repo, &resolution)
                .map_err(|e| LoopError::err(format!("{e:#}")))?;
            println!("Confirmação registrada para '{workflow}':");
            for st in &resolution.stages {
                if st.from_repo
                    || st.command_from_repo
                    || st.fallback_from_repo
                    || st.escalate_from_repo
                {
                    println!("{}", stage_resolution_summary(st, false, false));
                    for extra_line in stage_extra_model_lines(st, true) {
                        println!("{extra_line}");
                    }
                }
            }
            Ok(())
        }
        None => {
            let Some(wf_name) = workflow else {
                return Err(LoopError::usage(
                    "uso: tchelvis loop models <workflow> | models set <role>=<cli[:modelo]> (--project|--global) | models confirm <workflow>",
                ));
            };
            let repo = try_find_git_repo_root();
            let cfg = load_loops_config_optional(paths)
                .map_err(|e| LoopError::usage(format!("{e:#}")))?;
            let defaults: RoleDefaults =
                cfg.as_ref().map(|c| c.defaults.clone()).unwrap_or_default();
            let (unresolved, origin) =
                load_workflow_unresolved(&wf_name, repo.as_deref(), paths, None)
                    .map_err(|e| LoopError::usage(format!("{e:#}")))?;
            let project_models = match &repo {
                Some(r) => load_project_models_with_fallback(r)
                    .map_err(|e| LoopError::usage(format!("{e:#}")))?,
                None => None,
            };
            let resolution =
                resolve_workflow(unresolved, origin, &[], project_models.as_ref(), &defaults)
                    .map_err(|errs| LoopError::usage(errs.join("\n")))?;

            println!("Modelos efetivos de '{wf_name}':");
            for st in &resolution.stages {
                println!("{}", stage_resolution_summary(st, true, true));
                for extra_line in stage_extra_model_lines(st, true) {
                    println!("{extra_line}");
                }
            }
            if resolution.needs_confirmation() {
                if let Some(r) = &repo {
                    let confirm_path = paths.state_dir.join("loops/confirmed.json");
                    let confirmed = is_confirmed(&confirm_path, r, &resolution).unwrap_or(false);
                    if !confirmed {
                        println!(
                            "Confirmação pendente para este repositório: rode 'tchelvis loop models confirm {wf_name}'."
                        );
                    }
                }
            }
            Ok(())
        }
    }
}

fn auth_loops_config(paths: &CockpitPaths) -> Result<LoopsConfig, LoopError> {
    match load_loops_config_optional(paths) {
        Ok(Some(c)) => Ok(c),
        Ok(None) => Ok(LoopsConfig {
            max_concurrent: DEFAULT_MAX_CONCURRENT,
            max_heavy: DEFAULT_MAX_HEAVY,
            auto_approve_in_sandbox: false,
            allow_unsandboxed: false,
            env_pass: Vec::new(),
            sandbox: SandboxConfig::Bwrap {
                home_ro: Vec::new(),
                home_overlay: Vec::new(),
                home_promote: Vec::new(),
                command_network: true,
            },
            build_cache: crate::loops::config::BuildCacheConfig::default(),
            retention: RetentionConfig::default(),
            defaults: RoleDefaults::default(),
            preflight: PreflightConfig::default(),
            agy_warning: true,
            warn_before_timeout_secs: DEFAULT_WARN_BEFORE_TIMEOUT_SECS,
            warn_stall_secs: DEFAULT_WARN_STALL_SECS,
            dirty_tree_policy: crate::loops::config::DirtyTreePolicy::default(),
            dirty_tree_ignore: crate::loops::config::DEFAULT_DIRTY_TREE_IGNORE
                .iter()
                .map(|s| (*s).to_string())
                .collect(),
            scope_ignore: Vec::new(),
            routing: crate::loops::config::RoutingConfig::default(),
            gate: crate::loops::smoke::GateConfig::default(),
        }),
        Err(e) => Err(LoopError::usage(format!("{e:#}"))),
    }
}

async fn cmd_auth(paths: &CockpitPaths, action: Option<AuthSubcommand>) -> Result<(), LoopError> {
    match action {
        None => {
            let opencode_key = resolve_opencode_api_key();
            let extra = collect_extra_secrets(opencode_key.as_deref());
            let cfg = auth_loops_config(paths)?;
            ensure_sandbox_prereqs(&cfg)?;
            let sandbox = build_sandbox(&cfg, paths);
            let auth_dir = TempDirGuard::create(paths.state_dir.join("loops").join(format!(
                ".auth-{}-{}",
                std::process::id(),
                generate_run_id()
            )))
            .map_err(|e| LoopError::err(format!("{e:#}")))?;
            let cancel = install_cancel_signal_flag();
            let clock = SystemClock::new();
            let providers = [
                Provider::Claude,
                Provider::Agy,
                Provider::Opencode,
                Provider::Pi,
            ];
            let outcomes = run_free_checks_with_options(
                &providers,
                sandbox.as_ref(),
                auth_dir.path(),
                &paths.home_dir,
                &cancel,
                &clock,
                opencode_key.as_deref(),
                &[],
            )
            .map_err(LoopError::cancelled)?;
            drop(auth_dir);

            let claude_cred =
                non_empty_regular_file(&paths.home_dir.join(".claude/.credentials.json"));
            let agy_cred =
                resolve_agy_credential(&paths.home_dir, sandbox.agy_state_dir()).is_some();

            let claude_line = match outcomes
                .get(&Provider::Claude)
                .and_then(|o| o.claude_status.as_ref())
            {
                Some(ClaudeStatus::LoggedIn { .. }) => {
                    "claude:   autenticado (claude auth status)".to_string()
                }
                Some(ClaudeStatus::LoggedOut) => {
                    "claude:   ausente (rode 'tchelvis loop auth login claude')".to_string()
                }
                Some(ClaudeStatus::Unknown(reason)) => {
                    if !claude_cred {
                        "claude:   ausente (arquivo ~/.claude/.credentials.json; rode 'tchelvis loop auth login claude')"
                            .to_string()
                    } else {
                        format!("claude:   indeterminado ({})", for_terminal(reason, &extra))
                    }
                }
                None => {
                    if claude_cred {
                        "claude:   autenticado (arquivo ~/.claude/.credentials.json)".to_string()
                    } else {
                        "claude:   ausente (arquivo ~/.claude/.credentials.json)".to_string()
                    }
                }
            };

            let agy_line = if sandbox.kind() == "none" {
                if let Some(out) = outcomes.get(&Provider::Agy).filter(|o| o.list_known) {
                    format!(
                        "agy:      autenticado ({} modelo(s) listado(s) por 'agy models')",
                        out.models.len() / 2
                    )
                } else if agy_cred {
                    "agy:      autenticado (login normal do HOME)".to_string()
                } else {
                    format!("agy:      ausente ({AGY_ABSENT_REASON_UNSANDBOXED})")
                }
            } else {
                match outcomes.get(&Provider::Agy) {
                    Some(out) if !agy_cred || out.account_ok.is_err() => {
                        format!("agy:      ausente ({AGY_ABSENT_REASON})")
                    }
                    Some(out) if out.list_known => {
                        let count = out.models.len() / 2;
                        format!(
                            "agy:      autenticado ({count} modelo(s) listado(s) por 'agy models')"
                        )
                    }
                    _ => {
                        if agy_cred {
                            "agy:      autenticado (token presente; lista indisponível em 'agy models')"
                            .to_string()
                        } else {
                            format!("agy:      ausente ({AGY_ABSENT_REASON})")
                        }
                    }
                }
            };

            let key_label = if opencode_key.is_some() {
                "chave presente"
            } else {
                "sem chave"
            };
            let opencode_line = match outcomes.get(&Provider::Opencode) {
                Some(out) if out.list_known => format!(
                    "opencode: {key_label} ({} modelo(s) listado(s) por 'opencode models'; modelos gratuitos 'opencode/...' funcionam sem chave)",
                    out.models.len()
                ),
                _ => format!(
                    "opencode: {key_label} (OPENCODE_API_KEY; modelos gratuitos 'opencode/...' funcionam sem chave)"
                ),
            };

            let pi_install =
                pi_managed_install(&paths.home_dir, std::env::var_os("PATH").as_deref());
            let pi_line = pi_auth_line(outcomes.get(&Provider::Pi), &pi_install);

            if let Some(header) = auth_header(sandbox.kind()) {
                println!("{header}");
            }
            println!("{claude_line}");
            println!("{agy_line}");
            println!("{opencode_line}");
            println!("{pi_line}");
            if sandbox.kind() == "none" {
                let login_dir = paths
                    .state_dir
                    .join(crate::loops::sandbox::AGY_LOGIN_DIR_REL);
                if fs::symlink_metadata(&login_dir).is_ok() {
                    println!(
                        "agy:      login próprio do loop em {} não é usado sem sandbox",
                        login_dir.display()
                    );
                }
            }
            Ok(())
        }
        Some(AuthSubcommand::Login { cli, provider }) => {
            // Only `agy` depends on the sandbox kind; a broken `loops.toml` must not block the others.
            let mut agy_loop_login = false;
            let cockpit_cfg = CockpitConfig::load_or_default(paths).unwrap_or_default();
            let mux_arc: std::sync::Arc<dyn Multiplexer> =
                match crate::runtime::select::select_runtime(&cockpit_cfg, paths).await {
                    Ok(selected) => selected.mux,
                    Err(_) => std::sync::Arc::new(HerdrClient::default()),
                };
            let mux: &dyn Multiplexer = mux_arc.as_ref();
            let caller_id = crate::runtime::select::resolve_caller_pane_env().unwrap_or_default();
            if caller_id.trim().is_empty() {
                return Err(LoopError::err(
                    "HC_TERMINAL_ID ausente: execute 'tchelvis loop auth login' a partir de um terminal Herdr",
                ));
            }
            let argv: Vec<String> = match cli.as_str() {
                // Redirect ~/.gemini/antigravity-cli to <state>/loops/agy-login with file-only
                // token storage while keeping D-Bus/XDG_RUNTIME_DIR intact so the browser opens.
                "agy" => {
                    let cfg = auth_loops_config(paths)?;
                    agy_loop_login = !matches!(cfg.sandbox, SandboxConfig::Unsandboxed);
                    // The absolute path: a Herdr terminal has its own `PATH`.
                    let bwrap = find_in_path("bwrap");
                    if matches!(cfg.sandbox, SandboxConfig::Unsandboxed) {
                        agy_login_argv(
                            &cfg.sandbox,
                            bwrap.as_deref(),
                            Path::new(""),
                            Path::new(""),
                        )?
                    } else {
                        let login_dir = ensure_private_agy_login_dir(&paths.state_dir)
                            .map_err(|e| LoopError::err(format!("{e:#}")))?;
                        let target_dir = ensure_agy_target_dir(&paths.home_dir)
                            .map_err(|e| LoopError::err(format!("{e:#}")))?;
                        agy_login_argv(&cfg.sandbox, bwrap.as_deref(), &login_dir, &target_dir)?
                    }
                }
                _ => login_argv(&cli, provider.as_deref())?,
            };
            let cwd = std::env::current_dir().unwrap_or_else(|_| paths.home_dir.clone());
            let term = mux
                .spawn(SpawnRequest {
                    cwd,
                    argv,
                    name: None,
                    env: Default::default(),
                    parent: Some(caller_id),
                    labels: Vec::new(),
                    first_message: String::new(),
                })
                .await
                .map_err(|e| LoopError::err(format!("falha ao abrir terminal de login: {e:#}")))?;
            println!("Terminal de login aberto para '{cli}': {}", term.id);
            if agy_loop_login {
                println!(
                    "Esse login é só do loop (salvo em arquivo, sem chaveiro); se o navegador não abrir, copie a URL exibida no terminal."
                );
            }
            println!("Para abrir o terminal: hc attach {}", term.id);
            Ok(())
        }
    }
}

fn open_private_dir_nofollow(dir: &Path, ensure_mode_0700: bool) -> Result<OwnedFd> {
    let raw = dir.to_str().context("caminho não UTF-8")?;
    let c_path = CString::new(raw)?;
    let fd = unsafe {
        libc::open(
            c_path.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        let err = std::io::Error::last_os_error();
        if err.raw_os_error() == Some(libc::ELOOP) {
            bail!("'{}' é um link simbólico e foi recusado", dir.display());
        }
        return Err(err).with_context(|| format!("falha ao abrir '{}'", dir.display()));
    }
    let owned = unsafe { OwnedFd::from_raw_fd(fd) };
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(owned.as_raw_fd(), &mut st) } < 0 {
        return Err(std::io::Error::last_os_error())
            .with_context(|| format!("falha ao inspecionar '{}'", dir.display()));
    }
    if (st.st_mode & libc::S_IFMT) != libc::S_IFDIR {
        bail!("'{}' não é um diretório", dir.display());
    }
    let my_uid = unsafe { libc::geteuid() };
    if st.st_uid != my_uid {
        bail!(
            "'{}' pertence a outro usuário (uid {}; esperado {my_uid})",
            dir.display(),
            st.st_uid
        );
    }
    if ensure_mode_0700 && unsafe { libc::fchmod(owned.as_raw_fd(), 0o700) } < 0 {
        return Err(std::io::Error::last_os_error())
            .with_context(|| format!("falha ao ajustar permissões 0700 de '{}'", dir.display()));
    }
    Ok(owned)
}

fn ensure_private_subdir_nofollow(parent: &Path, name: &str, force_0700: bool) -> Result<PathBuf> {
    let dir = parent.join(name);
    let mut created = false;
    match fs::symlink_metadata(&dir) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                bail!("'{}' é um link simbólico e foi recusado", dir.display());
            }
            if !meta.file_type().is_dir() {
                bail!("'{}' já existe e não é um diretório", dir.display());
            }
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            let mut builder = fs::DirBuilder::new();
            builder.mode(0o700);
            builder
                .create(&dir)
                .with_context(|| format!("falha ao criar diretório {}", dir.display()))?;
            created = true;
        }
        Err(err) => {
            return Err(err).with_context(|| format!("falha ao verificar {}", dir.display()));
        }
    }
    let _owned = open_private_dir_nofollow(&dir, force_0700 || created)?;
    Ok(dir)
}

fn ensure_private_agy_login_dir(state_dir: &Path) -> Result<PathBuf> {
    match fs::symlink_metadata(state_dir) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                bail!(
                    "'{}' é um link simbólico e foi recusado",
                    state_dir.display()
                );
            }
            if !meta.file_type().is_dir() {
                bail!("'{}' já existe e não é um diretório", state_dir.display());
            }
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            fs::create_dir_all(state_dir)
                .with_context(|| format!("falha ao criar diretório {}", state_dir.display()))?;
        }
        Err(err) => {
            return Err(err).with_context(|| format!("falha ao verificar {}", state_dir.display()));
        }
    }
    let loops_dir = ensure_dir_no_symlink(state_dir, &["loops"])?;
    let login_dir = ensure_private_subdir_nofollow(&loops_dir, "agy-login", true)?;
    let token_path = login_dir.join(AGY_TOKEN_FILE);
    if let Ok(meta) = fs::symlink_metadata(&token_path) {
        if meta.file_type().is_symlink() {
            bail!(
                "'{}' é um link simbólico e foi recusado",
                token_path.display()
            );
        }
        if !meta.file_type().is_file() {
            bail!(
                "'{}' já existe e não é um arquivo regular",
                token_path.display()
            );
        }
    }
    Ok(login_dir)
}

fn ensure_agy_target_dir(home_dir: &Path) -> Result<PathBuf> {
    let gemini_dir = ensure_private_subdir_nofollow(home_dir, ".gemini", false)?;
    ensure_private_subdir_nofollow(&gemini_dir, "antigravity-cli", false)
}

fn check_project_models_warnings(
    repo: &Path,
    paths: &CockpitPaths,
    project: Option<&ProjectModels>,
) -> Vec<String> {
    let Some(pm) = project else {
        return Vec::new();
    };
    let mut known_workflows: BTreeMap<String, Vec<String>> = BTreeMap::new();
    if let Ok(catalog) = collect_workflow_catalog(Some(repo), paths) {
        for (name, (_, wf)) in catalog {
            let ids = wf.stages.into_iter().map(|s| s.id).collect();
            known_workflows.insert(name, ids);
        }
    }
    check_project_models_references(pm, &known_workflows)
}

fn install_cancel_signal_flag() -> Arc<AtomicBool> {
    let cancel = Arc::new(AtomicBool::new(false));
    let cancel_task = cancel.clone();
    tokio::spawn(async move {
        let mut sigint =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt()).ok();
        let mut sigterm =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).ok();
        tokio::select! {
            _ = async {
                if let Some(ref mut s) = sigint {
                    s.recv().await
                } else {
                    std::future::pending::<Option<()>>().await
                }
            } => {}
            _ = async {
                if let Some(ref mut s) = sigterm {
                    s.recv().await
                } else {
                    std::future::pending::<Option<()>>().await
                }
            } => {}
        }
        cancel_task.store(true, Ordering::Relaxed);
    });
    cancel
}

fn check_header(workflow: &str, kind: &str) -> String {
    if kind == "none" {
        return format!("Workflow '{workflow}' válido (sandbox: none — SEM SANDBOX).");
    }
    format!("Workflow '{workflow}' válido (sandbox: {kind}).")
}

fn interactive_providers(wf: &Workflow) -> Vec<Provider> {
    let mut providers = BTreeSet::new();
    for stage in &wf.stages {
        if stage.is_command() || stage.diff_only {
            continue;
        }
        if let Some(provider) = stage.provider {
            providers.insert(provider);
        }
        // A fallback or a later escalation can switch the stage to another provider
        // mid-run, so the preflight must validate those CLIs before spending tokens.
        for choice in &stage.fallback {
            providers.insert(choice.provider);
        }
        for escalation in &stage.escalate {
            providers.insert(escalation.choice.provider);
        }
    }
    providers.into_iter().collect()
}

fn ensure_interactive_support_with<F>(wf: &Workflow, mut probe: F) -> Result<()>
where
    F: FnMut(Provider) -> Result<()>,
{
    for provider in interactive_providers(wf) {
        probe(provider).with_context(|| {
            format!(
                "provider '{}' não expõe o protocolo estruturado necessário ao modo interativo",
                provider.as_str()
            )
        })?;
    }
    Ok(())
}

fn ensure_interactive_support(wf: &Workflow) -> Result<()> {
    ensure_interactive_support_with(wf, crate::loops::interactive::check_interactive_support)
}

/// Merges `[[gate.smoke]]` from `.loops/config.toml` into the loop's own gates. A loop entry with
/// the same name wins so a repository can override a project default.
fn merge_smoke_gates(
    workflow: &mut crate::loops::workflow::Workflow,
    gate: &crate::loops::smoke::GateConfig,
) {
    for candidate in &gate.smoke {
        if !workflow
            .smoke_gates
            .iter()
            .any(|existing| existing.name == candidate.name)
        {
            workflow.smoke_gates.push(candidate.clone());
        }
    }
}

/// Human-readable diagnostics for `tchelvis loop check`.
fn smoke_check_lines(workflow: &crate::loops::workflow::Workflow) -> Vec<String> {
    if workflow.smoke_gates.is_empty() {
        return Vec::new();
    }
    let caps = crate::loops::smoke::DisplayCapabilities::detect();
    let mut lines = Vec::new();
    for gate in &workflow.smoke_gates {
        let mode = match &gate.mode {
            crate::loops::smoke::SmokeMode::Cmd { .. } => "cmd".to_string(),
            crate::loops::smoke::SmokeMode::Service { .. } => "start_cmd+health_cmd".to_string(),
        };
        if gate.display == crate::loops::smoke::SmokeDisplay::Virtual {
            let (ok, detail) = caps.diagnose();
            if ok {
                lines.push(format!(
                    "  {} ({}): {} — display virtual ok ({detail})",
                    gate.name,
                    mode,
                    gate.scope.as_str()
                ));
            } else {
                lines.push(format!(
                    "  {} ({}): {} — FALHA: {detail}",
                    gate.name,
                    mode,
                    gate.scope.as_str()
                ));
            }
        } else {
            lines.push(format!(
                "  {} ({}): {}",
                gate.name,
                mode,
                gate.scope.as_str()
            ));
        }
    }
    lines
}

fn cmd_check(
    paths: &CockpitPaths,
    workflow_name: &str,
    live: bool,
    use_overrides_raw: &[String],
    interactive: bool,
) -> Result<(), LoopError> {
    let repo = try_find_git_repo_root();

    let cfg = load_loops_config_required(paths).map_err(|e| LoopError::usage(format!("{e:#}")))?;
    if let Some(warn) = allow_unsandboxed_warning(&cfg) {
        eprintln!("{warn}");
    }
    if let Some(warn) = build_cache_warning(&cfg) {
        eprintln!("{warn}");
    }
    let use_overrides = parse_use_overrides(use_overrides_raw)?;

    let (unresolved, origin) =
        load_workflow_unresolved(workflow_name, repo.as_deref(), paths, None)
            .map_err(|e| LoopError::usage(format!("{e:#}")))?;

    let project_models = match &repo {
        Some(r) => {
            load_project_models_with_fallback(r).map_err(|e| LoopError::usage(format!("{e:#}")))?
        }
        None => None,
    };
    let mut resolution = resolve_workflow(
        unresolved,
        origin,
        &use_overrides,
        project_models.as_ref(),
        &cfg.defaults,
    )
    .map_err(|errs| LoopError::usage(errs.join("\n")))?;
    if interactive {
        ensure_interactive_support(&resolution.workflow)
            .map_err(|e| LoopError::usage(format!("{e:#}")))?;
    }
    merge_smoke_gates(&mut resolution.workflow, &cfg.gate);
    let smoke_diagnostics = smoke_check_lines(&resolution.workflow);
    let opencode_key = opencode_key_for(&resolution.workflow);
    let extra = collect_extra_secrets(opencode_key.as_deref());
    let pi_install = pi_managed_install(&paths.home_dir, std::env::var_os("PATH").as_deref());
    for note in pi_check_notes(&resolution.workflow, &pi_install, cfg.sandbox.kind_str())
        .map_err(LoopError::err)?
    {
        eprint_redacted(&note, &extra);
    }

    let ev_path = evidence_store_path(paths);
    if let Some(r) = &repo {
        let _roles = load_roles_for_workflow(&resolution.workflow, Some(r), paths)
            .map_err(|e| LoopError::usage(format!("{e:#}")))?;
        let dummy_run = r.join(".loops/runs");
        let dummy_ws = paths.state_dir.join("loops");
        if let SandboxConfig::Bwrap {
            ref home_ro,
            ref home_overlay,
            ..
        } = cfg.sandbox
        {
            check_home_ro_does_not_reach(
                &paths.home_dir,
                home_ro,
                &[&dummy_run, &dummy_ws, &ev_path],
            )
            .map_err(|e| LoopError::usage(format!("{e:#}")))?;
            check_home_ro_does_not_reach(
                &paths.home_dir,
                home_overlay,
                &[&dummy_run, &dummy_ws, &ev_path],
            )
            .map_err(|e| LoopError::usage(format!("{e:#}")))?;
        }
        for warn in check_project_models_warnings(r, paths, project_models.as_ref()) {
            eprintln!("aviso: {warn}");
        }
        let roots = LoopsRoots::for_repo(r);
        let role_names: Vec<&str> = resolution
            .workflow
            .stages
            .iter()
            .filter(|st| !st.is_command())
            .map(|st| st.role.as_str())
            .collect();
        let divergences =
            detect_worktree_divergences(&roots, &resolution.workflow.name, &role_names);
        for warn in format_worktree_divergence_warnings(&divergences) {
            eprintln!("{warn}");
        }
    } else {
        let _roles = load_roles_for_workflow(&resolution.workflow, None, paths)
            .map_err(|e| LoopError::usage(format!("{e:#}")))?;
        let dummy_ws = paths.state_dir.join("loops");
        if let SandboxConfig::Bwrap {
            ref home_ro,
            ref home_overlay,
            ..
        } = cfg.sandbox
        {
            check_home_ro_does_not_reach(&paths.home_dir, home_ro, &[&dummy_ws, &ev_path])
                .map_err(|e| LoopError::usage(format!("{e:#}")))?;
            check_home_ro_does_not_reach(&paths.home_dir, home_overlay, &[&dummy_ws, &ev_path])
                .map_err(|e| LoopError::usage(format!("{e:#}")))?;
        }
    }

    ensure_sandbox_prereqs(&cfg)?;
    let sandbox = build_sandbox(&cfg, paths);
    let check_dir = TempDirGuard::create(paths.state_dir.join("loops").join(format!(
        ".check-{}-{}",
        std::process::id(),
        generate_run_id()
    )))
    .map_err(|e| LoopError::err(format!("{e:#}")))?;
    let exposures = sandbox.check(check_dir.path()).map_err(|e| {
        LoopError::err(format!(
            "falha na verificação do sandbox ({}): {e:#}",
            sandbox.kind()
        ))
    })?;

    let split = probe_targets_split(&resolution.workflow);
    let all_targets: Vec<ProbeTarget> = split
        .required
        .iter()
        .chain(split.deferred.iter())
        .chain(split.fallback_only.iter())
        .cloned()
        .collect();
    let providers = distinct_providers(&all_targets);
    let pi_providers = pi_providers_of(&all_targets);
    let cancel = install_cancel_signal_flag();
    let clock = SystemClock::new();
    let free_outcomes = run_free_checks_with_options(
        &providers,
        sandbox.as_ref(),
        check_dir.path(),
        &paths.home_dir,
        &cancel,
        &clock,
        opencode_key.as_deref(),
        &pi_providers,
    )
    .map_err(LoopError::cancelled)?;

    let mut evidence = EvidenceStore::open(&ev_path);
    if let Some(warn) = evidence.warning() {
        eprint_redacted(&format!("aviso: {warn}"), &extra);
    }

    let path_var = std::env::var_os("PATH");
    let identities = build_cli_identities(
        &providers,
        &free_outcomes,
        &paths.home_dir,
        sandbox.agy_state_dir(),
        opencode_key.as_deref(),
        sandbox.kind(),
        evidence.salt(),
        path_var.as_deref(),
    );
    let checks = build_free_checks_for_targets(
        &split.required,
        &free_outcomes,
        &paths.home_dir,
        sandbox.agy_state_dir(),
        opencode_key.as_deref(),
        sandbox.kind(),
    );
    let mut account_errs = Vec::new();
    for chk in &checks {
        if let Err(reason) = &chk.account_ok {
            if !account_errs.contains(reason) {
                account_errs.push(reason.clone());
            }
        }
    }
    if !account_errs.is_empty() {
        let joined = account_errs.join("\n");
        let refs: Vec<&str> = extra.iter().map(|s| s.as_str()).collect();
        return Err(LoopError::err(redact_loop_text(&joined, &refs)));
    }

    let now_ms = unix_now_ms();
    let fallback_checks = build_free_checks_for_targets(
        &split.fallback_only,
        &free_outcomes,
        &paths.home_dir,
        sandbox.agy_state_dir(),
        opencode_key.as_deref(),
        sandbox.kind(),
    );
    let fallback_planned = plan_preflight(
        &split.fallback_only,
        &fallback_checks,
        &evidence,
        &cfg.preflight,
        &identities,
        now_ms,
    );
    warn_fallback_free_check_failures(&fallback_planned, &extra);

    let planned = plan_preflight(
        &split.required,
        &checks,
        &evidence,
        &cfg.preflight,
        &identities,
        now_ms,
    );

    println!("{}", check_header(workflow_name, sandbox.kind()));
    if exposures.is_empty() {
        println!("Exposições do sandbox: nenhuma adicional detectada.");
    } else {
        println!("Exposições do sandbox:");
        for exp in &exposures {
            println!("  - {exp}");
        }
    }
    if !smoke_diagnostics.is_empty() {
        println!("Gate smoke:");
        for line in &smoke_diagnostics {
            println!("{line}");
        }
    }
    println!("Modelos resolvidos:");
    for st in &resolution.stages {
        if let Some(cmd) = &st.command {
            println!(
                "  {} (command): {} [determinístico — sem probe de modelo]",
                st.stage_id, cmd
            );
        } else {
            let choice_disp = st
                .choice
                .as_ref()
                .map_or_else(|| "command".to_string(), ModelChoice::display);
            println!(
                "  {} ({}): {} [{}]",
                st.stage_id, st.role, choice_disp, st.source
            );
            for extra_line in stage_extra_model_lines(st, false) {
                println!("{extra_line}");
            }
        }
    }
    println!(
        "Pré-teste (modo: {}, validade: {}h):",
        cfg.preflight.mode.as_str(),
        cfg.preflight.valid_hours
    );
    for item in &planned {
        let summary = match &item.action {
            PlanAction::Evidence => "evidência recente válida (não chama modelo)".to_string(),
            PlanAction::Probe => match cfg.preflight.mode {
                PreflightMode::Always => "chamada real (modo always)".to_string(),
                _ => "chamada real (sem evidência válida)".to_string(),
            },
            PlanAction::FreeOnly => "verificação gratuita ok (não chama modelo)".to_string(),
            PlanAction::Fail(reason) => format!("FALHA: {}", for_terminal(reason, &extra)),
        };
        println!(
            "  {} (etapas: {}): {}",
            item.target.choice.display(),
            item.target.stage_ids.join(", "),
            summary
        );
    }

    for warn in crate::loops::preflight::cost_budget_warnings(&resolution.workflow) {
        println!("Aviso: {warn}");
    }

    if !cfg.auto_approve_in_sandbox {
        println!("Aviso: auto_approve_in_sandbox está false em ~/.config/tchelvis/loops.toml (obrigatório true para rodar).");
    }

    if live {
        for warn in crate::loops::preflight::cost_budget_warnings(&resolution.workflow) {
            println!("Aviso: {warn}");
        }

        if !cfg.auto_approve_in_sandbox {
            return Err(LoopError::usage(
                "auto_approve_in_sandbox = true em ~/.config/tchelvis/loops.toml é obrigatório para --live",
            ));
        }
        let probe_dir = TempDirGuard::create(paths.state_dir.join("loops").join(format!(
            ".check-live-{}-{}",
            std::process::id(),
            generate_run_id()
        )))
        .map_err(|e| LoopError::err(format!("{e:#}")))?;
        let probes = run_preflight_with_options(
            &all_targets,
            sandbox.as_ref(),
            probe_dir.path(),
            &cancel,
            &clock,
            opencode_key.as_deref(),
        );
        if cancel.load(Ordering::Relaxed) {
            return Err(LoopError::cancelled("pré-teste cancelado por sinal"));
        }
        match probes {
            Ok(records) => {
                record_probe_evidence(
                    &mut evidence,
                    &records,
                    &free_outcomes,
                    &paths.home_dir,
                    sandbox.agy_state_dir(),
                    opencode_key.as_deref(),
                    sandbox.kind(),
                    unix_now_ms(),
                    &extra,
                );
                println!("Pré-teste ao vivo concluído ({} modelo(s)):", records.len());
                for rec in records {
                    println!(
                        "  {}: {} — {}ms",
                        rec.provider,
                        rec.model.as_deref().unwrap_or("(padrão)"),
                        rec.duration_ms
                    );
                }
            }
            Err(failures) => {
                discard_failed_probes(&mut evidence, &failures, &extra);
                return Err(LoopError::err(format_probe_failures(&failures, &extra)));
            }
        }
    } else if let Some(fail_msg) = format_plan_failures(&planned, &extra) {
        return Err(LoopError::err(fail_msg));
    }

    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum LoopCallerSource {
    ExplicitFlag(String),
    ExplicitEnv(String),
    AmbientEnv(String),
}

impl LoopCallerSource {
    fn term_id(&self) -> &str {
        match self {
            Self::ExplicitFlag(s) | Self::ExplicitEnv(s) | Self::AmbientEnv(s) => s,
        }
    }

    fn label(&self) -> &'static str {
        match self {
            Self::ExplicitFlag(_) => "--caller",
            Self::ExplicitEnv(_) => "TCHELVIS_CALLER",
            Self::AmbientEnv(_) => "--detach",
        }
    }
}

fn resolve_loop_caller_source(
    flag: Option<&str>,
    tchelvis_caller_env: Option<&str>,
    ambient_env: Option<&str>,
    detach: bool,
) -> Result<Option<LoopCallerSource>, LoopError> {
    if let Some(raw) = flag {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err(LoopError::usage("--caller não pode ser vazio"));
        }
        return Ok(Some(LoopCallerSource::ExplicitFlag(trimmed.to_string())));
    }
    if let Some(trimmed) = tchelvis_caller_env.map(str::trim).filter(|s| !s.is_empty()) {
        return Ok(Some(LoopCallerSource::ExplicitEnv(trimmed.to_string())));
    }
    if detach {
        if let Some(trimmed) = ambient_env.map(str::trim).filter(|s| !s.is_empty()) {
            return Ok(Some(LoopCallerSource::AmbientEnv(trimmed.to_string())));
        }
        return Err(LoopError::usage(
            "--detach requer caller (passe --caller <terminal>, defina TCHELVIS_CALLER ou execute dentro de um terminal de multiplexer com HC_TERMINAL_ID / TCHELVIS_PANE_ID / TERN_PANE)",
        ));
    }
    Ok(None)
}

async fn resolve_caller_info(
    paths: &CockpitPaths,
    explicit_caller: Option<&str>,
    detach: bool,
) -> Result<Option<CallerInfo>, LoopError> {
    let tchelvis_caller_env = std::env::var("TCHELVIS_CALLER").ok();
    let ambient_env = crate::runtime::select::resolve_caller_pane_env();
    let Some(source) = resolve_loop_caller_source(
        explicit_caller,
        tchelvis_caller_env.as_deref(),
        ambient_env.as_deref(),
        detach,
    )?
    else {
        return Ok(None);
    };

    let cfg = CockpitConfig::load_or_default(paths).unwrap_or_default();
    let mux_arc: std::sync::Arc<dyn Multiplexer> =
        match crate::runtime::select::select_runtime(&cfg, paths).await {
            Ok(selected) => selected.mux,
            Err(_) => std::sync::Arc::new(HerdrClient::default()),
        };
    let mux: &dyn Multiplexer = mux_arc.as_ref();
    let term_id = source.term_id();
    let label = source.label();
    match mux.get(term_id).await {
        Ok(term) => match term.created_ms {
            Some(created_ms) => Ok(Some(CallerInfo {
                terminal: term.id,
                created_ms,
            })),
            None => Err(LoopError::usage(format!(
                "{label} requer multiplexer com 'created_ms' válido para o terminal '{term_id}'"
            ))),
        },
        Err(e) => Err(LoopError::err(format!(
            "{label} '{term_id}' inválido ou multiplexer indisponível: {e:#}"
        ))),
    }
}

fn format_ignored_dirty_warning(ignored_paths: &[String]) -> String {
    let preview: Vec<&str> = ignored_paths.iter().take(3).map(String::as_str).collect();
    let suffix = if ignored_paths.len() > 3 {
        format!(", +{}", ignored_paths.len() - 3)
    } else {
        String::new()
    };
    format!(
        "aviso: partindo de HEAD ignorando alterações locais em: {}{}",
        preview.join(", "),
        suffix
    )
}

#[allow(clippy::too_many_arguments)]
struct ThreeLevelPreflightOutput {
    preflight_records: Vec<ProbeRecord>,
    frozen_identities: BTreeMap<Provider, CliIdentity>,
    frozen_salt: [u8; 32],
    cancel: Arc<AtomicBool>,
}

#[allow(clippy::too_many_arguments)]
fn run_three_level_preflight(
    paths: &CockpitPaths,
    cfg: &LoopsConfig,
    sandbox: &(dyn Sandbox + Sync),
    workflow: &Workflow,
    start_cycle: u32,
    start_stage: Option<&str>,
    run_id: &str,
    opencode_key: Option<&str>,
    extra_secrets: &[String],
    verbose: bool,
) -> Result<ThreeLevelPreflightOutput, LoopError> {
    let ev_path = evidence_store_path(paths);
    let cancel = install_cancel_signal_flag();
    let split = probe_targets_split_for_start(workflow, start_cycle, start_stage);
    let all_targets: Vec<ProbeTarget> = split
        .required
        .iter()
        .chain(split.deferred.iter())
        .chain(split.fallback_only.iter())
        .cloned()
        .collect();
    let providers = distinct_providers(&all_targets);
    let preflight_dir = TempDirGuard::create(
        paths
            .state_dir
            .join("loops")
            .join(format!(".preflight-{run_id}")),
    )
    .map_err(|e| LoopError::err(format!("{e:#}")))?;
    let clock = SystemClock::new();

    let pi_providers = pi_providers_of(&all_targets);
    let free_outcomes = run_free_checks_with_options(
        &providers,
        sandbox,
        preflight_dir.path(),
        &paths.home_dir,
        &cancel,
        &clock,
        opencode_key,
        &pi_providers,
    )
    .map_err(|_| LoopError::cancelled("execução cancelada durante o pré-teste"))?;

    let mut evidence = EvidenceStore::open(&ev_path);
    if let Some(warn) = evidence.warning() {
        eprint_redacted(&format!("aviso: {warn}"), extra_secrets);
    }

    let path_var = std::env::var_os("PATH");
    let initial_identities = build_cli_identities(
        &providers,
        &free_outcomes,
        &paths.home_dir,
        sandbox.agy_state_dir(),
        opencode_key,
        sandbox.kind(),
        evidence.salt(),
        path_var.as_deref(),
    );
    let now_ms = unix_now_ms();
    let fallback_checks = build_free_checks_for_targets(
        &split.fallback_only,
        &free_outcomes,
        &paths.home_dir,
        sandbox.agy_state_dir(),
        opencode_key,
        sandbox.kind(),
    );
    let fallback_planned = plan_preflight(
        &split.fallback_only,
        &fallback_checks,
        &evidence,
        &cfg.preflight,
        &initial_identities,
        now_ms,
    );
    warn_fallback_free_check_failures(&fallback_planned, extra_secrets);

    let free_checks = build_free_checks_for_targets(
        &split.required,
        &free_outcomes,
        &paths.home_dir,
        sandbox.agy_state_dir(),
        opencode_key,
        sandbox.kind(),
    );
    let planned = plan_preflight(
        &split.required,
        &free_checks,
        &evidence,
        &cfg.preflight,
        &initial_identities,
        now_ms,
    );
    let deferred_checks = build_free_checks_for_targets(
        &split.deferred,
        &free_outcomes,
        &paths.home_dir,
        sandbox.agy_state_dir(),
        opencode_key,
        sandbox.kind(),
    );
    let deferred_planned = plan_preflight(
        &split.deferred,
        &deferred_checks,
        &evidence,
        &cfg.preflight,
        &initial_identities,
        now_ms,
    );
    let mut level1_planned = planned.clone();
    level1_planned.extend(deferred_planned);
    if let Some(fail_msg) = format_plan_failures(&level1_planned, extra_secrets) {
        return Err(LoopError::err(fail_msg));
    }

    let to_probe: Vec<ProbeTarget> = planned
        .iter()
        .filter(|p| matches!(p.action, PlanAction::Probe))
        .map(|p| p.target.clone())
        .collect();

    if verbose {
        eprintln!(
            "Pré-teste: {} modelo(s) via chamada real ({} no total)...",
            to_probe.len(),
            split.required.len()
        );
    }

    let probed_records = if to_probe.is_empty() {
        Vec::new()
    } else {
        let preflight_res = run_preflight_with_options(
            &to_probe,
            sandbox,
            preflight_dir.path(),
            &cancel,
            &clock,
            opencode_key,
        );
        if cancel.load(Ordering::Relaxed) {
            return Err(LoopError::cancelled(
                "execução cancelada durante o pré-teste",
            ));
        }
        match preflight_res {
            Ok(records) => {
                record_probe_evidence(
                    &mut evidence,
                    &records,
                    &free_outcomes,
                    &paths.home_dir,
                    sandbox.agy_state_dir(),
                    opencode_key,
                    sandbox.kind(),
                    unix_now_ms(),
                    extra_secrets,
                );
                records
            }
            Err(failures) => {
                discard_failed_probes(&mut evidence, &failures, extra_secrets);
                return Err(LoopError::err(format_probe_failures(
                    &failures,
                    extra_secrets,
                )));
            }
        }
    };
    drop(preflight_dir);
    let preflight_records = assemble_preflight_records(&planned, probed_records);
    let frozen_salt = *evidence.salt();
    let frozen_identities = build_cli_identities(
        &providers,
        &free_outcomes,
        &paths.home_dir,
        sandbox.agy_state_dir(),
        opencode_key,
        sandbox.kind(),
        &frozen_salt,
        path_var.as_deref(),
    );

    Ok(ThreeLevelPreflightOutput {
        preflight_records,
        frozen_identities,
        frozen_salt,
        cancel,
    })
}

async fn launch_detached_engine(
    caller: Option<&CallerInfo>,
    repo: &Path,
    run_id: &str,
    store: &OrchStore,
    extra_secrets: &[String],
) -> Result<(), LoopError> {
    let caller_term = caller
        .map(|c| c.terminal.as_str())
        .ok_or_else(|| LoopError::usage("--detach requer caller Herdr"))?;
    // The same binary, whatever `PATH` the Herdr terminal has.
    let exe = std::env::current_exe()
        .map_err(|e| LoopError::err(format!("falha ao localizar binário tchelvis: {e:#}")))?
        .to_string_lossy()
        .into_owned();
    let mux_arc: std::sync::Arc<dyn Multiplexer> = match CockpitPaths::resolve() {
        Ok(paths) => {
            let cfg = CockpitConfig::load_or_default(&paths).unwrap_or_default();
            match crate::runtime::select::select_runtime(&cfg, &paths).await {
                Ok(selected) => selected.mux,
                Err(_) => std::sync::Arc::new(HerdrClient::default()),
            }
        }
        Err(_) => std::sync::Arc::new(HerdrClient::default()),
    };
    let mux: &dyn Multiplexer = mux_arc.as_ref();
    let argv = detached_engine_argv(exe, run_id);
    let term_name = loop_terminal_name(run_id);
    if let Err(e) = mux
        .spawn(SpawnRequest {
            cwd: repo.to_path_buf(),
            argv,
            name: term_name,
            env: Default::default(),
            parent: Some(caller_term.to_string()),
            labels: vec![("cockpit.loop_run".to_string(), run_id.to_string())],
            first_message: String::new(),
        })
        .await
    {
        let _ = store.mark_loop_launch_failed(run_id, unix_now_ms());
        let refs: Vec<&str> = extra_secrets.iter().map(|s| s.as_str()).collect();
        return Err(LoopError::err(redact_loop_text(
            &format!("falha ao iniciar terminal do loop via Herdr: {e:#}"),
            &refs,
        )));
    }
    Ok(())
}

fn detached_engine_argv(exe: String, run_id: &str) -> Vec<String> {
    vec![
        exe,
        "loop".to_string(),
        "engine".to_string(),
        run_id.to_string(),
    ]
}

fn validate_domain_tag(tag: &str) -> Result<&str> {
    let trimmed = tag.trim();
    if trimmed.is_empty()
        || trimmed.len() > 64
        || trimmed.starts_with('.')
        || !trimmed
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        bail!("tag de domínio inválida: '{tag}' (use apenas [a-zA-Z0-9_-])");
    }
    Ok(trimmed)
}

fn load_domain_skills(
    tags: &[String],
    repo_root: &Path,
    home_dir: &Path,
) -> Result<BTreeMap<String, String>> {
    let mut out = BTreeMap::new();
    if tags.is_empty() {
        return Ok(out);
    }
    let canon_home = fs::canonicalize(home_dir)
        .with_context(|| format!("falha ao resolver HOME '{}'", home_dir.display()))?;
    let canon_repo = fs::canonicalize(repo_root).with_context(|| {
        format!(
            "falha ao resolver raiz do repositório '{}'",
            repo_root.display()
        )
    })?;
    let forbidden_roots = [
        canon_home.join(".config/tchelvis"),
        canon_home.join(".local/share/tchelvis"),
        canon_home.join(".local/state/tchelvis"),
    ];

    for raw_tag in tags {
        let tag = validate_domain_tag(raw_tag)?;
        let candidates = [
            repo_root.join(".agents/skills").join(tag).join("SKILL.md"),
            home_dir
                .join(".agent-hub/skills")
                .join(tag)
                .join("SKILL.md"),
            home_dir.join(".agents/skills").join(tag).join("SKILL.md"),
        ];

        let mut resolved = None;
        for candidate in &candidates {
            match fs::canonicalize(candidate) {
                Ok(canon) => {
                    resolved = Some(canon);
                    break;
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(e) => {
                    return Err(e).with_context(|| {
                        format!(
                            "falha ao resolver skill de domínio '{tag}' em {}",
                            candidate.display()
                        )
                    });
                }
            }
        }

        let Some(canon_skill) = resolved else {
            let searched = candidates
                .iter()
                .map(|p| p.display().to_string())
                .collect::<Vec<_>>()
                .join(", ");
            bail!("skill de domínio '{tag}' não encontrada (caminhos consultados: {searched})");
        };

        if !canon_skill.starts_with(&canon_repo) && !canon_skill.starts_with(&canon_home) {
            bail!(
                "skill de domínio '{tag}' aponta para fora de HOME e do repositório ({})",
                canon_skill.display()
            );
        }
        if forbidden_roots.iter().any(|r| canon_skill.starts_with(r)) {
            bail!(
                "skill de domínio '{tag}' aponta para diretório interno do tchelvis ({})",
                canon_skill.display()
            );
        }
        let meta = fs::metadata(&canon_skill).with_context(|| {
            format!(
                "falha ao inspecionar skill de domínio '{tag}' em {}",
                canon_skill.display()
            )
        })?;
        if !meta.is_file() {
            bail!(
                "skill de domínio '{tag}' não é um arquivo regular: {}",
                canon_skill.display()
            );
        }
        if meta.len() > MAX_ROLE_MD_BYTES as u64 {
            bail!(
                "skill de domínio '{tag}' excede o tamanho máximo permitido ({MAX_ROLE_MD_BYTES} bytes)"
            );
        }
        let content = fs::read_to_string(&canon_skill).with_context(|| {
            format!(
                "falha ao ler skill de domínio '{tag}' em {}",
                canon_skill.display()
            )
        })?;
        out.insert(format!("domain-{tag}.md"), content);
    }
    Ok(out)
}

#[allow(clippy::too_many_arguments)]
async fn cmd_run(
    paths: &CockpitPaths,
    workflow_arg: Option<String>,
    prompt_arg: Option<String>,
    input_file: Option<PathBuf>,
    from_head: bool,
    from_ref: Option<String>,
    strict: bool,
    max_cycles: Option<u32>,
    max_turns: Option<u64>,
    max_tokens: Option<u64>,
    max_cost_usd: Option<f64>,
    use_overrides_raw: Vec<String>,
    interactive: bool,
    detach: bool,
    caller_flag: Option<String>,
    verbose: bool,
    ticket_id: Option<String>,
    cli_gate_cmds: Vec<String>,
    smoke: bool,
    commit_on_pass: bool,
    forced_run_id: Option<String>,
) -> Result<i32, LoopError> {
    if let Some(ref id) = forced_run_id {
        validate_run_id(id).map_err(LoopError::usage)?;
    }
    if let Some(mc) = max_cycles {
        if !(1..=20).contains(&mc) {
            return Err(LoopError::usage("--max-cycles deve ficar entre 1 e 20"));
        }
    }
    if let Some(mt) = max_turns {
        if mt == 0 {
            return Err(LoopError::usage("--max-turns deve ser maior que zero"));
        }
    }
    if let Some(mtok) = max_tokens {
        if mtok == 0 {
            return Err(LoopError::usage("--max-tokens deve ser maior que zero"));
        }
    }
    if let Some(mcost) = max_cost_usd {
        if !mcost.is_finite() || mcost <= 0.0 {
            return Err(LoopError::usage(
                "--max-cost-usd deve ser finito e maior que zero",
            ));
        }
    }

    // A global latch (disk/sandbox/network) refuses the dispatch before any lookup, workspace, or
    // token spend. Provider latches are checked once the workflow tells us which providers it uses.
    {
        let store =
            OrchStore::open(&paths.orch_db_file()).map_err(|e| LoopError::err(format!("{e:#}")))?;
        ensure_no_infra_pause(&store, &[])?;
    }

    let bound_ticket = if let Some(ref tid) = ticket_id {
        let store =
            OrchStore::open(&paths.orch_db_file()).map_err(|e| LoopError::err(format!("{e:#}")))?;
        let found = store
            .get_ticket(tid)
            .map_err(|e| LoopError::err(format!("{e:#}")))?
            .ok_or_else(|| LoopError::usage(format!("ticket '{tid}' não encontrado em orch.db")))?;
        Some(found)
    } else if let Some(ref path) = input_file {
        let canon = std::fs::canonicalize(path).unwrap_or_else(|_| path.clone());
        let canon_str = canon.to_string_lossy().into_owned();
        OrchStore::open(&paths.orch_db_file())
            .ok()
            .and_then(|s| s.get_ticket_by_source_path(&canon_str).ok().flatten())
    } else {
        None
    };

    let input_prompt = match (prompt_arg, input_file.as_ref()) {
        (Some(p), None) => p,
        (None, Some(path)) => read_regular_file_nofollow(path, MAX_INPUT_FILE_BYTES)
            .map_err(|e| LoopError::usage(format!("{e:#}")))?,
        (None, None) => {
            if let Some(ref t) = bound_ticket {
                if let Some(ref src) = t.source_path {
                    let src_path = Path::new(src);
                    if src_path.is_file() {
                        read_regular_file_nofollow(src_path, MAX_INPUT_FILE_BYTES)
                            .map_err(|e| LoopError::usage(format!("{e:#}")))?
                    } else if !t.briefing_md.trim().is_empty() {
                        t.briefing_md.clone()
                    } else {
                        t.title.clone()
                    }
                } else if !t.briefing_md.trim().is_empty() {
                    t.briefing_md.clone()
                } else {
                    t.title.clone()
                }
            } else {
                return Err(LoopError::usage(
                    "informe [prompt], --input-file <arquivo> ou --ticket <id>",
                ));
            }
        }
        (Some(_), Some(_)) => {
            return Err(LoopError::usage(
                "[prompt] e --input-file são mutuamente exclusivos",
            ));
        }
    };
    if input_prompt.trim().is_empty() {
        return Err(LoopError::usage("a tarefa (prompt) não pode estar vazia"));
    }

    let parsed_input_fm = if input_file.is_some() || bound_ticket.is_some() {
        crate::tickets::markdown::parse_ticket_markdown(&input_prompt)
            .ok()
            .map(|p| p.frontmatter)
    } else {
        None
    };
    let is_integration_ticket = parsed_input_fm
        .as_ref()
        .and_then(|fm| fm.kind.as_deref())
        .is_some_and(|kind| kind.eq_ignore_ascii_case("integration"));
    let run_smoke = smoke || is_integration_ticket;
    let expected_build_secs = parsed_input_fm
        .as_ref()
        .and_then(|fm| fm.expected_build_secs);
    let execution_mode = if interactive {
        ExecutionMode::Interactive
    } else {
        ExecutionMode::Headless
    };

    let workflow_name = workflow_arg
        .filter(|w| !w.trim().is_empty())
        .or_else(|| {
            bound_ticket
                .as_ref()
                .and_then(|t| t.workflow.clone())
                .filter(|w| !w.trim().is_empty())
        })
        .or_else(|| {
            parsed_input_fm
                .as_ref()
                .and_then(|fm| fm.workflow.clone())
                .filter(|w| !w.trim().is_empty())
        })
        .ok_or_else(|| {
            LoopError::usage("informe <workflow> ou defina 'workflow:' / 'loop_profile:' no ticket")
        })?;

    let mut effective_gate_cmds: Vec<String> = Vec::new();
    let mut allowed_files: Vec<String> = Vec::new();
    let mut effective_domains: Vec<String> = Vec::new();
    if let Some(ref t) = bound_ticket {
        for cmd in &t.gate_cmds {
            if !effective_gate_cmds.contains(cmd) {
                effective_gate_cmds.push(cmd.clone());
            }
        }
        for f in &t.files {
            if !allowed_files.contains(f) {
                allowed_files.push(f.clone());
            }
        }
        for d in &t.domain {
            if !effective_domains.contains(d) {
                effective_domains.push(d.clone());
            }
        }
    }
    if let Some(ref fm) = parsed_input_fm {
        for cmd in &fm.gate_cmds {
            if !effective_gate_cmds.contains(cmd) {
                effective_gate_cmds.push(cmd.clone());
            }
        }
        if allowed_files.is_empty() {
            for f in &fm.files {
                if !allowed_files.contains(f) {
                    allowed_files.push(f.clone());
                }
            }
        }
        for d in &fm.domain {
            if !effective_domains.contains(d) {
                effective_domains.push(d.clone());
            }
        }
    }
    for cmd in cli_gate_cmds {
        if !effective_gate_cmds.contains(&cmd) {
            effective_gate_cmds.push(cmd);
        }
    }
    let use_overrides = parse_use_overrides(&use_overrides_raw)?;

    let cfg = load_loops_config_required(paths).map_err(|e| LoopError::usage(format!("{e:#}")))?;
    if let Some(warn) = build_cache_warning(&cfg) {
        eprintln!("{warn}");
    }
    if !cfg.auto_approve_in_sandbox {
        return Err(LoopError::usage(
            "auto_approve_in_sandbox = true é obrigatório em ~/.config/tchelvis/loops.toml (revise os limites do sandbox antes de ativar)",
        ));
    }

    let repo = find_git_repo_root().map_err(|e| LoopError::usage(format!("{e:#}")))?;
    let domain_skills = load_domain_skills(&effective_domains, &repo, &paths.home_dir)
        .map_err(|e| LoopError::usage(format!("{e:#}")))?;
    let (mut unresolved, origin) =
        load_workflow_unresolved(&workflow_name, Some(&repo), paths, max_cycles)
            .map_err(|e| LoopError::usage(format!("{e:#}")))?;
    if let Some(mt) = max_turns {
        unresolved.max_turns = Some(mt);
    }
    if let Some(mtok) = max_tokens {
        unresolved.max_tokens = Some(mtok);
    }
    if let Some(mcost) = max_cost_usd {
        unresolved.max_cost_usd = Some(mcost);
    }
    let project_models =
        load_project_models_with_fallback(&repo).map_err(|e| LoopError::usage(format!("{e:#}")))?;
    let without_use = resolve_workflow(
        unresolved.clone(),
        origin,
        &[],
        project_models.as_ref(),
        &cfg.defaults,
    );
    let mut resolution = resolve_workflow(
        unresolved,
        origin,
        &use_overrides,
        project_models.as_ref(),
        &cfg.defaults,
    )
    .map_err(|errs| LoopError::usage(errs.join("\n")))?;
    if !effective_gate_cmds.is_empty()
        && !resolution.workflow.inject_gate_cmds(&effective_gate_cmds)
    {
        eprintln!(
            "aviso: workflow '{}' não possui etapa gate; gate_cmds ignorados",
            resolution.workflow.name
        );
    }
    merge_smoke_gates(&mut resolution.workflow, &cfg.gate);
    resolution.workflow.run_smoke = run_smoke;
    if commit_on_pass {
        resolution.workflow.commit_on_pass = true;
    }
    if execution_mode.is_interactive() {
        ensure_interactive_support(&resolution.workflow)
            .map_err(|e| LoopError::usage(format!("{e:#}")))?;
    }
    // What is confirmed is the repository's choices, the same ones `models confirm` records,
    // whatever `--use` replaces in this run.
    let to_confirm = without_use.as_ref().unwrap_or(&resolution);

    let roles = load_roles_for_workflow(&resolution.workflow, Some(&repo), paths)
        .map_err(|e| LoopError::usage(format!("{e:#}")))?;

    {
        let store =
            OrchStore::open(&paths.orch_db_file()).map_err(|e| LoopError::err(format!("{e:#}")))?;
        ensure_no_infra_pause(&store, &infra::providers_in_workflow(&resolution.workflow))?;
    }

    let mut run_id = forced_run_id.clone().unwrap_or_else(generate_run_id);
    while repo.join(".loops/runs").join(&run_id).exists()
        || paths.state_dir.join("loops").join(&run_id).exists()
    {
        if forced_run_id.is_some() {
            return Err(LoopError::usage(format!("run_id '{run_id}' já existe")));
        }
        run_id = generate_run_id();
    }
    let run_dir = repo.join(".loops/runs").join(&run_id);
    let workspace_path = paths
        .state_dir
        .join("loops")
        .join(&run_id)
        .join("workspace");
    let ev_path = evidence_store_path(paths);

    if let SandboxConfig::Bwrap {
        ref home_ro,
        ref home_overlay,
        ..
    } = cfg.sandbox
    {
        check_home_ro_does_not_reach(
            &paths.home_dir,
            home_ro,
            &[&run_dir, &workspace_path, &ev_path],
        )
        .map_err(|e| LoopError::usage(format!("{e:#}")))?;
        check_home_ro_does_not_reach(
            &paths.home_dir,
            home_overlay,
            &[&run_dir, &workspace_path, &ev_path],
        )
        .map_err(|e| LoopError::usage(format!("{e:#}")))?;
    }

    // A foreground run without --caller / TCHELVIS_CALLER prints its result: there is nobody to wake.
    let caller = resolve_caller_info(paths, caller_flag.as_deref(), detach).await?;

    // Check max_concurrent in orch.db
    check_dispatch_disk_gate(paths, &cfg, 1)?;

    let store =
        OrchStore::open(&paths.orch_db_file()).map_err(|e| LoopError::err(format!("{e:#}")))?;
    let active_count = store
        .list_loops()
        .map_err(|e| LoopError::err(format!("{e:#}")))?
        .into_iter()
        .filter(is_active)
        .count();
    if active_count >= cfg.max_concurrent as usize {
        return Err(LoopError::err(format!(
            "limite de concorrência atingido ({active_count}/{} loops em execução)",
            cfg.max_concurrent
        )));
    }

    // 1. Sandbox check
    ensure_sandbox_prereqs(&cfg)?;
    let sandbox = build_sandbox(&cfg, paths);
    let sandbox_probe_dir = TempDirGuard::create(
        paths
            .state_dir
            .join("loops")
            .join(format!(".sandbox-check-{run_id}")),
    )
    .map_err(|e| LoopError::err(format!("{e:#}")))?;
    let exposures = sandbox.check(sandbox_probe_dir.path()).map_err(|e| {
        LoopError::err(format!(
            "verificação do sandbox '{}' falhou: {e:#}",
            sandbox.kind()
        ))
    })?;
    drop(sandbox_probe_dir);

    // 2a. agy consumer-ToS notice, before anything (preflight probes included) runs agy.
    match agy_gate(
        workflow_uses_agy(&resolution.workflow),
        cfg.agy_warning,
        !detach && std::io::stdin().is_terminal(),
    ) {
        AgyGate::Proceed => {}
        AgyGate::Refuse => {
            return Err(LoopError::err(format!(
                "{AGY_NOTICE}\n\nSem terminal interativo para confirmar (--detach ou stdin não é TTY): \
                 execução recusada. Rode em primeiro plano ou defina agy_warning = false."
            )));
        }
        AgyGate::Ask => {
            eprintln!("{AGY_NOTICE}\n");
            eprint!("Continuar o loop usando agy? [y/N]: ");
            let _ = std::io::stderr().flush();
            let mut answer = String::new();
            if std::io::stdin().read_line(&mut answer).is_err() || !is_yes(&answer) {
                return Err(LoopError::err(
                    "execução cancelada: uso do agy não confirmado",
                ));
            }
        }
    }

    // 2b. Model confirmation
    let confirm_file = paths.state_dir.join("loops/confirmed.json");
    if resolution.needs_confirmation()
        && !is_confirmed(&confirm_file, &repo, to_confirm)
            .map_err(|e| LoopError::err(format!("{e:#}")))?
    {
        if detach || !std::io::stdin().is_terminal() {
            return Err(LoopError::err(format!(
                "o workflow '{workflow_name}' usa escolhas de modelo definidas no repositório.\n\
                 Confirme antes com:\n  tchelvis loop models confirm {workflow_name}"
            )));
        }
        eprintln!("Modelos escolhidos para '{workflow_name}':");
        for st in &to_confirm.stages {
            eprintln!("{}", stage_resolution_summary(st, false, true));
            for extra_line in stage_extra_model_lines(st, true) {
                eprintln!("{extra_line}");
            }
        }
        eprint!("Confirmar execução com esses modelos do repositório? [y/N]: ");
        let _ = std::io::stderr().flush();
        let mut answer = String::new();
        if std::io::stdin().read_line(&mut answer).is_err()
            || !matches!(
                answer.trim().to_ascii_lowercase().as_str(),
                "y" | "yes" | "s" | "sim"
            )
        {
            return Err(LoopError::err(
                "execução recusada sem confirmação dos modelos",
            ));
        }
        record_confirmation(&confirm_file, &repo, to_confirm)
            .map_err(|e| LoopError::err(format!("{e:#}")))?;
    }

    // 3. Resolve OPENCODE_API_KEY + secrets for redaction
    let opencode_key = opencode_key_for(&resolution.workflow);
    let extra_secrets = collect_extra_secrets(opencode_key.as_deref());
    let pi_install = pi_managed_install(&paths.home_dir, std::env::var_os("PATH").as_deref());
    pi_run_gate(&resolution.workflow, &pi_install, sandbox.kind()).map_err(LoopError::err)?;

    // 4. Read-only git check BEFORE preflight so dirty repo runs zero CLIs
    let project_cfg = crate::loops::config::load_project_loops_config(&repo)
        .map_err(|e| LoopError::usage(format!("{e:#}")))?;
    check_project_size_quota(paths, &cfg.retention, &repo, project_cfg.as_ref())?;
    let routing_cfg: RoutingConfig = project_cfg
        .as_ref()
        .and_then(|p| p.routing.clone())
        .unwrap_or_else(|| cfg.routing.clone());
    routing_cfg
        .validate()
        .map_err(|e| LoopError::usage(format!("{e:#}")))?;
    let routing_notices = if routing_cfg.auto_demote {
        let store =
            OrchStore::open(&paths.orch_db_file()).map_err(|e| LoopError::err(format!("{e:#}")))?;
        let notices = apply_auto_demote(
            &mut resolution.workflow,
            &routing_cfg,
            &store,
            &repo.to_string_lossy(),
            unix_now_ms(),
        )
        .map_err(|e| LoopError::err(format!("{e:#}")))?;
        for notice in &notices {
            eprintln!("aviso de roteamento: {}", notice.message());
        }
        notices
    } else {
        Vec::new()
    };
    let dirty_check = if from_ref.is_some() && !strict {
        DirtyTreeCheck::FromHead
    } else {
        crate::loops::config::resolve_dirty_tree_check(
            &cfg,
            project_cfg.as_ref(),
            from_head,
            strict,
        )
    };
    let branch = format!("loop/{}-{run_id}", resolution.workflow.name);
    let repo_info = GitWorkspace::preflight_check_repo_from_ref(
        &repo,
        &branch,
        from_ref.as_deref(),
        &dirty_check,
    )
    .map_err(|e| LoopError::err(format!("{e:#}")))?;
    if !repo_info.ignored_dirty_paths.is_empty() {
        eprintln!(
            "{}",
            format_ignored_dirty_warning(&repo_info.ignored_dirty_paths)
        );
    }

    // 5. Three-level preflight: Level 1 (free CLI checks) -> Level 2 (evidence store) -> Level 3 (lean probes)
    let ThreeLevelPreflightOutput {
        preflight_records,
        frozen_identities,
        frozen_salt,
        cancel,
    } = run_three_level_preflight(
        paths,
        &cfg,
        sandbox.as_ref(),
        &resolution.workflow,
        1,
        None,
        &run_id,
        opencode_key.as_deref(),
        &extra_secrets,
        verbose,
    )?;

    // 6. Side effects: .loops/runs/.gitignore, run_dir, workspace clone, frozen.json, orch.db row
    let _ =
        ensure_dir_no_symlink(&repo, &[".loops"]).map_err(|e| LoopError::err(format!("{e:#}")))?;
    let runs_root = ensure_dir_no_symlink(&repo, &[".loops", "runs"])
        .map_err(|e| LoopError::err(format!("{e:#}")))?;
    let _ = write_if_absent_nofollow(&runs_root.join(".gitignore"), "*\n", 0o644)
        .map_err(|e| LoopError::err(format!("{e:#}")))?;
    let _ = init_usage_dir(&repo)?;

    if detach || caller.is_some() {
        // Without the daemon the caller would never be woken.
        ensure_daemon(paths).await?;
    }
    let mut created = CreatedRun {
        paths: vec![run_dir.clone(), paths.state_dir.join("loops").join(&run_id)],
        keep: false,
    };
    let project_caches = project_cfg
        .as_ref()
        .and_then(|p| p.caches.clone())
        .filter(|c| !c.paths.is_empty());
    let cache_paths = project_caches
        .as_ref()
        .map(|c| c.paths.clone())
        .unwrap_or_default();

    let ws = GitWorkspace::create_in(repo_info, &run_dir, &workspace_path)
        .map_err(|e| LoopError::err(format!("{e:#}")))?
        .with_cache_paths(cache_paths);
    let ws_meta = ws.to_frozen();
    let base_commit = ws.base_commit().to_string();
    if let Some(ref ticket) = bound_ticket {
        write_campaign_context(&run_dir, ticket).map_err(|e| LoopError::usage(format!("{e:#}")))?;
    }
    let project_id = project_id_for_git_dir(&ws_meta.main_git_dir).ok();
    let (frozen_build_cache, frozen_build_cache_project_id) =
        if cfg.build_cache.enabled && matches!(cfg.sandbox, SandboxConfig::Bwrap { .. }) {
            let pid = project_id
                .clone()
                .ok_or_else(|| LoopError::err("falha ao derivar project_id"))?;
            (Some(cfg.build_cache.clone()), Some(pid))
        } else {
            (None, None)
        };

    let warn_stall_secs = effective_warn_stall_secs(&resolution.workflow, cfg.warn_stall_secs);
    let frozen = FrozenRunConfig {
        run_id: run_id.clone(),
        workflow: resolution.workflow.clone(),
        roles: roles.clone(),
        input_prompt,
        sandbox_kind: sandbox.kind().to_string(),
        sandbox: cfg.sandbox.clone(),
        env_pass: cfg.env_pass.clone(),
        sandbox_exposures: exposures,
        branch: branch.clone(),
        base_commit: Some(base_commit),
        caller: caller.clone(),
        model_sources: resolution.model_sources(),
        preflight: preflight_records,
        evidence_identities: frozen_identities,
        evidence_salt: Some(hex_encode(&frozen_salt)),
        workspace: ws_meta,
        path: std::env::var("PATH").ok(),
        execution_mode,
        warn_before_timeout_secs: cfg.warn_before_timeout_secs,
        warn_stall_secs,
        expected_build_secs,
        start_cycle: None,
        start_stage: None,
        resumed_from: None,
        parent_branch: None,
        allowed_files,
        scope_ignore: crate::loops::config::resolve_scope_ignore(&cfg, project_cfg.as_ref()),
        domain_skills,
        build_cache: frozen_build_cache,
        build_cache_project_id: frozen_build_cache_project_id,
        project_caches,
        project_id,
        retention: cfg.retention.clone(),
        max_heavy: cfg.max_heavy,
        inherited_caches: false,
        routing_notices: routing_notices.clone(),
        sticky_stages: Vec::new(),
        force_start_stage: false,
        rejected_trees: Vec::new(),
        had_prior_retry: false,
        critic_sensitive_paths: project_cfg
            .as_ref()
            .and_then(|p| p.critic.as_ref())
            .map(|c| c.sensitive_paths.clone())
            .unwrap_or_default(),
    };
    let frozen_bytes = serde_json::to_vec_pretty(&frozen)
        .map_err(|e| LoopError::err(format!("falha ao serializar frozen.json: {e:#}")))?;
    write_private_atomic(&run_dir.join("frozen.json"), &frozen_bytes)
        .map_err(|e| LoopError::err(format!("{e:#}")))?;

    let now_ms = unix_now_ms();
    let record = LoopRunRecord {
        run_id: run_id.clone(),
        dir: run_dir.to_string_lossy().into_owned(),
        workflow: frozen.workflow.name.clone(),
        status: "RUNNING".to_string(),
        caller_terminal: caller.as_ref().map(|c| c.terminal.clone()),
        caller_created_ms: caller.as_ref().map(|c| c.created_ms),
        engine_pid: None,
        engine_start_ticks: None,
        orch_run_id: None,
        notify_state: if caller.is_some() {
            "pending".to_string()
        } else {
            "none".to_string()
        },
        created_at_ms: now_ms,
        updated_at_ms: now_ms,
    };
    let registered = store
        .register_loop_limited(&record, cfg.max_concurrent as usize, &is_active)
        .map_err(|e| LoopError::err(format!("{e:#}")))?;
    if !registered {
        return Err(LoopError::err(format!(
            "limite de concorrência atingido ({} loops em execução)",
            cfg.max_concurrent
        )));
    }
    created.keep = true;

    if let Some(ref t) = bound_ticket {
        let ws_path_str = frozen
            .workspace
            .workspace_path
            .to_string_lossy()
            .into_owned();
        let _ = store.link_ticket_loop(&t.id, &run_id, Some(&ws_path_str), now_ms);
        if let Some(ref src) = t.source_path {
            let src_path = Path::new(src);
            if src_path.is_file() {
                let _ = crate::tickets::markdown::update_ticket_frontmatter_file(
                    src_path,
                    Some(crate::tickets::TicketStatus::Running),
                    Some(&run_id),
                );
            }
        }
    }

    if detach {
        launch_detached_engine(caller.as_ref(), &repo, &run_id, &store, &extra_secrets).await?;
        println!("{run_id}");
        return Ok(EXIT_PASS);
    }

    eprintln!("RUN_ID: {run_id}");
    if caller.is_none() {
        eprintln!(
            "aviso: sem caller definido — este run não vai notificar ninguém ao terminar (use --caller <terminal>, TCHELVIS_CALLER ou --detach)"
        );
    }
    run_frozen_engine_with_cancel(&run_dir, paths, cancel, verbose).await
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ResumePoint {
    start_cycle: u32,
    start_stage: String,
    max_cycles: u32,
}

fn valid_stage_target(target: Option<&str>) -> Option<&str> {
    target
        .map(str::trim)
        .filter(|s| !s.is_empty() && *s != "done")
}

fn compute_resume_point(
    wf: &Workflow,
    parent_state: &RunState,
    from_stage: Option<&str>,
    extra_cycles: Option<u32>,
    max_cycles: Option<u32>,
) -> std::result::Result<ResumePoint, String> {
    if wf.stages.is_empty() {
        return Err("workflow não possui etapas".to_string());
    }
    let first_stage = wf.stages[0].id.as_str();
    let parent_cycle = parent_state.current_cycle.max(1);
    let last_exec = parent_state.executions.last();
    let cycle_exhausted = last_exec.is_some_and(|e| {
        matches!(e.outcome.as_str(), "RETRY" | "FAIL") && parent_cycle >= parent_state.max_cycles
    });

    let (start_stage, start_cycle) = if let Some(stage_id) = from_stage {
        if !wf.stages.iter().any(|s| s.id == stage_id) {
            return Err(format!(
                "etapa '{stage_id}' não existe no workflow '{}'",
                wf.name
            ));
        }
        let cycle = if cycle_exhausted {
            parent_cycle.saturating_add(1)
        } else {
            parent_cycle
        };
        (stage_id.to_string(), cycle)
    } else if let Some(exec) = last_exec {
        let stage_def = wf.stages.iter().find(|s| s.id == exec.stage_id);
        match exec.outcome.as_str() {
            "RETRY" => {
                let target = stage_def
                    .and_then(|s| valid_stage_target(s.on_retry.as_deref()))
                    .unwrap_or(first_stage);
                (target.to_string(), parent_cycle.saturating_add(1))
            }
            "FAIL" => {
                let target = stage_def
                    .and_then(|s| valid_stage_target(s.on_fail.as_deref()))
                    .unwrap_or(first_stage);
                (target.to_string(), parent_cycle.saturating_add(1))
            }
            "OK" | "PASS" => {
                let fallback_stage = if stage_def.is_some() {
                    exec.stage_id.as_str()
                } else {
                    first_stage
                };
                let target = stage_def
                    .and_then(|s| {
                        valid_stage_target(s.next.as_deref())
                            .or_else(|| valid_stage_target(s.on_pass.as_deref()))
                    })
                    .unwrap_or(fallback_stage);
                (target.to_string(), parent_cycle)
            }
            "SKIPPED" => {
                let fallback_stage = if stage_def.is_some() {
                    exec.stage_id.as_str()
                } else {
                    first_stage
                };
                let target = stage_def
                    .and_then(|s| {
                        valid_stage_target(s.on_pass.as_deref())
                            .or_else(|| valid_stage_target(s.next.as_deref()))
                    })
                    .unwrap_or(fallback_stage);
                (target.to_string(), parent_cycle)
            }
            "ESCALATE" => {
                let fallback_stage = if stage_def.is_some() {
                    exec.stage_id.as_str()
                } else {
                    first_stage
                };
                let target = stage_def
                    .and_then(|s| valid_stage_target(s.on_escalate.as_deref()))
                    .unwrap_or(fallback_stage);
                (target.to_string(), parent_cycle)
            }
            _ => {
                let target = if stage_def.is_some() {
                    exec.stage_id.as_str()
                } else {
                    first_stage
                };
                (target.to_string(), parent_cycle)
            }
        }
    } else {
        (first_stage.to_string(), 1)
    };

    let new_max_cycles = match (extra_cycles, max_cycles) {
        (Some(extra), None) => {
            if extra < 1 {
                return Err("extra-cycles deve ser >= 1".to_string());
            }
            let base = parent_state.max_cycles.max(start_cycle.saturating_sub(1));
            let target = base.saturating_add(extra);
            if target > 20 {
                return Err(format!("limite máximo de ciclos excedido ({target} > 20)"));
            }
            target
        }
        (None, Some(mc)) => {
            if !(1..=20).contains(&mc) {
                return Err("--max-cycles deve ficar entre 1 e 20".to_string());
            }
            if mc < start_cycle {
                return Err(format!(
                    "--max-cycles ({mc}) deve ser >= ciclo inicial ({start_cycle})"
                ));
            }
            mc
        }
        (None, None) => {
            if start_cycle > parent_state.max_cycles {
                if start_cycle > 20 {
                    return Err(format!(
                        "ciclo inicial ({start_cycle}) excede o limite máximo de 20"
                    ));
                }
                start_cycle
            } else {
                parent_state.max_cycles.max(start_cycle).min(20)
            }
        }
        (Some(_), Some(_)) => {
            return Err("--extra-cycles e --max-cycles são mutuamente exclusivos".to_string());
        }
    };

    Ok(ResumePoint {
        start_cycle,
        start_stage,
        max_cycles: new_max_cycles,
    })
}

/// Continuity carried from the parent run into a resumed child: conditional stages that already
/// emitted `RETRY` stay sticky, and the resumed start stage is forced when it was reached via
/// `ESCALATE`, low confidence, or a truncated diff-only review.
fn resume_continuity(
    wf: &Workflow,
    parent_state: &RunState,
    resume: &ResumePoint,
) -> (Vec<String>, bool) {
    let mut sticky = BTreeSet::new();
    for exec in &parent_state.executions {
        if exec.outcome == "RETRY"
            && wf
                .stages
                .iter()
                .any(|stage| stage.id == exec.stage_id && stage.when.is_some())
        {
            sticky.insert(exec.stage_id.clone());
        }
    }
    let force_start_stage = parent_state.executions.last().is_some_and(|last| {
        if last.outcome == "ESCALATE" {
            return true;
        }
        if last.confidence == Some(crate::loops::verdict::Confidence::Low) {
            return true;
        }
        let last_stage = wf.stages.iter().find(|s| s.id == last.stage_id);
        matches!(last.outcome.as_str(), "PASS" | "OK")
            && last_stage.is_some_and(|s| s.diff_only && s.verdict_gate)
            && last_stage.and_then(|s| {
                valid_stage_target(s.on_pass.as_deref())
                    .or_else(|| valid_stage_target(s.next.as_deref()))
            }) == Some(resume.start_stage.as_str())
    });
    (sticky.into_iter().collect(), force_start_stage)
}

fn render_resume_md(
    parent_state: &RunState,
    user_note: Option<&str>,
    carried_artifacts: &[String],
) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "# Retomada de Execução\n");
    let _ = writeln!(out, "- Execução anterior: {}", parent_state.run_id);
    let _ = writeln!(out, "- Status anterior: {}", parent_state.status.as_str());
    let _ = writeln!(
        out,
        "- Ciclos anteriores: {}/{}",
        parent_state.current_cycle, parent_state.max_cycles
    );
    if let Some(branch) = &parent_state.branch {
        let _ = writeln!(out, "- Branch anterior: {branch}");
    }
    if let Some(reason) = &parent_state.reason {
        let _ = writeln!(out, "- Motivo da parada: {reason}");
    }
    if let Some(last_exec) = parent_state.executions.last() {
        let _ = writeln!(
            out,
            "- Última etapa: {} ({})",
            last_exec.stage_id, last_exec.outcome
        );
        if let Some(stop) = &last_exec.stop {
            let _ = writeln!(out, "- Dica de parada: {}", stop.hint());
            if let Some(limit) = &stop.limit {
                let _ = writeln!(out, "- Limite atingido: {limit:?}");
            }
            if let Some(limit_secs) = stop.limit_secs {
                let _ = writeln!(out, "- Tempo limite (s): {limit_secs}");
            }
            let _ = writeln!(
                out,
                "- Silêncio até parada: {}ms (cli_alive={})",
                stop.silent_ms, stop.cli_alive
            );
        }
    }
    if let Some(note) = user_note {
        let _ = writeln!(out, "\n## Orientação Manual\n\n{note}");
    }
    if !carried_artifacts.is_empty() {
        let _ = writeln!(out, "\n## Artefatos Preservados\n");
        for art in carried_artifacts {
            let _ = writeln!(out, "- {art}");
        }
    }
    out
}

/// Moves the ticket link from a resumed parent run to its child, so the child's final result is
/// recorded against the ticket instead of leaving it stuck in `running`.
fn relink_resumed_ticket(
    store: &OrchStore,
    parent_run_id: &str,
    new_run_id: &str,
    ws_path: &str,
    now_ms: i64,
) {
    if let Ok(Some(ticket_id)) = store.ticket_id_for_loop_run(parent_run_id) {
        let _ = store.link_ticket_loop(&ticket_id, new_run_id, Some(ws_path), now_ms);
    }
}

fn paused_resume_candidates(store: &OrchStore) -> Result<Vec<LoopRunRecord>, LoopError> {
    let mut candidates = Vec::new();
    for rec in store
        .list_loops()
        .map_err(|e| LoopError::err(format!("{e:#}")))?
    {
        if rec.status != "PAUSED" || is_active(&rec) {
            continue;
        }
        if store
            .is_loop_resumed(&rec.run_id)
            .map_err(|e| LoopError::err(format!("{e:#}")))?
        {
            continue;
        }
        candidates.push(rec);
    }
    Ok(candidates)
}

/// Refuses a new dispatch as soon as an applicable latch exists, before any workspace, sandbox, or
/// model call is created. `providers` may be empty for the early global-only check.
fn ensure_no_infra_pause(store: &OrchStore, providers: &[Provider]) -> Result<(), LoopError> {
    let pauses = store
        .list_infra_pauses()
        .map_err(|e| LoopError::err(format!("{e:#}")))?;
    if let Some(pause) = infra::blocking_pause(&pauses, providers) {
        return Err(LoopError::err(infra::refusal_message(pause)));
    }
    Ok(())
}

/// Disk preflight for a dispatch wave. Without history it uses the conservative per-run estimate.
fn check_dispatch_disk_gate(
    paths: &CockpitPaths,
    cfg: &LoopsConfig,
    parallelism: u32,
) -> Result<(), LoopError> {
    let min_free = cfg.retention.min_free_disk_bytes.unwrap_or(0);
    infra::check_disk_preflight(
        &SystemDiskSpaceProbe,
        &paths.state_dir,
        min_free,
        None,
        parallelism,
    )
    .map_err(|e| LoopError::disk_low(e.to_string()))?;
    Ok(())
}

/// Clears the latches that the preflight actually covered, then returns the runs that were paused
/// at that moment. Re-listing keeps a concurrent pause from being silently resumed, and clearing
/// by scope leaves any latch opened after the preflight in place until it is checked too.
fn prepare_all_paused_resume(
    store: &OrchStore,
    latches: &[PauseLatch],
) -> Result<(usize, Vec<LoopRunRecord>), LoopError> {
    let candidates = paused_resume_candidates(store)?;
    let mut cleared = 0;
    for latch in latches {
        if store
            .clear_infra_pause(&latch.scope)
            .map_err(|e| LoopError::err(format!("{e:#}")))?
        {
            cleared += 1;
        }
    }
    Ok((cleared, candidates))
}

fn paused_workflows(candidates: &[LoopRunRecord]) -> Vec<crate::loops::workflow::Workflow> {
    candidates
        .iter()
        .filter_map(|rec| {
            let raw = fs::read_to_string(Path::new(&rec.dir).join("frozen.json")).ok()?;
            serde_json::from_str::<FrozenRunConfig>(&raw)
                .ok()
                .map(|frozen| frozen.workflow)
        })
        .collect()
}

/// Probe targets for provider-scoped latches, so a resume validates the credentials that caused the
/// pause even when no paused run still carries that workflow. Global latches are already covered by
/// the disk and sandbox checks.
fn latch_probe_targets(latches: &[PauseLatch]) -> Vec<ProbeTarget> {
    let mut targets: Vec<ProbeTarget> = Vec::new();
    for latch in latches {
        let Some(raw) = latch
            .provider
            .as_deref()
            .or_else(|| latch.scope.strip_prefix("provider:"))
        else {
            continue;
        };
        let Ok(provider) = raw.parse::<Provider>() else {
            continue;
        };
        if targets.iter().any(|t| t.choice.provider == provider) {
            continue;
        }
        targets.push(ProbeTarget {
            choice: ModelChoice {
                provider,
                model: None,
            },
            stage_ids: Vec::new(),
        });
    }
    targets
}

fn preflight_all_paused(
    paths: &CockpitPaths,
    cfg: &LoopsConfig,
    candidates: &[LoopRunRecord],
    latches: &[PauseLatch],
) -> Result<(), LoopError> {
    let parallelism = u32::try_from(candidates.len()).unwrap_or(u32::MAX).max(1);
    let samples = candidates.iter().filter_map(|rec| {
        let run_state_dir = paths.state_dir.join("loops").join(&rec.run_id);
        let stats = measure_path_disk_usage(&run_state_dir);
        (stats.disk_bytes > 0).then_some(stats.disk_bytes)
    });
    let average_disk = infra::average_disk_per_run_bytes(samples);
    let min_free = cfg.retention.min_free_disk_bytes.unwrap_or(0);
    infra::check_disk_preflight(
        &SystemDiskSpaceProbe,
        &paths.state_dir,
        min_free,
        average_disk,
        parallelism,
    )
    .map_err(|e| LoopError::disk_low(e.to_string()))?;

    ensure_sandbox_prereqs(cfg)?;
    let sandbox = build_sandbox(cfg, paths);
    let sandbox_probe_dir = TempDirGuard::create(
        paths
            .state_dir
            .join("loops")
            .join(format!(".sandbox-check-all-paused-{}", std::process::id())),
    )
    .map_err(|e| LoopError::err(format!("{e:#}")))?;
    sandbox.check(sandbox_probe_dir.path()).map_err(|e| {
        LoopError::err(format!(
            "verificação do sandbox '{}' falhou: {e:#}",
            sandbox.kind()
        ))
    })?;
    drop(sandbox_probe_dir);

    let workflows = paused_workflows(candidates);
    let mut targets: Vec<ProbeTarget> = Vec::new();
    for workflow in &workflows {
        let split = probe_targets_split(workflow);
        // Required and deferred targets block the resume; fallback-only targets are advisory,
        // matching `run_three_level_preflight`.
        targets.extend(split.required);
        targets.extend(split.deferred);
    }
    // Active provider latches must be checked even when no paused run still uses that provider;
    // otherwise `resume --all-paused` would clear them without validating the credentials.
    for target in latch_probe_targets(latches) {
        if !targets
            .iter()
            .any(|t| t.choice.provider == target.choice.provider)
        {
            targets.push(target);
        }
    }
    if targets.is_empty() {
        return Ok(());
    }

    let providers = distinct_providers(&targets);
    let pi_providers = pi_providers_of(&targets);
    let opencode_key = workflows.iter().find_map(opencode_key_for);
    let preflight_dir = TempDirGuard::create(
        paths
            .state_dir
            .join("loops")
            .join(format!(".preflight-all-paused-{}", std::process::id())),
    )
    .map_err(|e| LoopError::err(format!("{e:#}")))?;
    let cancel = install_cancel_signal_flag();
    let clock = SystemClock::new();
    let outcomes = run_free_checks_with_options(
        &providers,
        sandbox.as_ref(),
        preflight_dir.path(),
        &paths.home_dir,
        &cancel,
        &clock,
        opencode_key.as_deref(),
        &pi_providers,
    )
    .map_err(LoopError::cancelled)?;
    let checks = build_free_checks_for_targets(
        &targets,
        &outcomes,
        &paths.home_dir,
        sandbox.agy_state_dir(),
        opencode_key.as_deref(),
        sandbox.kind(),
    );
    let mut account_errs = Vec::new();
    for check in &checks {
        if let Err(reason) = &check.account_ok {
            if !account_errs.contains(reason) {
                account_errs.push(reason.clone());
            }
        }
    }
    if !account_errs.is_empty() {
        return Err(LoopError::err(account_errs.join("\n")));
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn cmd_resume_all_paused(
    paths: &CockpitPaths,
    use_overrides_raw: Vec<String>,
    interactive: bool,
    detach: bool,
    caller_flag: Option<String>,
    verbose: bool,
) -> Result<i32, LoopError> {
    let cfg = load_loops_config_required(paths).map_err(|e| LoopError::usage(format!("{e:#}")))?;
    let store =
        OrchStore::open(&paths.orch_db_file()).map_err(|e| LoopError::err(format!("{e:#}")))?;
    let candidates = paused_resume_candidates(&store)?;
    let latches = store
        .list_infra_pauses()
        .map_err(|e| LoopError::err(format!("{e:#}")))?;
    if candidates.is_empty() && latches.is_empty() {
        println!("Nenhuma execução PAUSED para retomar.");
        return Ok(EXIT_PASS);
    }

    // Active latches still block new dispatches, so the preflight must run and clear them even
    // when there is no paused run waiting to be retaken.
    preflight_all_paused(paths, &cfg, &candidates, &latches)?;
    let (cleared, candidates) = prepare_all_paused_resume(&store, &latches)?;
    if candidates.is_empty() {
        println!(
            "Pré-checagem verde; {cleared} pausa(s) de infraestrutura limpa(s); nenhuma execução PAUSED para retomar."
        );
        return Ok(EXIT_PASS);
    }
    println!(
        "Pré-checagem verde; {cleared} pausa(s) de infraestrutura limpa(s) e {} execução(ões) PAUSED para retomar.",
        candidates.len()
    );

    let mut exit = EXIT_PASS;
    let mut first_error: Option<LoopError> = None;
    for rec in candidates {
        let run_id = rec.run_id;
        match cmd_resume_one(
            paths,
            run_id.clone(),
            None,
            None,
            use_overrides_raw.clone(),
            None,
            None,
            None,
            interactive,
            detach,
            caller_flag.clone(),
            verbose,
        )
        .await
        {
            Ok(code) => exit = exit.max(code),
            Err(err) => {
                eprintln!("aviso: falha ao retomar '{run_id}': {}", err.message);
                if first_error.is_none() {
                    first_error = Some(err);
                }
            }
        }
    }
    if let Some(err) = first_error {
        return Err(err);
    }
    Ok(exit)
}

#[allow(clippy::too_many_arguments)]
async fn cmd_resume(
    paths: &CockpitPaths,
    parent_run_id: Option<String>,
    all_paused: bool,
    extra_cycles: Option<u32>,
    max_cycles: Option<u32>,
    use_overrides_raw: Vec<String>,
    note: Option<String>,
    note_file: Option<PathBuf>,
    from_stage: Option<String>,
    interactive: bool,
    detach: bool,
    caller_flag: Option<String>,
    verbose: bool,
) -> Result<i32, LoopError> {
    if all_paused {
        return cmd_resume_all_paused(
            paths,
            use_overrides_raw,
            interactive,
            detach,
            caller_flag,
            verbose,
        )
        .await;
    }
    let parent_run_id = parent_run_id.ok_or_else(|| {
        LoopError::usage("informe o RUN_ID ou use 'tchelvis loop resume --all-paused'")
    })?;
    cmd_resume_one(
        paths,
        parent_run_id,
        extra_cycles,
        max_cycles,
        use_overrides_raw,
        note,
        note_file,
        from_stage,
        interactive,
        detach,
        caller_flag,
        verbose,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn cmd_resume_one(
    paths: &CockpitPaths,
    parent_run_id: String,
    extra_cycles: Option<u32>,
    max_cycles: Option<u32>,
    use_overrides_raw: Vec<String>,
    note: Option<String>,
    note_file: Option<PathBuf>,
    from_stage: Option<String>,
    interactive: bool,
    detach: bool,
    caller_flag: Option<String>,
    verbose: bool,
) -> Result<i32, LoopError> {
    let parent_rec = registered_run(&parent_run_id, paths)?;
    if is_active(&parent_rec) {
        return Err(LoopError::err(format!(
            "execução '{parent_run_id}' ainda está ativa; aguarde ou use 'tchelvis loop stop'"
        )));
    }
    let parent_run_dir = PathBuf::from(&parent_rec.dir);
    if run_dir_missing(&parent_run_dir) {
        return Err(LoopError::err(removed_records_message(
            &parent_rec.run_id,
            &parent_rec.status,
        )));
    }

    let parent_state = load_state(&parent_run_dir).map_err(|e| {
        LoopError::err(format!(
            "falha ao ler state.json da execução '{parent_run_id}': {e:#}"
        ))
    })?;
    let parent_frozen_raw =
        read_regular_file_nofollow(&parent_run_dir.join("frozen.json"), MAX_FROZEN_BYTES).map_err(
            |e| {
                LoopError::err(format!(
                    "falha ao ler frozen.json da execução '{parent_run_id}': {e:#}"
                ))
            },
        )?;
    let parent_frozen: FrozenRunConfig = serde_json::from_str(&parent_frozen_raw).map_err(|e| {
        LoopError::err(format!(
            "frozen.json inválido na execução '{parent_run_id}': {e:#}"
        ))
    })?;
    let execution_mode = if interactive {
        ExecutionMode::Interactive
    } else {
        parent_frozen.execution_mode
    };

    if parent_state.status == RunStatus::Pass {
        return Err(LoopError::usage(format!(
            "execução '{parent_run_id}' já concluiu com PASS; use 'tchelvis loop run --from-ref <branch>' para iniciar uma nova tarefa a partir dela"
        )));
    }

    let use_overrides = parse_use_overrides(&use_overrides_raw)?;
    let cfg = load_loops_config_required(paths).map_err(|e| LoopError::usage(format!("{e:#}")))?;
    if let Some(warn) = build_cache_warning(&cfg) {
        eprintln!("{warn}");
    }
    if !cfg.auto_approve_in_sandbox {
        return Err(LoopError::usage(
            "auto_approve_in_sandbox = true é obrigatório em ~/.config/tchelvis/loops.toml (revise os limites do sandbox antes de ativar)",
        ));
    }
    let repo = find_git_repo_root().map_err(|e| LoopError::usage(format!("{e:#}")))?;

    let mut workflow = parent_frozen.workflow.clone();
    let mut model_sources = parent_frozen.model_sources.clone();
    for (stage_id, choice) in &use_overrides {
        let Some(stage) = workflow.stages.iter_mut().find(|s| s.id == *stage_id) else {
            return Err(LoopError::usage(format!(
                "etapa '{stage_id}' não existe no workflow '{}'",
                workflow.name
            )));
        };
        if stage.is_command() {
            return Err(LoopError::usage(format!(
                "etapa '{stage_id}' é do tipo command e não aceita --use"
            )));
        }
        stage.provider = Some(choice.provider);
        stage.model = choice.model.clone();
        model_sources.insert(stage_id.clone(), ModelSource::RunFlag);
    }

    if execution_mode.is_interactive() {
        ensure_interactive_support(&workflow).map_err(|e| LoopError::usage(format!("{e:#}")))?;
    }
    let resume_pt = compute_resume_point(
        &workflow,
        &parent_state,
        from_stage.as_deref(),
        extra_cycles,
        max_cycles,
    )
    .map_err(LoopError::usage)?;
    workflow.max_cycles = resume_pt.max_cycles;
    let (resume_sticky_stages, resume_force_start_stage) =
        resume_continuity(&workflow, &parent_state, &resume_pt);

    let user_note = match (note, note_file.as_ref()) {
        (Some(n), None) => {
            let trimmed = n.trim().to_string();
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed)
            }
        }
        (None, Some(path)) => {
            let raw = read_regular_file_nofollow(path, MAX_INPUT_FILE_BYTES)
                .map_err(|e| LoopError::usage(format!("{e:#}")))?;
            let trimmed = raw.trim().to_string();
            if trimmed.is_empty() {
                return Err(LoopError::usage(
                    "arquivo de orientação (--note-file) está vazio",
                ));
            }
            Some(trimmed)
        }
        (None, None) => None,
        (Some(_), Some(_)) => {
            return Err(LoopError::usage(
                "--note e --note-file são mutuamente exclusivos",
            ));
        }
    };

    let mut new_run_id = generate_run_id();
    while repo.join(".loops/runs").join(&new_run_id).exists()
        || paths.state_dir.join("loops").join(&new_run_id).exists()
    {
        new_run_id = generate_run_id();
    }
    let new_run_dir = repo.join(".loops/runs").join(&new_run_id);
    let new_workspace_path = paths
        .state_dir
        .join("loops")
        .join(&new_run_id)
        .join("workspace");
    let ev_path = evidence_store_path(paths);

    if let SandboxConfig::Bwrap {
        ref home_ro,
        ref home_overlay,
        ..
    } = cfg.sandbox
    {
        check_home_ro_does_not_reach(
            &paths.home_dir,
            home_ro,
            &[&new_run_dir, &new_workspace_path, &ev_path],
        )
        .map_err(|e| LoopError::usage(format!("{e:#}")))?;
        check_home_ro_does_not_reach(
            &paths.home_dir,
            home_overlay,
            &[&new_run_dir, &new_workspace_path, &ev_path],
        )
        .map_err(|e| LoopError::usage(format!("{e:#}")))?;
    }

    let caller = resolve_caller_info(paths, caller_flag.as_deref(), detach).await?;

    check_dispatch_disk_gate(paths, &cfg, 1)?;

    let store =
        OrchStore::open(&paths.orch_db_file()).map_err(|e| LoopError::err(format!("{e:#}")))?;
    let active_count = store
        .list_loops()
        .map_err(|e| LoopError::err(format!("{e:#}")))?
        .into_iter()
        .filter(is_active)
        .count();
    if active_count >= cfg.max_concurrent as usize {
        return Err(LoopError::err(format!(
            "limite de concorrência atingido ({active_count}/{} loops em execução)",
            cfg.max_concurrent
        )));
    }

    ensure_sandbox_prereqs(&cfg)?;
    let sandbox = build_sandbox(&cfg, paths);
    let sandbox_probe_dir = TempDirGuard::create(
        paths
            .state_dir
            .join("loops")
            .join(format!(".sandbox-check-{new_run_id}")),
    )
    .map_err(|e| LoopError::err(format!("{e:#}")))?;
    let exposures = sandbox.check(sandbox_probe_dir.path()).map_err(|e| {
        LoopError::err(format!(
            "verificação do sandbox '{}' falhou: {e:#}",
            sandbox.kind()
        ))
    })?;
    drop(sandbox_probe_dir);

    match agy_gate(
        workflow_uses_agy(&workflow),
        cfg.agy_warning,
        !detach && std::io::stdin().is_terminal(),
    ) {
        AgyGate::Proceed => {}
        AgyGate::Refuse => {
            return Err(LoopError::err(format!(
                "{AGY_NOTICE}\n\nSem terminal interativo para confirmar (--detach ou stdin não é TTY): \
                 execução recusada. Rode em primeiro plano ou defina agy_warning = false."
            )));
        }
        AgyGate::Ask => {
            eprintln!("{AGY_NOTICE}\n");
            eprint!("Continuar o loop usando agy? [y/N]: ");
            let _ = std::io::stderr().flush();
            let mut answer = String::new();
            if std::io::stdin().read_line(&mut answer).is_err() || !is_yes(&answer) {
                return Err(LoopError::err(
                    "execução cancelada: uso do agy não confirmado",
                ));
            }
        }
    }

    let opencode_key = opencode_key_for(&workflow);
    let extra_secrets = collect_extra_secrets(opencode_key.as_deref());
    let pi_install = pi_managed_install(&paths.home_dir, std::env::var_os("PATH").as_deref());
    pi_run_gate(&workflow, &pi_install, sandbox.kind()).map_err(LoopError::err)?;

    // Refuse an over-quota resume before any preflight probe, directory creation or daemon
    // spawn, mirroring `cmd_run`'s pre-dispatch quota check.
    let project_cfg =
        load_project_loops_config(&repo).map_err(|e| LoopError::usage(format!("{e:#}")))?;
    check_project_size_quota(paths, &cfg.retention, &repo, project_cfg.as_ref())?;

    let (base_ref, parent_branch) = if let Some(ref b) = parent_state.branch {
        let ref_name = format!("refs/heads/{b}");
        let exists = Command::new("git")
            .arg("-C")
            .arg(&repo)
            .args(["show-ref", "--verify", "--quiet", &ref_name])
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if exists {
            (Some(ref_name), Some(b.clone()))
        } else {
            (
                parent_state
                    .base_commit
                    .clone()
                    .or_else(|| parent_frozen.base_commit.clone()),
                None,
            )
        }
    } else {
        (
            parent_state
                .base_commit
                .clone()
                .or_else(|| parent_frozen.base_commit.clone()),
            None,
        )
    };

    let new_branch = format!("loop/{}-{new_run_id}", workflow.name);
    let repo_info = GitWorkspace::preflight_check_repo_from_ref(
        &repo,
        &new_branch,
        base_ref.as_deref(),
        &DirtyTreeCheck::FromHead,
    )
    .map_err(|e| LoopError::err(format!("{e:#}")))?;

    let ThreeLevelPreflightOutput {
        preflight_records,
        frozen_identities,
        frozen_salt,
        cancel,
    } = run_three_level_preflight(
        paths,
        &cfg,
        sandbox.as_ref(),
        &workflow,
        resume_pt.start_cycle,
        Some(resume_pt.start_stage.as_str()),
        &new_run_id,
        opencode_key.as_deref(),
        &extra_secrets,
        verbose,
    )?;

    let _ =
        ensure_dir_no_symlink(&repo, &[".loops"]).map_err(|e| LoopError::err(format!("{e:#}")))?;
    let runs_root = ensure_dir_no_symlink(&repo, &[".loops", "runs"])
        .map_err(|e| LoopError::err(format!("{e:#}")))?;
    let _ = write_if_absent_nofollow(&runs_root.join(".gitignore"), "*\n", 0o644)
        .map_err(|e| LoopError::err(format!("{e:#}")))?;
    let _ = init_usage_dir(&repo)?;

    if detach || caller.is_some() {
        ensure_daemon(paths).await?;
    }
    let mut created = CreatedRun {
        paths: vec![
            new_run_dir.clone(),
            paths.state_dir.join("loops").join(&new_run_id),
        ],
        keep: false,
    };
    let project_caches = project_cfg
        .as_ref()
        .and_then(|p| p.caches.clone())
        .or_else(|| parent_frozen.project_caches.clone())
        .filter(|c| !c.paths.is_empty());
    let cache_paths = project_caches
        .as_ref()
        .map(|c| c.paths.clone())
        .unwrap_or_default();

    let ws = GitWorkspace::create_in(repo_info, &new_run_dir, &new_workspace_path)
        .map_err(|e| LoopError::err(format!("{e:#}")))?
        .with_cache_paths(cache_paths.clone());
    let ws_meta = ws.to_frozen();
    let base_commit = ws.base_commit().to_string();

    let parent_state_dir = paths.state_dir.join("loops").join(&parent_run_id);
    let new_state_dir = paths.state_dir.join("loops").join(&new_run_id);
    let inherited_report = clone_caches_from_parent_run(
        &parent_frozen.workspace.workspace_path,
        &parent_state_dir,
        &new_workspace_path,
        &new_state_dir,
        &cache_paths,
    )
    .unwrap_or_else(|e| {
        eprintln!("aviso: falha ao herdar caches de {parent_run_id}: {e:#}");
        Default::default()
    });
    if verbose && inherited_report.any_inherited() {
        eprintln!(
            "Caches herdados de {parent_run_id} ({} arquivos, método: {}).",
            inherited_report.stats.files_cloned,
            inherited_report.stats.primary_method().as_str()
        );
    }

    let mut artifact_names = BTreeSet::new();
    for st in &workflow.stages {
        for r in &st.reads {
            if r != "input.md" && r != "current.diff" {
                artifact_names.insert(r.clone());
            }
        }
        if let Some(ref w) = st.writes {
            if w != "input.md" && w != "current.diff" {
                artifact_names.insert(w.clone());
            }
        }
    }
    let mut carried_artifacts = Vec::new();
    for name in artifact_names {
        if name.is_empty()
            || name.contains('/')
            || name.contains('\\')
            || name == "."
            || name == ".."
        {
            continue;
        }
        let src = parent_run_dir.join(&name);
        if src.symlink_metadata().is_ok() {
            let bytes = read_regular_bytes_nofollow(&src, MAX_ARTIFACT_BYTES).map_err(|e| {
                LoopError::err(format!(
                    "falha ao copiar artefato '{name}' de {parent_run_id}: {e:#}"
                ))
            })?;
            write_private_atomic(&new_run_dir.join(&name), &bytes)
                .map_err(|e| LoopError::err(format!("{e:#}")))?;
            carried_artifacts.push(name);
        }
    }

    let resume_md = render_resume_md(&parent_state, user_note.as_deref(), &carried_artifacts);
    write_private_atomic(&new_run_dir.join("resume.md"), resume_md.as_bytes())
        .map_err(|e| LoopError::err(format!("{e:#}")))?;

    // A resumed run keeps the shared context of its parent: stages receive it automatically.
    let parent_context = parent_run_dir.join(CAMPAIGN_CONTEXT_ARTIFACT);
    if parent_context.symlink_metadata().is_ok() {
        let bytes = read_regular_bytes_nofollow(&parent_context, MAX_CAMPAIGN_CONTEXT_BYTES)
            .map_err(|e| {
                LoopError::err(format!(
                    "falha ao copiar {CAMPAIGN_CONTEXT_ARTIFACT} de {parent_run_id}: {e:#}"
                ))
            })?;
        write_private_atomic(&new_run_dir.join(CAMPAIGN_CONTEXT_ARTIFACT), &bytes)
            .map_err(|e| LoopError::err(format!("{e:#}")))?;
    }

    let project_id = project_id_for_git_dir(&ws_meta.main_git_dir).ok();
    let (frozen_build_cache, frozen_build_cache_project_id) =
        if cfg.build_cache.enabled && matches!(cfg.sandbox, SandboxConfig::Bwrap { .. }) {
            let pid = project_id
                .clone()
                .ok_or_else(|| LoopError::err("falha ao derivar project_id"))?;
            (Some(cfg.build_cache.clone()), Some(pid))
        } else {
            (None, None)
        };

    let warn_stall_secs = effective_warn_stall_secs(&workflow, cfg.warn_stall_secs);
    let frozen = FrozenRunConfig {
        run_id: new_run_id.clone(),
        workflow,
        roles: parent_frozen.roles.clone(),
        input_prompt: parent_frozen.input_prompt.clone(),
        sandbox_kind: sandbox.kind().to_string(),
        sandbox: cfg.sandbox.clone(),
        env_pass: cfg.env_pass.clone(),
        sandbox_exposures: exposures,
        branch: new_branch,
        base_commit: Some(base_commit),
        caller: caller.clone(),
        model_sources,
        preflight: preflight_records,
        evidence_identities: frozen_identities,
        evidence_salt: Some(hex_encode(&frozen_salt)),
        workspace: ws_meta,
        path: std::env::var("PATH").ok(),
        execution_mode,
        warn_before_timeout_secs: cfg.warn_before_timeout_secs,
        warn_stall_secs,
        expected_build_secs: parent_frozen.expected_build_secs,
        start_cycle: Some(resume_pt.start_cycle),
        start_stage: Some(resume_pt.start_stage),
        resumed_from: Some(parent_run_id.clone()),
        parent_branch,
        allowed_files: parent_frozen.allowed_files.clone(),
        scope_ignore: parent_frozen.scope_ignore.clone(),
        domain_skills: parent_frozen.domain_skills.clone(),
        build_cache: frozen_build_cache,
        build_cache_project_id: frozen_build_cache_project_id,
        project_caches,
        project_id,
        retention: cfg.retention.clone(),
        max_heavy: cfg.max_heavy,
        inherited_caches: inherited_report.any_inherited(),
        routing_notices: parent_frozen.routing_notices.clone(),
        sticky_stages: resume_sticky_stages,
        force_start_stage: resume_force_start_stage,
        rejected_trees: parent_state.rejected_trees.clone(),
        had_prior_retry: !parent_state.rejected_trees.is_empty()
            || parent_state
                .executions
                .iter()
                .any(|e| e.outcome == "RETRY" || (e.provider.is_none() && e.outcome != "PASS")),
        critic_sensitive_paths: project_cfg
            .as_ref()
            .and_then(|p| p.critic.as_ref())
            .map(|c| c.sensitive_paths.clone())
            .filter(|paths| !paths.is_empty())
            .unwrap_or_else(|| parent_frozen.critic_sensitive_paths.clone()),
    };
    let frozen_bytes = serde_json::to_vec_pretty(&frozen)
        .map_err(|e| LoopError::err(format!("falha ao serializar frozen.json: {e:#}")))?;
    write_private_atomic(&new_run_dir.join("frozen.json"), &frozen_bytes)
        .map_err(|e| LoopError::err(format!("{e:#}")))?;

    let now_ms = unix_now_ms();
    let record = LoopRunRecord {
        run_id: new_run_id.clone(),
        dir: new_run_dir.to_string_lossy().into_owned(),
        workflow: frozen.workflow.name.clone(),
        status: "RUNNING".to_string(),
        caller_terminal: caller.as_ref().map(|c| c.terminal.clone()),
        caller_created_ms: caller.as_ref().map(|c| c.created_ms),
        engine_pid: None,
        engine_start_ticks: None,
        orch_run_id: None,
        notify_state: if caller.is_some() {
            "pending".to_string()
        } else {
            "none".to_string()
        },
        created_at_ms: now_ms,
        updated_at_ms: now_ms,
    };
    let registered = store
        .register_loop_limited(&record, cfg.max_concurrent as usize, &is_active)
        .map_err(|e| LoopError::err(format!("{e:#}")))?;
    if !registered {
        return Err(LoopError::err(format!(
            "limite de concorrência atingido ({} loops em execução)",
            cfg.max_concurrent
        )));
    }
    created.keep = true;
    store
        .set_loop_resumed_from(&new_run_id, &parent_run_id, now_ms)
        .map_err(|e| LoopError::err(format!("{e:#}")))?;

    // A resumed run replaces the parent for the linked ticket; otherwise the child finishes and
    // `record_ticket_final` can no longer find the ticket, leaving it stuck in `running`.
    let ws_path_str = frozen
        .workspace
        .workspace_path
        .to_string_lossy()
        .into_owned();
    relink_resumed_ticket(&store, &parent_run_id, &new_run_id, &ws_path_str, now_ms);

    if detach {
        launch_detached_engine(caller.as_ref(), &repo, &new_run_id, &store, &extra_secrets).await?;
        println!("{new_run_id}");
        return Ok(EXIT_PASS);
    }

    eprintln!("RUN_ID: {new_run_id}");
    if caller.is_none() {
        eprintln!(
            "aviso: sem caller definido — este run não vai notificar ninguém ao terminar (use --caller <terminal>, TCHELVIS_CALLER ou --detach)"
        );
    }
    run_frozen_engine_with_cancel(&new_run_dir, paths, cancel, verbose).await
}

fn loop_terminal_name(run_id: &str) -> Option<String> {
    let candidate = format!("loop-{run_id}");
    let valid = (1..=32).contains(&candidate.len())
        && candidate.bytes().enumerate().all(|(idx, b)| {
            let is_alnum = b.is_ascii_lowercase() || b.is_ascii_digit();
            if idx == 0 {
                is_alnum
            } else {
                is_alnum || matches!(b, b'-' | b'_' | b'.')
            }
        });
    valid.then_some(candidate)
}

/// Only registered runs: files under `.loops/runs` may come with a cloned repository.
fn find_run_dir(
    run_id: Option<&str>,
    paths: &CockpitPaths,
) -> Result<(String, PathBuf), LoopError> {
    if let Some(id) = run_id {
        let rec = registered_run(id, paths)?;
        return Ok((rec.run_id, PathBuf::from(rec.dir)));
    }
    let loops = OrchStore::open(&paths.orch_db_file())
        .and_then(|store| store.list_loops())
        .map_err(|e| LoopError::err(format!("{e:#}")))?;
    loops
        .iter()
        .rev()
        .find(|r| Path::new(&r.dir).is_dir())
        .or_else(|| loops.last())
        .map(|r| (r.run_id.clone(), PathBuf::from(&r.dir)))
        .ok_or_else(|| LoopError::err("nenhuma execução encontrada"))
}

/// Removes a directory tree even if subdirectories (such as overlayfs `work/work`) have mode `000`.
/// Never follows symlinks and ignores missing paths (`NotFound`).
fn remove_tree_forcing_perms(path: &Path) -> std::io::Result<()> {
    fn chmod_dirs_no_follow(dir: &Path) -> std::io::Result<()> {
        let meta = match fs::symlink_metadata(dir) {
            Ok(m) => m,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e),
        };
        if !meta.file_type().is_dir() {
            return Ok(());
        }
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            let child = entry.path();
            if entry.file_type()?.is_dir() {
                chmod_dirs_no_follow(&child)?;
            }
        }
        Ok(())
    }

    let meta = match fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    if meta.file_type().is_dir() {
        chmod_dirs_no_follow(path)?;
        match fs::remove_dir_all(path) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e),
        }
    } else {
        match fs::remove_file(path) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e),
        }
    }
}

/// Removes what a run created when it cannot start after all.
struct CreatedRun {
    paths: Vec<PathBuf>,
    keep: bool,
}

impl Drop for CreatedRun {
    fn drop(&mut self) {
        if !self.keep {
            for path in &self.paths {
                let _ = remove_tree_forcing_perms(&path.join("home-overlay"));
                let _ = remove_tree_forcing_perms(&path.join("target-overlay"));
                let _ = fs::remove_dir_all(path);
            }
        }
    }
}

fn campaign_id_from_env() -> Option<String> {
    ["TCHELVIS_CAMPAIGN_ID", "TCHELVIS_CAMPAIGN"]
        .iter()
        .find_map(|key| std::env::var(key).ok())
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

fn project_root_for_frozen(frozen: &FrozenRunConfig) -> Option<String> {
    frozen
        .workspace
        .main_git_dir
        .parent()
        .map(|p| p.to_string_lossy().into_owned())
        .filter(|p| !p.is_empty())
}

/// How many resumed runs precede `parent_run_id`. New runs start at 0; a child of a
/// fresh parent is depth 1. Best effort: missing history still counts the direct parent.
fn resume_chain_depth_for(paths: &CockpitPaths, parent_run_id: Option<&str>) -> u64 {
    let Some(parent) = parent_run_id else {
        return 0;
    };
    let Ok(store) = OrchStore::open(&paths.orch_db_file()) else {
        return 1;
    };
    let Ok(Some(rec)) = store.get_loop_run_history(parent) else {
        return 1;
    };
    if let Some(raw) = rec.rework_json.as_deref() {
        if let Ok(metrics) = serde_json::from_str::<ReworkMetrics>(raw) {
            return metrics.resume_chain_depth.saturating_add(1);
        }
    }
    store
        .get_loop(parent)
        .ok()
        .flatten()
        .and_then(|rec| load_state(Path::new(&rec.dir)).ok())
        .map(|state| state.rework.resume_chain_depth.saturating_add(1))
        .unwrap_or(1)
}

/// Persists the structured, secret-redacted summary of a finished run and all of its
/// stage executions in `orch.db`, so `loop result`/`loop stats` survive `loop clean`.
fn record_loop_durable_history(
    store: &OrchStore,
    st: &RunState,
    project_root: Option<&str>,
    execution_mode: Option<&str>,
    resumed_from: Option<&str>,
    extra_secrets: &[String],
) {
    let refs: Vec<&str> = extra_secrets.iter().map(String::as_str).collect();
    let clean_text = |raw: &str| sanitize_single_line(&redact_loop_text(raw, &refs), None);

    let ticket_id = store.ticket_id_for_loop_run(&st.run_id).ok().flatten();
    let duration_ms = st
        .finished_at_ms
        .map(|fin| fin.saturating_sub(st.started_at_ms).max(0) as u64)
        .unwrap_or_else(|| st.executions.iter().map(|e| e.duration_ms).sum());
    let history = LoopRunHistoryRecord {
        run_id: st.run_id.clone(),
        project_root: project_root.map(str::to_string),
        campaign_id: campaign_id_from_env(),
        ticket_id,
        workflow: clean_text(&st.workflow),
        status: st.status.as_str().to_string(),
        failure_kind: st.failure_kind.map(|k| k.as_str().to_string()),
        reason: st.reason.as_deref().map(clean_text),
        summary: Some(clean_text(&st.summary)).filter(|s| !s.is_empty()),
        branch: st.branch.as_deref().map(clean_text),
        commit_sha: st.base_commit.clone(),
        current_cycle: st.current_cycle,
        max_cycles: st.max_cycles,
        files: st.files.iter().map(|f| clean_text(f)).collect(),
        resumed_from: resumed_from
            .map(str::to_string)
            .or_else(|| st.resumed_from.clone()),
        execution_mode: execution_mode.map(str::to_string),
        started_at_ms: Some(st.started_at_ms),
        finished_at_ms: st.finished_at_ms,
        duration_ms,
        rework_json: serde_json::to_string(&st.rework).ok(),
        cleaned_at_ms: None,
    };
    let _ = store.record_loop_run_history(&history);

    let executions: Vec<LoopStageExecutionRecord> = st
        .executions
        .iter()
        .enumerate()
        .map(|(seq, exec)| LoopStageExecutionRecord {
            run_id: st.run_id.clone(),
            seq: seq as i64,
            cycle: exec.cycle,
            gate_retry: exec.gate_retry,
            stage_id: clean_text(&exec.stage_id),
            role: clean_text(&exec.role),
            provider: exec.provider.map(|p| p.as_str().to_string()),
            model: exec.model.as_deref().map(clean_text),
            outcome: clean_text(&exec.outcome),
            verdict: exec.verdict.map(|v| v.as_str().to_string()),
            stop_kind: stop_kind_for_execution(exec),
            failure_kind: crate::loops::routing::failure_kind_for_execution(exec, st.failure_kind)
                .map(|k| k.as_str().to_string()),
            fallback_from: exec.fallback_from.as_deref().map(clean_text),
            escalated_from_cycle: exec.escalated_from_cycle,
            turns: exec.usage.turns,
            input_tokens: exec.usage.input_tokens,
            output_tokens: exec.usage.output_tokens,
            cache_read_tokens: exec.usage.cache_read_tokens,
            cost_usd: exec.usage.cost_usd,
            duration_ms: exec.duration_ms,
            started_at_ms: exec.started_at_ms,
            finished_at_ms: exec.finished_at_ms,
        })
        .collect();
    let _ = store.replace_loop_stage_executions(&st.run_id, &executions);
}

async fn ensure_daemon(paths: &CockpitPaths) -> Result<(), LoopError> {
    #[cfg(debug_assertions)]
    if std::env::var_os("TCHELVIS_TEST_NO_DAEMON").is_some() {
        return Ok(());
    }
    crate::daemon::ensure_daemon_running(paths)
        .await
        .map_err(|e| {
            LoopError::err(format!(
                "o daemon que avisa o fim do loop não iniciou: {e:#}"
            ))
        })
}

/// Whether a registered loop is really running: a dead engine takes no slot and blocks no cleanup.
fn is_active(rec: &LoopRunRecord) -> bool {
    if FlockGuard::is_locked(&Path::new(&rec.dir).join("engine.lock")) {
        return true;
    }
    rec.status == "RUNNING"
        && match rec.engine_pid {
            Some(pid) => LinuxProcTable.is_alive(pid, rec.engine_start_ticks),
            None => unix_now_ms().saturating_sub(rec.created_at_ms) <= ENGINE_START_GRACE_MS,
        }
}

fn registered_run(run_id: &str, paths: &CockpitPaths) -> Result<LoopRunRecord, LoopError> {
    validate_run_id(run_id).map_err(LoopError::usage)?;
    OrchStore::open(&paths.orch_db_file())
        .and_then(|store| store.get_loop(run_id))
        .map_err(|e| LoopError::err(format!("{e:#}")))?
        .ok_or_else(|| LoopError::err(format!("execução '{run_id}' não encontrada")))
}

fn record_ticket_final(store: &OrchStore, st: &RunState) {
    let mapped_status = match st.status {
        RunStatus::Pass => crate::tickets::TicketStatus::NeedsDecision,
        RunStatus::Cancelled => crate::tickets::TicketStatus::Ready,
        // A paused run is infrastructure trouble, not a ticket failure: keep it retomável.
        RunStatus::Paused => crate::tickets::TicketStatus::Running,
        _ => crate::tickets::TicketStatus::Failed,
    };
    let last_stage = st.executions.last().map(|e| e.stage_id.as_str());
    if let Ok(Some(updated)) = store.record_ticket_loop_final(
        &st.run_id,
        st.current_cycle,
        last_stage,
        st.status.as_str(),
        mapped_status,
        unix_now_ms(),
    ) {
        // Only mirror the status the database actually kept: a terminal ticket is never
        // regressed on disk even if the loop finished with a non-terminal verdict.
        if mapped_status.is_macro_transition() && updated.status == mapped_status {
            if let Some(ref src) = updated.source_path {
                let src_path = Path::new(src);
                if src_path.is_file() {
                    let _ = crate::tickets::markdown::update_ticket_frontmatter_file(
                        src_path,
                        Some(mapped_status),
                        Some(&st.run_id),
                    );
                }
            }
        }
    }
}

/// The outcome of a configured project cache for the rework counters: `Some(true)` for a hit,
/// `Some(false)` for a miss and `None` when nothing is counted. An inherited cache was already
/// seeded by the parent, so this run skips `seed_workspace_caches` and must not count it again.
fn project_cache_outcome(configured: bool, inherited: bool, warm: bool) -> Option<bool> {
    (configured && !inherited).then_some(warm)
}

async fn run_frozen_engine_with_cancel(
    run_dir: &Path,
    paths: &CockpitPaths,
    cancel: Arc<AtomicBool>,
    verbose: bool,
) -> Result<i32, LoopError> {
    let lock_path = run_dir.join("engine.lock");
    let _lock =
        FlockGuard::try_lock_exclusive(&lock_path).map_err(|e| LoopError::err(format!("{e:#}")))?;

    let frozen_raw = read_regular_file_nofollow(&run_dir.join("frozen.json"), MAX_FROZEN_BYTES)
        .map_err(|e| LoopError::err(format!("falha ao ler frozen.json: {e:#}")))?;
    let frozen: FrozenRunConfig = serde_json::from_str(&frozen_raw)
        .map_err(|e| LoopError::err(format!("frozen.json inválido: {e:#}")))?;

    if let Some(path) = &frozen.path {
        std::env::set_var("PATH", path);
    }

    if let Ok(store) = OrchStore::open(&paths.orch_db_file()) {
        let (pid, ticks) = current_process_identity();
        let _ = store.update_loop_engine_identity(&frozen.run_id, pid, ticks, unix_now_ms());
    }

    let opencode_key = opencode_key_for(&frozen.workflow);
    let extra_secrets = collect_extra_secrets(opencode_key.as_deref());

    if verbose {
        eprintln!(
            "Iniciando loop {} ({}) em {}...",
            frozen.run_id, frozen.workflow.name, frozen.sandbox_kind
        );
    }

    let run_dir_owned = run_dir.to_path_buf();
    let usage_dir_owned = run_dir
        .parent()
        .and_then(|p| p.parent())
        .map(|loops_dir| loops_dir.join("loop-usage"));
    let cancel_for_thread = cancel.clone();
    let secrets_for_thread = extra_secrets.clone();
    let secrets_for_history = extra_secrets.clone();
    let history_project_root = project_root_for_frozen(&frozen);
    let history_execution_mode = frozen.execution_mode.as_str().to_string();
    let history_resumed_from = frozen.resumed_from.clone();
    let orch_db_path = paths.orch_db_file();
    let ev_path = evidence_store_path(paths);
    let sandbox_paths = paths.clone();
    let has_caller = frozen.caller.is_some();
    let final_state = tokio::task::spawn_blocking(move || -> RunState {
        let run_state_dir = sandbox_paths.state_dir.join("loops").join(&frozen.run_id);
        let overlay_root = run_state_dir.join("home-overlay");
        let target_overlay_root = run_state_dir.join("target-overlay");
        let workspace_path_for_post = frozen.workspace.workspace_path.clone();
        let project_id_resolved = frozen
            .project_id
            .clone()
            .or_else(|| frozen.build_cache_project_id.clone())
            .or_else(|| project_id_for_git_dir(&frozen.workspace.main_git_dir).ok());

        let mut active_cache_lease: Option<BuildCacheLease> = None;
        let mut active_cache_project_id: Option<String> = None;
        let mut detected_rustc: Option<String> = None;
        let active_build_cache_cfg = frozen
            .build_cache
            .clone()
            .filter(|bc| bc.enabled && matches!(frozen.sandbox, SandboxConfig::Bwrap { .. }));

        let build_cache_mount = if let Some(ref bc_cfg) = active_build_cache_cfg {
            if let Some(pid) = project_id_resolved.clone() {
                let probe_sb = sandbox_from_config(
                    &frozen.sandbox,
                    &frozen.env_pass,
                    &sandbox_paths,
                    None,
                );
                detected_rustc =
                    detect_rustc_version(probe_sb.as_ref(), &frozen.workspace.workspace_path);
                let lease = acquire_cache_lease(
                    &sandbox_paths.state_dir,
                    &pid,
                    detected_rustc.as_deref(),
                )
                .unwrap_or_else(|e| {
                    eprintln!("aviso: falha ao consultar cache de build: {e:#}");
                    BuildCacheLease::empty()
                });
                let mount = BuildCacheMount {
                    env_var: bc_cfg.env.clone(),
                    mount_point: PathBuf::from(BUILD_CACHE_MOUNT_POINT),
                    lower_dir: lease.lower_target.clone(),
                    overlay_root: Some(target_overlay_root.clone()),
                };
                active_cache_lease = Some(lease);
                active_cache_project_id = Some(pid);
                Some(mount)
            } else {
                None
            }
        } else {
            None
        };

        // Stack-agnostic project caches (`[caches]` in `.loops/config.toml`)
        let project_caches_cfg = frozen
            .project_caches
            .clone()
            .filter(|c| !c.paths.is_empty());
        let mut computed_cache_key: Option<String> = None;
        let mut project_cache_lease: Option<ProjectCacheLease> = None;
        if let (Some(ref pc_cfg), Some(ref pid)) = (&project_caches_cfg, &project_id_resolved) {
            if let Some(ref key_cmd) = pc_cfg.cache_key_cmd {
                let probe_sb = sandbox_from_config(
                    &frozen.sandbox,
                    &frozen.env_pass,
                    &sandbox_paths,
                    None,
                );
                match compute_cache_key(
                    probe_sb.as_ref(),
                    &frozen.workspace.workspace_path,
                    key_cmd,
                ) {
                    Ok(k) => computed_cache_key = Some(k),
                    Err(e) => eprintln!("aviso: falha ao calcular cache_key_cmd: {e:#}"),
                }
            }
            if !frozen.inherited_caches {
                let allow_overlay = matches!(frozen.sandbox, SandboxConfig::Bwrap { .. });
                let lease = seed_workspace_caches(
                    &sandbox_paths.state_dir,
                    pid,
                    &frozen.workspace.workspace_path,
                    &run_state_dir,
                    &pc_cfg.paths,
                    computed_cache_key.as_deref(),
                    allow_overlay,
                )
                .unwrap_or_else(|e| {
                    eprintln!("aviso: falha ao clonar caches do projeto: {e:#}");
                    ProjectCacheLease::empty(false)
                });
                if !lease.overlays.is_empty() {
                    let _ = save_run_cache_overlays(&run_state_dir, &lease.overlays);
                }
                if verbose {
                    if lease.invalidated {
                        eprintln!("Cache base invalidado por mudança em cache_key_cmd; executando build a frio.");
                    } else if lease.is_warm() {
                        eprintln!(
                            "Caches do projeto clonados ({}, método: {}).",
                            lease.seeded_paths.join(", "),
                            lease
                                .clone_method
                                .map(|m| m.as_str())
                                .unwrap_or("desconhecido")
                        );
                    }
                }
                project_cache_lease = Some(lease);
            }
        }
        let workspace_cache_overlays: Vec<WorkspaceCacheOverlay> = project_cache_lease
            .as_ref()
            .map(|l| l.overlays.clone())
            .unwrap_or_default();

        let caches_configured = active_build_cache_cfg.is_some() || project_caches_cfg.is_some();
        let has_warm_cache = frozen.inherited_caches
            || active_cache_lease
                .as_ref()
                .is_some_and(|l| l.lower_target.is_some())
            || project_cache_lease
                .as_ref()
                .is_some_and(|l| l.is_warm());
        let cold_cache = caches_configured && !has_warm_cache;

        let mut rework = ReworkMetrics {
            cold_builds: u64::from(cold_cache),
            resume_chain_depth: resume_chain_depth_for(
                &sandbox_paths,
                frozen.resumed_from.as_deref(),
            ),
            ..ReworkMetrics::default()
        };
        if active_build_cache_cfg.is_some() {
            if active_cache_lease
                .as_ref()
                .is_some_and(|lease| lease.lower_target.is_some())
            {
                rework.cache_hits = rework.cache_hits.saturating_add(1);
            } else {
                rework.cache_misses = rework.cache_misses.saturating_add(1);
            }
        }
        // Inherited caches are not cloned again, so `project_cache_lease` stays empty. Counting that
        // as a miss would penalize resume; the inheritance itself is counted as a hit below.
        if let Some(warm) = project_cache_outcome(
            project_caches_cfg.is_some(),
            frozen.inherited_caches,
            project_cache_lease
                .as_ref()
                .is_some_and(|lease| lease.is_warm()),
        ) {
            if warm {
                rework.cache_hits = rework.cache_hits.saturating_add(1);
            } else {
                rework.cache_misses = rework.cache_misses.saturating_add(1);
            }
        }
        if frozen.inherited_caches {
            rework.cache_hits = rework.cache_hits.saturating_add(1);
        }

        let sandbox: Box<dyn Sandbox + Sync> = sandbox_from_config_full(
            &frozen.sandbox,
            &frozen.env_pass,
            &sandbox_paths,
            Some(overlay_root.clone()),
            build_cache_mount,
            workspace_cache_overlays.clone(),
        );
        let env_pass_for_promote = frozen.env_pass.clone();
        let sandbox_cfg_for_post = frozen.sandbox.clone();
        let retention_cfg = frozen.retention.clone();
        let max_heavy = frozen.max_heavy.max(1);
        let clock = SystemClock::new();
        let runner = ProcessStageRunner::new(sandbox.as_ref(), &clock)
            .with_opencode_api_key(opencode_key)
            .with_extra_secrets(secrets_for_thread.clone())
            .with_execution_mode(frozen.execution_mode)
            .with_warn_before_timeout(Duration::from_secs(frozen.warn_before_timeout_secs));
        let ws = GitWorkspace::from_frozen(frozen.workspace);
        let resume_cfg = (
            frozen.resumed_from,
            frozen.start_cycle,
            frozen.start_stage,
            frozen.parent_branch,
        );
        let resume_continuity_cfg = (
            frozen.sticky_stages.clone(),
            frozen.force_start_stage,
        );
        let resume_guardrails_cfg = (
            frozen.rejected_trees.clone(),
            frozen.had_prior_retry,
        );
        let critic_sensitive_paths = frozen.critic_sensitive_paths.clone();
        let cfg = EngineConfig {
            run_id: frozen.run_id,
            workflow: frozen.workflow,
            roles: frozen.roles,
            run_dir: run_dir_owned,
            usage_dir: usage_dir_owned,
            input_prompt: frozen.input_prompt,
            sandbox_kind: frozen.sandbox_kind,
            sandbox_exposures: frozen.sandbox_exposures,
            branch: frozen.branch,
            base_commit: frozen.base_commit,
            caller: frozen.caller,
            cancel: cancel_for_thread,
            allowed_files: frozen.allowed_files,
            scope_ignore: frozen.scope_ignore,
            domain_skills: frozen.domain_skills,
            critic_sensitive_paths,
            warn_stall_secs: frozen.warn_stall_secs,
            routing_notices: frozen.routing_notices,
        };
        let recorder = StoreEvidenceRecorder {
            path: ev_path,
            salt: frozen.evidence_salt.as_deref().and_then(hex_decode_32),
            identities: frozen.evidence_identities,
        };
        let orch_db_for_gc = orch_db_path.clone();
        let orch_db_for_pause = orch_db_path.clone();
        let history_project_root_for_gc = history_project_root.clone();
        let mut engine = Engine::new(cfg, ws, runner, SystemClock::new())
            .with_model_sources(frozen.model_sources)
            .with_preflight(frozen.preflight)
            .with_expected_build_secs(frozen.expected_build_secs)
            .with_evidence_recorder(recorder)
            .with_extra_secrets(secrets_for_thread)
            .with_heavy_queue(
                Arc::new(FlockHeavyQueue::new(&sandbox_paths.state_dir, max_heavy)),
                cold_cache,
            )
            .with_rework_metrics(rework)
            .with_infra_pause_sink(StoreInfraPauseSink {
                db_path: orch_db_for_pause,
            })
            .with_on_final(move |st| {
                if let Ok(store) = OrchStore::open(&orch_db_path) {
                    let _ = store.record_loop_final(&st.run_id, st.status.as_str(), unix_now_ms());
                    record_ticket_final(&store, st);
                    record_loop_durable_history(
                        &store,
                        st,
                        history_project_root.as_deref(),
                        Some(&history_execution_mode),
                        history_resumed_from.as_deref(),
                        &secrets_for_history,
                    );
                }
            });
        if let Some(min_free) = retention_cfg.min_free_disk_bytes {
            engine = engine.with_disk_guard(
                min_free,
                sandbox_paths.state_dir.clone(),
                Arc::new(SystemDiskSpaceProbe),
            );
        }
        if let (Some(resumed_from), start_cycle, start_stage, parent_branch) = resume_cfg {
            engine = engine.with_resume(
                start_cycle.unwrap_or(1),
                start_stage,
                resumed_from,
                parent_branch,
            );
        }
        let (sticky_stages, force_start_stage) = resume_continuity_cfg;
        if !sticky_stages.is_empty() || force_start_stage {
            engine = engine.with_resume_continuity(sticky_stages, force_start_stage);
        }
        let (rejected_trees, had_prior_retry) = resume_guardrails_cfg;
        if !rejected_trees.is_empty() || had_prior_retry {
            engine = engine.with_resume_guardrails(rejected_trees, had_prior_retry);
        }
        let state = engine.run();

        // Drop the read leases before promotion so GC can immediately clean up previous generations.
        drop(active_cache_lease);
        drop(project_cache_lease);

        if state.status == RunStatus::Pass {
            if let (Some(bc_cfg), Some(project_id)) =
                (active_build_cache_cfg, active_cache_project_id)
            {
                if bc_cfg.promote == BuildCachePromote::OnPass {
                    let upper_target = target_overlay_root.join("upper");
                    if upper_target.is_dir() {
                        let cargo_home = resolve_cargo_home_override(&env_pass_for_promote);
                        let reg_dirs = cargo_registry_src_dirs(
                            &sandbox_paths.home_dir,
                            cargo_home.as_deref(),
                        );
                        match promote_from_overlay(
                            &sandbox_paths.state_dir,
                            &project_id,
                            &upper_target,
                            &reg_dirs,
                            &[PathBuf::from(BUILD_CACHE_MOUNT_POINT)],
                            detected_rustc.as_deref(),
                            bc_cfg.max_size_bytes(),
                            "on_pass",
                        ) {
                            Ok(report) if report.promoted && verbose => {
                                eprintln!(
                                    "Cache de build promovido ({} novas unidades, {} total, {}).",
                                    report.copied_units,
                                    report.total_units,
                                    format_bytes_human(report.total_bytes)
                                );
                            }
                            Ok(_) => {}
                            Err(err) => {
                                eprintln!("aviso: falha ao promover cache de build: {err:#}");
                            }
                        }
                    }
                }
            }

            // Promote stack-agnostic `[caches]` on PASS
            if let (Some(ref pc_cfg), Some(ref pid)) = (&project_caches_cfg, &project_id_resolved) {
                if pc_cfg.promote == BuildCachePromote::OnPass {
                    match promote_workspace_caches(
                        &sandbox_paths.state_dir,
                        pid,
                        &workspace_path_for_post,
                        &pc_cfg.paths,
                        &workspace_cache_overlays,
                        computed_cache_key.as_deref(),
                        "on_pass",
                    ) {
                        Ok(rep) if rep.promoted && verbose => {
                            eprintln!(
                                "Cache do projeto promovido ({}, {}, método: {}).",
                                rep.promoted_paths.join(", "),
                                format_bytes_human(rep.total_bytes),
                                rep.clone_method.as_str()
                            );
                        }
                        Ok(_) => {}
                        Err(err) => {
                            eprintln!("aviso: falha ao promover caches do projeto: {err:#}");
                        }
                    }
                }
            }

            // Promote verified downloads (`home_promote`) back to host on PASS
            if let SandboxConfig::Bwrap {
                ref home_overlay,
                ref home_promote,
                ..
            } = sandbox_cfg_for_post
            {
                if !home_promote.is_empty() {
                    match promote_home_downloads(
                        &sandbox_paths.home_dir,
                        &workspace_path_for_post,
                        home_overlay,
                        home_promote,
                        &overlay_root,
                    ) {
                        Ok(rep) if (rep.promoted_files > 0 || rep.rejected_invalid_checksum > 0) && verbose => {
                            eprintln!(
                                "Downloads promovidos para o host: {} arquivo(s) ({}), {} rejeitado(s) por checksum.",
                                rep.promoted_files,
                                format_bytes_human(rep.promoted_bytes),
                                rep.rejected_invalid_checksum
                            );
                        }
                        Ok(_) => {}
                        Err(err) => {
                            eprintln!("aviso: falha ao promover downloads (home_promote): {err:#}");
                        }
                    }
                }
            }
        }

        // Prune regenerable extracted dirs (e.g. `.cargo/registry/src`) in home-overlay
        if let SandboxConfig::Bwrap {
            ref home_overlay, ..
        } = sandbox_cfg_for_post
        {
            if !home_overlay.is_empty() {
                let _ = prune_regenerable_home_overlay_dirs(&overlay_root, home_overlay);
            }
        }

        // Apply automatic `[retention]` policy on finish (after promotion!)
        let cache_paths_for_ret: Vec<String> = project_caches_cfg
            .as_ref()
            .map(|c| c.paths.clone())
            .unwrap_or_default();
        if let Err(err) = apply_on_finish_retention(
            &run_state_dir,
            state.status,
            &retention_cfg,
            &cache_paths_for_ret,
        ) {
            eprintln!("aviso: falha na retenção pós-execução: {err:#}");
        }
        // The effective project quota may come from the project's `.loops/config.toml`, so
        // consult it before deciding whether the post-run GC has anything to enforce.
        let project_cfg_for_gc = history_project_root_for_gc
            .as_deref()
            .map(Path::new)
            .and_then(|root| load_project_loops_config(root).ok().flatten());
        let has_effective_project_quota =
            effective_max_project_size_bytes(&retention_cfg, project_cfg_for_gc.as_ref()).is_some();
        if retention_cfg.max_total_size_bytes.is_some()
            || retention_cfg.keep_last.is_some()
            || retention_cfg.max_age_secs.is_some()
            || has_effective_project_quota
        {
            if let Ok(store) = OrchStore::open(&orch_db_for_gc) {
                if let Ok(records) = store.list_loops() {
                    let cands =
                        build_gc_candidates(&records, &sandbox_paths.state_dir, &retention_cfg);
                    let _ = run_gc(&cands, &retention_cfg, unix_now_ms(), false);
                }
            }
        }
        state
    })
    .await
    .map_err(|e| LoopError::err(format!("falha interna no motor do loop: {e}")))?;

    if let Ok(store) = OrchStore::open(&paths.orch_db_file()) {
        let _ = store.record_loop_final(
            &final_state.run_id,
            final_state.status.as_str(),
            unix_now_ms(),
        );
        record_ticket_final(&store, &final_state);
    }
    if has_caller {
        crate::daemon::wake_or_ensure_daemon(paths).await;
    } else {
        let req = IpcRequest {
            op: IpcOp::OrchWake,
        };
        let _ = crate::daemon::query_socket_once::<Value>(&paths.socket_file(), &req).await;
    }

    println!("{}", format_result(&final_state));
    Ok(final_state.status.exit_code())
}

async fn cmd_engine(paths: &CockpitPaths, run_id: String) -> Result<i32, LoopError> {
    validate_run_id(&run_id).map_err(LoopError::usage)?;
    let rec = registered_run(&run_id, paths)?;
    if rec.status != "RUNNING" {
        return Err(LoopError::err(format!(
            "execução '{run_id}' já terminou ({})",
            rec.status
        )));
    }
    let run_dir = PathBuf::from(&rec.dir);
    if rec.engine_pid.is_some() && !FlockGuard::is_locked(&run_dir.join("engine.lock")) {
        return Err(LoopError::err(format!(
            "o motor da execução '{run_id}' já foi iniciado e não pode recomeçar"
        )));
    }
    let cancel = install_cancel_signal_flag();
    run_frozen_engine_with_cancel(&run_dir, paths, cancel, false).await
}

fn run_dir_missing(dir: &Path) -> bool {
    matches!(
        fs::symlink_metadata(dir),
        Err(ref err) if err.kind() == std::io::ErrorKind::NotFound
    )
}

fn removed_records_message(run_id: &str, status: &str) -> String {
    format!(
        "os registros da execução '{run_id}' foram removidos (loop clean); status registrado: {status}"
    )
}

/// Records the final if the watcher has not, then acknowledges the loop's end notice for
/// `terminal`. Returns true when the notice changed.
fn ack_read_notice(
    store: &OrchStore,
    run_id: &str,
    status: RunStatus,
    terminal: &str,
    now_ms: i64,
) -> anyhow::Result<bool> {
    let Some(rec) = store.get_loop(run_id)? else {
        return Ok(false);
    };
    if rec.caller_terminal.as_deref() != Some(terminal) {
        return Ok(false);
    }
    if status == RunStatus::Running {
        return Ok(store.ack_loop_warnings(run_id, Some(terminal), now_ms)? > 0);
    }
    if !status.is_final() {
        return Ok(false);
    }
    store.record_loop_final(run_id, status.as_str(), now_ms)?;
    store.ack_loop_notice(run_id, terminal, now_ms)
}

/// Acknowledges the end notice when the run's result is read from the caller terminal.
/// Never changes the command's output or exit code, and never creates the orch db.
fn ack_notice_on_read(paths: &CockpitPaths, state: &RunState) {
    let terminal = crate::runtime::select::resolve_caller_pane_env().unwrap_or_default();
    let terminal = terminal.trim();
    if terminal.is_empty() {
        return;
    }
    let db_path = paths.orch_db_file();
    if !db_path.exists() {
        return;
    }
    let result = (|| -> anyhow::Result<()> {
        let store = OrchStore::open(&db_path)?;
        ack_read_notice(&store, &state.run_id, state.status, terminal, unix_now_ms())?;
        Ok(())
    })();
    if let Err(e) = result {
        tracing::debug!(run_id = %state.run_id, error = %e, "loop notice ack on read failed");
    }
}

fn load_reconciled_state(paths: &CockpitPaths, run_dir: &Path) -> anyhow::Result<RunState> {
    let state = load_state(run_dir)?;
    if state.status.is_final() {
        return Ok(state);
    }
    let db_path = paths.orch_db_file();
    let store = db_path
        .exists()
        .then(|| OrchStore::open(&db_path).ok())
        .flatten();
    Ok(reconcile_run_state(
        run_dir,
        state,
        store.as_ref(),
        &LinuxProcTable,
        unix_now_ms(),
    ))
}

fn cmd_status(paths: &CockpitPaths, run_id: Option<&str>, json: bool) -> Result<(), LoopError> {
    let (resolved_id, run_dir) = find_run_dir(run_id, paths)?;
    match load_reconciled_state(paths, &run_dir) {
        Ok(state) => {
            if json {
                let out = serde_json::to_string_pretty(&state)
                    .map_err(|e| LoopError::err(format!("{e:#}")))?;
                println!("{out}");
            } else {
                println!(
                    "{}",
                    result_line_one(
                        &state.status,
                        &state.workflow,
                        state.current_cycle,
                        state.max_cycles,
                        &state.sandbox
                    )
                );
                println!("RUN_ID: {}", state.run_id);
                if let Some(branch) = &state.branch {
                    println!("BRANCH: {branch}");
                }
                if let Some(reason) = &state.reason {
                    println!("MOTIVO: {reason}");
                }
                println!("ETAPAS EXECUTADAS: {}", state.executions.len());
            }
            ack_notice_on_read(paths, &state);
            Ok(())
        }
        Err(_) => {
            let store = OrchStore::open(&paths.orch_db_file())
                .map_err(|e| LoopError::err(format!("{e:#}")))?;
            let Some(rec) = store
                .get_loop(&resolved_id)
                .map_err(|e| LoopError::err(format!("{e:#}")))?
            else {
                return Err(LoopError::err(format!(
                    "estado da execução '{resolved_id}' ainda indisponível"
                )));
            };
            let removed = run_dir_missing(&run_dir);
            if json {
                let mut val = serde_json::json!({
                    "run_id": rec.run_id,
                    "workflow": rec.workflow,
                    "status": rec.status,
                    "notify_state": rec.notify_state,
                    "dir": rec.dir,
                });
                if removed {
                    let msg = removed_records_message(&rec.run_id, &rec.status);
                    if let Some(obj) = val.as_object_mut() {
                        obj.insert("records_removed".to_string(), Value::Bool(true));
                        obj.insert("message".to_string(), Value::String(msg));
                    }
                }
                println!("{}", serde_json::to_string_pretty(&val).unwrap_or_default());
            } else {
                println!("STATUS: {} | LOOP: {}", rec.status, rec.workflow);
                println!("RUN_ID: {}", rec.run_id);
                if removed {
                    println!(
                        "AVISO: {}",
                        removed_records_message(&rec.run_id, &rec.status)
                    );
                }
            }
            Ok(())
        }
    }
}

fn failure_kind_from_db(raw: Option<&str>) -> Option<FailureKind> {
    raw.and_then(FailureKind::from_db_str)
}

fn result_from_history(history: &LoopRunHistoryRecord, missing_dir: bool) -> ResultReceipt {
    let fallback_summary = if missing_dir {
        "histórico preservado em orch.db; os artefatos em disco foram removidos".to_string()
    } else {
        "sem estado gravado; o motor não chegou a iniciar".to_string()
    };
    let summary = history
        .summary
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .map(str::to_string)
        .or_else(|| history.reason.clone().filter(|s| !s.trim().is_empty()))
        .unwrap_or(fallback_summary);
    ResultReceipt {
        status: sanitize_single_line(&history.status, None),
        failure_kind: failure_kind_from_db(history.failure_kind.as_deref()),
        workflow: sanitize_single_line(&history.workflow, None),
        run_id: sanitize_single_line(&history.run_id, None),
        current_cycle: history.current_cycle,
        max_cycles: history.max_cycles,
        sandbox: "bwrap".to_string(),
        branch: history
            .branch
            .as_deref()
            .map(|b| sanitize_single_line(b, None))
            .filter(|b| !b.is_empty()),
        report_path: None,
        resumed_from: history
            .resumed_from
            .as_deref()
            .map(|r| sanitize_single_line(r, None))
            .filter(|r| !r.is_empty()),
        gates: Vec::new(),
        files: history
            .files
            .iter()
            .map(|f| sanitize_single_line(f, None))
            .collect(),
        summary: sanitize_single_line(&summary, Some(crate::loops::verdict::MAX_SUMMARY_CHARS)),
    }
}

fn print_result_from_history(
    history: &LoopRunHistoryRecord,
    missing_dir: bool,
    json: bool,
    yaml: bool,
) {
    let receipt = result_from_history(history, missing_dir);
    if json || yaml {
        if json {
            println!("{}", format_result_json(&receipt));
        } else {
            println!("{}", format_result_yaml(&receipt));
        }
    } else {
        let branch = receipt.branch.as_deref().unwrap_or("(nenhuma)");
        let files = if receipt.files.is_empty() {
            "(nenhum)".to_string()
        } else {
            receipt.files.join(", ")
        };
        println!(
            "STATUS: {} | LOOP: {} | CICLOS: {}/{}\nRUN_ID: {}\nBRANCH: {}\nARQUIVOS: {}\nRESUMO: {}",
            receipt.status,
            receipt.workflow,
            receipt.current_cycle,
            receipt.max_cycles,
            receipt.run_id,
            branch,
            files,
            receipt.summary,
        );
    }
}

fn cmd_result(
    paths: &CockpitPaths,
    run_id: Option<&str>,
    json: bool,
    yaml: bool,
) -> Result<(), LoopError> {
    let (id, run_dir) = find_run_dir(run_id, paths)?;
    match load_reconciled_state(paths, &run_dir) {
        Ok(state) => {
            if json || yaml {
                let candidate_report = run_dir.join("report.md");
                let report_path = candidate_report
                    .is_file()
                    .then_some(candidate_report.as_path());
                let receipt = build_result_receipt(&state, report_path);
                if json {
                    println!("{}", format_result_json(&receipt));
                } else {
                    println!("{}", format_result_yaml(&receipt));
                }
            } else {
                println!("{}", format_result(&state));
            }
            ack_notice_on_read(paths, &state);
        }
        // The engine ended before writing anything, or disk files were cleaned:
        // the structured history in orch.db still tells the whole story.
        Err(_) => {
            let history = OrchStore::open(&paths.orch_db_file())
                .and_then(|store| store.get_loop_run_history(&id))
                .map_err(|e| LoopError::err(format!("{e:#}")))?;
            if let Some(history) = history {
                print_result_from_history(&history, run_dir_missing(&run_dir), json, yaml);
                return Ok(());
            }
            let rec = registered_run(&id, paths)?;
            let summary = if run_dir_missing(&run_dir) {
                removed_records_message(&rec.run_id, &rec.status)
            } else {
                "sem estado gravado; o motor não chegou a iniciar".to_string()
            };
            if json || yaml {
                let receipt = ResultReceipt {
                    status: sanitize_single_line(&rec.status, None),
                    failure_kind: None,
                    workflow: sanitize_single_line(&rec.workflow, None),
                    run_id: sanitize_single_line(&rec.run_id, None),
                    resumed_from: None,
                    current_cycle: 0,
                    max_cycles: 0,
                    sandbox: "bwrap".to_string(),
                    branch: None,
                    report_path: None,
                    gates: Vec::new(),
                    files: Vec::new(),
                    summary: sanitize_single_line(&summary, None),
                };
                if json {
                    println!("{}", format_result_json(&receipt));
                } else {
                    println!("{}", format_result_yaml(&receipt));
                }
            } else {
                println!(
                    "STATUS: {} | LOOP: {} | CICLOS: 0/0\nRUN_ID: {}\nBRANCH: (nenhuma)\nARQUIVOS: (nenhum)\nRESUMO: {}",
                    rec.status, rec.workflow, rec.run_id, summary
                );
            }
        }
    }
    Ok(())
}

struct StatsArgs {
    since: Option<String>,
    until: Option<String>,
    project: Option<String>,
    campaign: Option<String>,
    workflow: Option<String>,
    model: Option<String>,
    status: Option<String>,
    failure_kind: Option<String>,
    by: StatsGroupByArg,
    cost_benefit: bool,
    json: bool,
    csv: bool,
}

fn cmd_stats(paths: &CockpitPaths, args: StatsArgs) -> Result<(), LoopError> {
    // Stats read durable history from `orch.db`; a git repo is only needed to
    // best-effort import legacy `.loops/loop-usage/*.json` reports.
    cmd_stats_with_repo(paths, args, try_find_git_repo_root())
}

fn cmd_stats_with_repo(
    paths: &CockpitPaths,
    args: StatsArgs,
    repo: Option<PathBuf>,
) -> Result<(), LoopError> {
    let since_ms = match args.since.as_deref() {
        Some(raw) => Some(parse_since_ms(raw).map_err(|e| LoopError::usage(format!("{e:#}")))?),
        None => None,
    };
    let until_ms = match args.until.as_deref() {
        Some(raw) => Some(parse_until_ms(raw).map_err(|e| LoopError::usage(format!("{e:#}")))?),
        None => None,
    };
    let store =
        OrchStore::open(&paths.orch_db_file()).map_err(|e| LoopError::err(format!("{e:#}")))?;
    let usage_dir = repo.map(|root| root.join(".loops").join("loop-usage"));
    let (runs, skipped) = load_stats_runs(&store, usage_dir.as_deref())
        .map_err(|e| LoopError::err(format!("{e:#}")))?;
    let filter = StatsFilter {
        since_ms,
        until_ms,
        project: args.project.clone(),
        campaign: args.campaign.clone(),
        workflow: args.workflow.clone(),
        model: args.model.clone(),
        status: args.status.clone(),
        failure_kind: args.failure_kind.clone(),
    };
    if args.cost_benefit {
        let report = compute_cost_benefit(&runs, &filter, args.since.as_deref(), args.by.into());
        if args.json {
            let rendered = serde_json::to_string_pretty(&report).map_err(|e| {
                LoopError::err(format!("falha ao serializar custo-benefício em JSON: {e}"))
            })?;
            println!("{rendered}");
        } else if args.csv {
            print!("{}", render_cost_benefit_csv(&report));
        } else {
            print!("{}", render_cost_benefit_table(&report));
        }
        return Ok(());
    }
    let mut stats =
        compute_loop_stats_with_filter(&runs, &filter, args.since.as_deref(), args.by.into());
    stats.skipped_files = skipped;
    if args.json {
        let rendered = serde_json::to_string_pretty(&stats)
            .map_err(|e| LoopError::err(format!("falha ao serializar stats em JSON: {e}")))?;
        println!("{rendered}");
    } else if args.csv {
        print!("{}", render_loop_stats_csv(&stats));
    } else {
        print!("{}", render_loop_stats_table(&stats));
    }
    Ok(())
}

/// Values to hide when showing files of a run.
fn secrets_of_run(run_dir: &Path) -> Vec<String> {
    let key = read_regular_file_nofollow(&run_dir.join("frozen.json"), MAX_FROZEN_BYTES)
        .ok()
        .and_then(|raw| serde_json::from_str::<FrozenRunConfig>(&raw).ok())
        .and_then(|frozen| opencode_key_for(&frozen.workflow));
    collect_extra_secrets(key.as_deref())
}

fn cmd_inspect(paths: &CockpitPaths, run_id: Option<&str>, json: bool) -> Result<(), LoopError> {
    let (id, run_dir) = find_run_dir(run_id, paths)?;
    if run_dir_missing(&run_dir) {
        let rec = registered_run(&id, paths)?;
        return Err(LoopError::err(removed_records_message(
            &rec.run_id,
            &rec.status,
        )));
    }
    let state = load_state(&run_dir).map_err(|e| LoopError::err(format!("{e:#}")))?;
    let loop_rec = OrchStore::open(&paths.orch_db_file())
        .ok()
        .and_then(|s| s.get_loop(&id).ok().flatten());
    let is_running = loop_rec.as_ref().is_some_and(is_active);
    let caller_terminal = loop_rec
        .as_ref()
        .and_then(|rec| rec.caller_terminal.as_deref());
    let notify_state = loop_rec.as_ref().map(|rec| rec.notify_state.as_str());
    let extra = secrets_of_run(&run_dir);
    let extra_refs: Vec<&str> = extra.iter().map(|s| s.as_str()).collect();
    let inspect = build_run_inspect(
        &state,
        state.resumed_from.as_deref(),
        &run_dir,
        is_running,
        caller_terminal,
        notify_state,
        &extra_refs,
    );
    if json {
        let out =
            serde_json::to_string_pretty(&inspect).map_err(|e| LoopError::err(format!("{e:#}")))?;
        println!("{out}");
    } else {
        print!("{}", render_run_inspect_human(&inspect));
    }
    ack_notice_on_read(paths, &state);
    Ok(())
}

fn cmd_logs(
    paths: &CockpitPaths,
    run_id: Option<&str>,
    stage_filter: Option<&str>,
    json: bool,
) -> Result<(), LoopError> {
    let (id, run_dir) = find_run_dir(run_id, paths)?;
    if run_dir_missing(&run_dir) {
        let rec = registered_run(&id, paths)?;
        return Err(LoopError::err(removed_records_message(
            &rec.run_id,
            &rec.status,
        )));
    }
    if json {
        let state = load_state(&run_dir).ok();
        let fallback_status = OrchStore::open(&paths.orch_db_file())
            .ok()
            .and_then(|s| s.get_loop(&id).ok().flatten())
            .map(|rec| rec.status)
            .unwrap_or_else(|| "UNKNOWN".to_string());
        let extra = secrets_of_run(&run_dir);
        let extra_refs: Vec<&str> = extra.iter().map(|s| s.as_str()).collect();
        let out = build_logs_json(
            state.as_ref(),
            &fallback_status,
            &id,
            &run_dir,
            stage_filter,
            &extra_refs,
        );
        let serialized =
            serde_json::to_string_pretty(&out).map_err(|e| LoopError::err(format!("{e:#}")))?;
        println!("{serialized}");
        return Ok(());
    }
    let logs_dir = run_dir.join("logs");
    if !logs_dir.is_dir() {
        println!("Nenhum log encontrado em {}.", logs_dir.display());
        return Ok(());
    }
    let mut entries: Vec<String> = fs::read_dir(&logs_dir)
        .map_err(|e| LoopError::err(format!("{e:#}")))?
        .flatten()
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|n| n.ends_with(".log"))
        .collect();
    entries.sort();
    if let Some(filter) = stage_filter {
        entries.retain(|name| {
            name.strip_suffix(".log")
                .map(|stem| stem.split('-').skip(2).collect::<Vec<_>>().join("-"))
                .as_deref()
                == Some(filter)
                || name.contains(filter)
        });
    }
    if entries.is_empty() {
        println!("Nenhum log correspondente encontrado.");
        return Ok(());
    }
    let extra = secrets_of_run(&run_dir);
    for name in entries {
        println!("=== {} ===", for_terminal(&name, &extra));
        let raw = read_regular_bytes_nofollow(&logs_dir.join(&name), MAX_LOG_PRINT_BYTES)
            .map_err(|e| LoopError::err(format!("{e:#}")))?;
        println!("{}", for_terminal(&String::from_utf8_lossy(&raw), &extra));
    }
    Ok(())
}

fn cmd_watch(paths: &CockpitPaths, run_id: Option<&str>) -> Result<(), LoopError> {
    let (id, run_dir) = find_run_dir(run_id, paths)?;
    if run_dir_missing(&run_dir) {
        let rec = registered_run(&id, paths)?;
        return Err(LoopError::err(removed_records_message(
            &rec.run_id,
            &rec.status,
        )));
    }
    let extra = secrets_of_run(&run_dir);
    let extra_refs: Vec<&str> = extra.iter().map(String::as_str).collect();
    let run_dir_for_state = run_dir.clone();
    let run_dir_for_tools = run_dir.clone();
    let options = WatchOptions::default();

    watch_loop(
        &run_dir,
        &options,
        &extra_refs,
        move || {
            let state = load_reconciled_state(paths, &run_dir_for_state)
                .map_err(|e| anyhow::anyhow!("{e:#}"))?;
            ack_notice_on_read(paths, &state);
            Ok(state)
        },
        read_log_tail,
        move |state| {
            let config = load_watch_config(&run_dir_for_tools).ok().flatten();
            detect_running_tools(state, config.as_ref())
        },
        |rendered| {
            print!("{rendered}");
            let _ = std::io::Write::flush(&mut std::io::stdout());
        },
    )
    .map(|_| ())
    .map_err(|e| LoopError::err(format!("{e:#}")))
}

fn cmd_report(paths: &CockpitPaths, run_id: Option<&str>) -> Result<(), LoopError> {
    let (id, run_dir) = find_run_dir(run_id, paths)?;
    if run_dir_missing(&run_dir) {
        let rec = registered_run(&id, paths)?;
        return Err(LoopError::err(removed_records_message(
            &rec.run_id,
            &rec.status,
        )));
    }
    let extra = secrets_of_run(&run_dir);
    let extra_refs: Vec<&str> = extra.iter().map(|s| s.as_str()).collect();
    let report_path = run_dir.join("report.md");
    if report_path.exists() {
        let md = read_regular_file_nofollow(&report_path, MAX_LOG_PRINT_BYTES)
            .map_err(|e| LoopError::err(format!("{e:#}")))?;
        println!("{}", for_terminal(&md, &extra));
        if let Ok(state) = load_reconciled_state(paths, &run_dir) {
            ack_notice_on_read(paths, &state);
        }
        return Ok(());
    }
    let state =
        load_reconciled_state(paths, &run_dir).map_err(|e| LoopError::err(format!("{e:#}")))?;
    print!(
        "{}",
        render_report_with_secrets(&state, &run_dir, &extra_refs)
    );
    ack_notice_on_read(paths, &state);
    Ok(())
}

fn resolve_stop_run_id(paths: &CockpitPaths, run_id: Option<&str>) -> Result<String, LoopError> {
    if let Some(id) = run_id {
        return Ok(id.to_string());
    }
    let repo = find_git_repo_root().map_err(|e| LoopError::usage(format!("{e:#}")))?;
    let db_path = paths.orch_db_file();
    if !db_path.exists() {
        return Err(LoopError::err(
            "nenhum loop ativo no repositório atual (0 em execução)",
        ));
    }
    let store = OrchStore::open(&db_path).map_err(|e| LoopError::err(format!("{e:#}")))?;
    // Exact, as in `clean`: following a link in `.loops` would reach another repository's loops.
    let runs = repo.join(".loops/runs");
    let active: Vec<LoopRunRecord> = store
        .list_loops()
        .map_err(|e| LoopError::err(format!("{e:#}")))?
        .into_iter()
        .filter(|rec| Path::new(&rec.dir).parent() == Some(runs.as_path()) && is_active(rec))
        .collect();
    match active.len() {
        0 => Err(LoopError::err(
            "nenhum loop ativo no repositório atual (0 em execução)",
        )),
        1 => Ok(active[0].run_id.clone()),
        _ => {
            let ids = active
                .iter()
                .map(|r| format!("{} ({})", r.run_id, r.workflow))
                .collect::<Vec<_>>()
                .join(", ");
            Err(LoopError::err(format!(
                "múltiplos loops ativos no repositório atual: {ids}; especifique o RUN_ID em 'tchelvis loop stop <RUN_ID>'"
            )))
        }
    }
}

fn cmd_stop(paths: &CockpitPaths, run_id: Option<&str>) -> Result<(), LoopError> {
    let resolved_id = resolve_stop_run_id(paths, run_id)?;
    let run_id = resolved_id.as_str();
    let rec = registered_run(run_id, paths)?;
    if rec.status != "RUNNING" {
        println!("Loop '{run_id}' já finalizado ({}).", rec.status);
        return Ok(());
    }
    // Only the identity the engine registered: the pid in `state.json` could be anyone's.
    let (Some(pid), Some(ticks)) = (rec.engine_pid, rec.engine_start_ticks) else {
        return Err(LoopError::err(format!(
            "o motor do loop '{run_id}' ainda não iniciou"
        )));
    };
    if !LinuxProcTable.is_alive(pid, Some(ticks)) {
        return Err(LoopError::err(format!(
            "motor do loop '{run_id}' (PID {pid}) não está mais em execução"
        )));
    }
    let rc = unsafe { libc::kill(pid as libc::pid_t, libc::SIGINT) };
    if rc != 0 {
        let err = std::io::Error::last_os_error();
        return Err(LoopError::err(format!(
            "falha ao enviar SIGINT para PID {pid}: {err}"
        )));
    }
    println!("Sinal de cancelamento enviado ao loop '{run_id}' (PID {pid}).");
    Ok(())
}

/// The run's own directory, if it is exactly `<repo>/.loops/runs/<id>` with no link on the way.
fn removable_run_dir(rec: &LoopRunRecord) -> Option<PathBuf> {
    let dir = PathBuf::from(&rec.dir);
    let repo = dir.parent()?.parent()?.parent()?;
    let expected = fs::canonicalize(repo)
        .ok()?
        .join(".loops/runs")
        .join(&rec.run_id);
    (validate_run_id(&rec.run_id).is_ok() && fs::canonicalize(&dir).ok()? == expected)
        .then_some(expected)
}

/// The directory of the run's workspace, if it is a real directory.
fn removable_workspace(run_id: &str, paths: &CockpitPaths) -> Option<PathBuf> {
    let dir = paths.state_dir.join("loops").join(run_id);
    fs::symlink_metadata(&dir)
        .is_ok_and(|meta| meta.is_dir())
        .then_some(dir)
}

/// Whether a registered run is stuck before the engine ever started
/// (no `engine.lock`, no `engine_pid`, and no `state.json`).
fn is_stuck_without_state(rec: &LoopRunRecord) -> bool {
    let dir = Path::new(&rec.dir);
    rec.status == "RUNNING"
        && rec.engine_pid.is_none()
        && !FlockGuard::is_locked(&dir.join("engine.lock"))
        && !dir.join("state.json").is_file()
}

/// Removes the run's legacy usage exports on `--purge`. Otherwise `loop stats`
/// would re-import them as a "legacy report absent from the DB" and the purged
/// run would reappear.
fn purge_usage_exports(rec: &LoopRunRecord) {
    let Some(repo) = Path::new(&rec.dir)
        .parent()
        .and_then(|p| p.parent())
        .and_then(|p| p.parent())
    else {
        return;
    };
    let usage_dir = repo.join(".loops/loop-usage");
    for ext in ["json", "md"] {
        let path = usage_dir.join(format!("{}.{ext}", rec.run_id));
        if fs::symlink_metadata(&path).is_ok_and(|m| m.file_type().is_file()) {
            let _ = fs::remove_file(&path);
        }
    }
}

fn cmd_clean(
    paths: &CockpitPaths,
    run_id: Option<&str>,
    yes: bool,
    purge: bool,
) -> Result<(), LoopError> {
    let records = match run_id {
        Some(id) => {
            let rec = registered_run(id, paths)?;
            if is_active(&rec) && !is_stuck_without_state(&rec) {
                return Err(LoopError::err(format!(
                    "execução '{id}' está ativa e não pode ser removida (use 'tchelvis loop stop {id}' antes)"
                )));
            }
            vec![rec]
        }
        None => {
            let repo = find_git_repo_root().map_err(|e| LoopError::usage(format!("{e:#}")))?;
            let runs = repo.join(".loops/runs");
            OrchStore::open(&paths.orch_db_file())
                .and_then(|store| store.list_loops())
                .map_err(|e| LoopError::err(format!("{e:#}")))?
                .into_iter()
                .filter(|rec| Path::new(&rec.dir).parent() == Some(runs.as_path()))
                .filter(|rec| !is_active(rec) || is_stuck_without_state(rec))
                .collect()
        }
    };
    if records.is_empty() {
        println!("Nenhuma execução finalizada para limpar.");
        return Ok(());
    }
    let targets: Vec<(String, bool, Option<PathBuf>, Option<PathBuf>)> = records
        .iter()
        .map(|rec| {
            (
                rec.run_id.clone(),
                rec.status == "RUNNING",
                removable_run_dir(rec),
                removable_workspace(&rec.run_id, paths),
            )
        })
        .filter(|(_, _, run, ws)| run.is_some() || ws.is_some())
        .collect();

    if targets.is_empty() && !purge {
        println!("Nenhuma execução finalizada para limpar.");
        return Ok(());
    }

    if !targets.is_empty() {
        println!("Diretórios que serão removidos (branches git serão mantidas):");
        for (id, _, run_dir, ws_parent) in &targets {
            println!("  [{id}]");
            for dir in [run_dir, ws_parent].into_iter().flatten() {
                println!("    - {}", dir.display());
            }
        }
    }
    if purge {
        println!("Registros que serão removidos de orch.db:");
        for rec in &records {
            println!("  - {}", rec.run_id);
        }
    }

    if !yes {
        if !std::io::stdin().is_terminal() {
            return Err(LoopError::err(
                "recusando limpeza sem --yes fora de terminal interativo",
            ));
        }
        eprint!("Confirmar remoção? [y/N]: ");
        let _ = std::io::stderr().flush();
        let mut answer = String::new();
        if std::io::stdin().read_line(&mut answer).is_err()
            || !matches!(
                answer.trim().to_ascii_lowercase().as_str(),
                "y" | "yes" | "s" | "sim"
            )
        {
            println!("Limpeza cancelada.");
            return Ok(());
        }
    }

    let cleaned_running_ids: Vec<String> = targets
        .iter()
        .filter(|(_, was_running, _, _)| *was_running)
        .map(|(id, _, _, _)| id.clone())
        .collect();

    for dir in targets
        .into_iter()
        .flat_map(|(_, _, run, ws)| [run, ws])
        .flatten()
    {
        for overlay_name in ["home-overlay", "target-overlay", CACHE_OVERLAYS_DIR_NAME] {
            let overlay = dir.join(overlay_name);
            remove_tree_forcing_perms(&overlay).map_err(|e| {
                LoopError::err(format!("falha ao remover {}: {e:#}", overlay.display()))
            })?;
        }
        fs::remove_dir_all(&dir)
            .map_err(|e| LoopError::err(format!("falha ao remover {}: {e:#}", dir.display())))?;
    }

    if let Ok(store) = OrchStore::open(&paths.orch_db_file()) {
        let now_ms = unix_now_ms();
        for id in cleaned_running_ids {
            let _ = store.mark_loop_launch_failed(&id, now_ms);
        }
        for rec in &records {
            if purge {
                purge_usage_exports(rec);
                if let Err(err) = store.purge_loop_run(&rec.run_id) {
                    eprintln!(
                        "aviso: falha ao remover registros da execução '{}': {err:#}",
                        rec.run_id
                    );
                }
            } else {
                let _ = store.mark_loop_cleaned(&rec.run_id, now_ms);
            }
        }
    }
    println!("Limpeza concluída.");
    Ok(())
}

fn resolve_cargo_home_override(env_pass: &[String]) -> Option<PathBuf> {
    if !env_pass.iter().any(|k| k == "CARGO_HOME") {
        return None;
    }
    std::env::var_os("CARGO_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

fn build_gc_candidates(
    records: &[LoopRunRecord],
    state_dir: &Path,
    retention: &RetentionConfig,
) -> Vec<GcRunCandidate> {
    records
        .iter()
        .map(|rec| {
            let run_state_dir = state_dir.join("loops").join(&rec.run_id);
            let cache_paths = Path::new(&rec.dir)
                .join("frozen.json")
                .is_file()
                .then(|| {
                    fs::read_to_string(Path::new(&rec.dir).join("frozen.json"))
                        .ok()
                        .and_then(|raw| serde_json::from_str::<FrozenRunConfig>(&raw).ok())
                        .and_then(|f| f.project_caches)
                        .map(|c| c.paths)
                })
                .flatten()
                .unwrap_or_default();
            let project_root = project_root_from_run_dir(&rec.dir);
            let project_cfg = project_root
                .as_deref()
                .and_then(|root| load_project_loops_config(root).ok().flatten());
            let max_project_size_bytes =
                effective_max_project_size_bytes(retention, project_cfg.as_ref());
            GcRunCandidate {
                run_id: rec.run_id.clone(),
                status: rec.status.clone(),
                is_active: is_active(rec),
                created_at_ms: rec.created_at_ms,
                run_state_dir,
                cache_paths,
                project_root: project_root.map(|p| p.to_string_lossy().into_owned()),
                max_project_size_bytes,
            }
        })
        .collect()
}

fn project_usage_bytes(candidates: &[GcRunCandidate], project_root: &str) -> u64 {
    candidates
        .iter()
        .filter(|c| c.project_root.as_deref() == Some(project_root))
        .map(|c| measure_path_disk_usage(&c.run_state_dir).disk_bytes)
        .fold(0u64, u64::saturating_add)
}

/// Refuses a dispatch before any workspace exists when this project is already over its quota.
fn check_project_size_quota(
    paths: &CockpitPaths,
    retention: &RetentionConfig,
    repo: &Path,
    project_cfg: Option<&crate::loops::config::ProjectLoopsConfig>,
) -> Result<(), LoopError> {
    // Cheap statvfs warning (microseconds) + optional loops-dir size warning when configured.
    let free = free_disk_bytes(&paths.state_dir).ok();
    let loops_dir_bytes =
        if retention.warn_total_size_bytes.is_some() || retention.max_total_size_bytes.is_some() {
            measure_path_disk_usage(&paths.state_dir.join("loops")).disk_bytes
        } else {
            0
        };
    for msg in check_loops_dir_warnings(loops_dir_bytes, free, retention) {
        eprintln!("{msg}");
    }

    let Some(limit) = effective_max_project_size_bytes(retention, project_cfg) else {
        return Ok(());
    };
    let store =
        OrchStore::open(&paths.orch_db_file()).map_err(|e| LoopError::err(format!("{e:#}")))?;
    let records = store
        .list_loops()
        .map_err(|e| LoopError::err(format!("{e:#}")))?;
    let candidates = build_gc_candidates(&records, &paths.state_dir, retention);
    let project_root = repo.to_string_lossy();
    let used = project_usage_bytes(&candidates, &project_root);
    if used > limit {
        return Err(LoopError::err(format!(
            "cota de disco do projeto excedida (max_project_size): {} usados de {} em {}; \
             rode 'tchelvis loop gc' para liberar espaço antes de despachar outra execução",
            format_bytes_human(used),
            format_bytes_human(limit),
            repo.display()
        )));
    }
    if used.saturating_mul(10) >= limit.saturating_mul(9) {
        let percent = format!("{:.0}%", (used as f64 / limit as f64) * 100.0);
        eprintln!(
            "aviso: projeto em {} da cota de disco ({} de {}); considere rodar 'tchelvis loop gc'",
            percent,
            format_bytes_human(used),
            format_bytes_human(limit)
        );
    }
    Ok(())
}

fn cmd_warm(paths: &CockpitPaths, git_ref: Option<&str>) -> Result<(), LoopError> {
    let cfg = load_loops_config_required(paths).map_err(|e| LoopError::usage(format!("{e:#}")))?;
    if let Some(min_free) = cfg.retention.min_free_disk_bytes {
        check_min_free_disk(&SystemDiskSpaceProbe, &paths.state_dir, min_free)
            .map_err(|e| LoopError::disk_low(e.to_string()))?;
    }
    ensure_sandbox_prereqs(&cfg)?;

    let repo = find_git_repo_root().map_err(|e| LoopError::usage(format!("{e:#}")))?;
    let project_cfg =
        load_project_loops_config(&repo).map_err(|e| LoopError::usage(format!("{e:#}")))?;

    // Prefer stack-agnostic `[caches]` when declared with paths + warm_cmds.
    if let Some(pc) = project_cfg
        .as_ref()
        .and_then(|p| p.caches.as_ref())
        .filter(|c| !c.paths.is_empty() && !c.warm_cmds.is_empty())
    {
        return cmd_warm_project_caches(paths, &cfg, &repo, pc, git_ref);
    }

    if !matches!(cfg.sandbox, SandboxConfig::Bwrap { .. }) {
        return Err(LoopError::usage(format!(
            "aquecimento de cache de build exige sandbox 'bwrap' ou seção [caches] em .loops/config.toml (atual: '{}')",
            cfg.sandbox.kind_str()
        )));
    }
    if !cfg.build_cache.enabled {
        return Err(LoopError::usage(
            "cache de build está desativado; configure [caches] em .loops/config.toml ou habilite [sandbox.build_cache] enabled = true em ~/.config/tchelvis/loops.toml",
        ));
    }

    let warm_cmds = project_cfg
        .and_then(|p| p.build_cache)
        .map(|bc| bc.warm_cmds)
        .unwrap_or_default();
    if warm_cmds.is_empty() {
        return Err(LoopError::usage(
            "nenhum comando configurado em [caches].warm_cmds ou [build_cache].warm_cmds no arquivo .loops/config.toml",
        ));
    }

    let warm_id = generate_run_id();
    let temp_branch = format!("warm/{warm_id}");
    let repo_info = GitWorkspace::preflight_check_repo_from_ref(
        &repo,
        &temp_branch,
        git_ref,
        &DirtyTreeCheck::FromHead,
    )
    .map_err(|e| LoopError::err(format!("{e:#}")))?;
    let project_id = project_id_for_git_dir(&repo_info.main_git_dir)
        .map_err(|e| LoopError::err(format!("{e:#}")))?;

    let warm_root = TempDirGuard::create(
        paths
            .state_dir
            .join("build-cache")
            .join(&project_id)
            .join(format!(".warm-{warm_id}")),
    )
    .map_err(|e| LoopError::err(format!("{e:#}")))?;
    let warm_run_dir = warm_root.path().join("meta");
    let warm_ws_dir = warm_root.path().join("workspace");
    let home_overlay_root = warm_root.path().join("home-overlay");
    let target_overlay_root = warm_root.path().join("target-overlay");

    let ev_path = evidence_store_path(paths);
    if let SandboxConfig::Bwrap {
        ref home_ro,
        ref home_overlay,
        ..
    } = cfg.sandbox
    {
        check_home_ro_does_not_reach(
            &paths.home_dir,
            home_ro,
            &[&warm_run_dir, &warm_ws_dir, &ev_path],
        )
        .map_err(|e| LoopError::usage(format!("{e:#}")))?;
        check_home_ro_does_not_reach(
            &paths.home_dir,
            home_overlay,
            &[&warm_run_dir, &warm_ws_dir, &ev_path],
        )
        .map_err(|e| LoopError::usage(format!("{e:#}")))?;
    }

    let ws = GitWorkspace::create_in(repo_info, &warm_run_dir, &warm_ws_dir)
        .map_err(|e| LoopError::err(format!("{e:#}")))?;

    let probe_sb = sandbox_from_config(&cfg.sandbox, &cfg.env_pass, paths, None);
    let rustc_version = detect_rustc_version(probe_sb.as_ref(), ws.path());
    let lease = acquire_cache_lease(&paths.state_dir, &project_id, rustc_version.as_deref())
        .map_err(|e| LoopError::err(format!("{e:#}")))?;

    let sandbox = sandbox_from_config_with_build_cache(
        &cfg.sandbox,
        &cfg.env_pass,
        paths,
        Some(home_overlay_root),
        Some(BuildCacheMount {
            env_var: cfg.build_cache.env.clone(),
            mount_point: PathBuf::from(BUILD_CACHE_MOUNT_POINT),
            lower_dir: lease.lower_target.clone(),
            overlay_root: Some(target_overlay_root.clone()),
        }),
    );

    let cancel = install_cancel_signal_flag();
    let clock = SystemClock::new();
    let total_cmds = warm_cmds.len();
    for (idx, cmd_str) in warm_cmds.iter().enumerate() {
        if cancel.load(Ordering::SeqCst) {
            return Err(LoopError::cancelled("aquecimento cancelado"));
        }
        eprintln!("Aquecendo cache [{}/{}]: {cmd_str}", idx + 1, total_cmds);
        let sandboxed = wrap_for_command(sandbox.as_ref(), cmd_str, ws.path()).map_err(|e| {
            LoopError::err(format!("falha ao preparar comando de aquecimento: {e:#}"))
        })?;
        let log_path = warm_root.path().join(format!("warm-{idx:02}.log"));
        let outcome = crate::loops::process::run_process(
            sandboxed,
            b"",
            &log_path,
            crate::loops::process::Limits {
                timeout: Duration::from_secs(2 * 60 * 60),
                stall: Duration::from_secs(2 * 60 * 60),
            },
            &clock,
            &cancel,
            &mut |line| eprintln!("  {line}"),
            &mut || false,
        )
        .map_err(|e| LoopError::err(format!("falha ao executar '{cmd_str}': {e:#}")))?;

        match outcome {
            crate::loops::process::Outcome::Exited(0) => {}
            crate::loops::process::Outcome::Cancelled => {
                return Err(LoopError::cancelled("aquecimento cancelado"));
            }
            other => {
                return Err(LoopError::err(format!(
                    "comando de aquecimento '{cmd_str}' falhou ({other:?}); cache anterior preservado"
                )));
            }
        }
    }

    drop(lease);

    let upper_target = target_overlay_root.join("upper");
    let cargo_home = resolve_cargo_home_override(&cfg.env_pass);
    let reg_dirs = cargo_registry_src_dirs(&paths.home_dir, cargo_home.as_deref());
    let report = promote_from_overlay(
        &paths.state_dir,
        &project_id,
        &upper_target,
        &reg_dirs,
        &[PathBuf::from(BUILD_CACHE_MOUNT_POINT)],
        rustc_version.as_deref(),
        cfg.build_cache.max_size_bytes(),
        "warm",
    )
    .map_err(|e| LoopError::err(format!("falha ao gravar cache de build: {e:#}")))?;

    if report.promoted {
        println!(
            "Cache de build aquecido para '{project_id}': {} unidades de registry ({}) [geração: {}]",
            report.total_units,
            format_bytes_human(report.total_bytes),
            report.generation_id.as_deref().unwrap_or("-"),
        );
        if let Some(ref v) = rustc_version {
            println!("  rustc: {v}");
        }
        if let Some(reason) = report.reset_reason {
            if reason != crate::loops::build_cache::ResetReason::Fresh {
                println!("  cache recriado: {}", reason.as_str());
            }
        }
    } else {
        println!(
            "Cache de build para '{project_id}' já está atualizado ({} unidades, {}).",
            report.total_units,
            format_bytes_human(report.total_bytes),
        );
    }
    Ok(())
}

fn cmd_warm_project_caches(
    paths: &CockpitPaths,
    cfg: &LoopsConfig,
    repo: &Path,
    pc: &ProjectCachesConfig,
    git_ref: Option<&str>,
) -> Result<(), LoopError> {
    let warm_id = generate_run_id();
    let temp_branch = format!("warm/{warm_id}");
    let repo_info = GitWorkspace::preflight_check_repo_from_ref(
        repo,
        &temp_branch,
        git_ref,
        &DirtyTreeCheck::FromHead,
    )
    .map_err(|e| LoopError::err(format!("{e:#}")))?;
    let project_id = project_id_for_git_dir(&repo_info.main_git_dir)
        .map_err(|e| LoopError::err(format!("{e:#}")))?;

    let warm_root = TempDirGuard::create(
        paths
            .state_dir
            .join("caches")
            .join(&project_id)
            .join(format!(".warm-{warm_id}")),
    )
    .map_err(|e| LoopError::err(format!("{e:#}")))?;
    let warm_run_dir = warm_root.path().join("meta");
    let warm_ws_dir = warm_root.path().join("workspace");
    let home_overlay_root = warm_root.path().join("home-overlay");

    let ev_path = evidence_store_path(paths);
    if let SandboxConfig::Bwrap {
        ref home_ro,
        ref home_overlay,
        ..
    } = cfg.sandbox
    {
        check_home_ro_does_not_reach(
            &paths.home_dir,
            home_ro,
            &[&warm_run_dir, &warm_ws_dir, &ev_path],
        )
        .map_err(|e| LoopError::usage(format!("{e:#}")))?;
        check_home_ro_does_not_reach(
            &paths.home_dir,
            home_overlay,
            &[&warm_run_dir, &warm_ws_dir, &ev_path],
        )
        .map_err(|e| LoopError::usage(format!("{e:#}")))?;
    }

    let ws = GitWorkspace::create_in(repo_info, &warm_run_dir, &warm_ws_dir)
        .map_err(|e| LoopError::err(format!("{e:#}")))?
        .with_cache_paths(pc.paths.clone());

    let probe_sb = sandbox_from_config(&cfg.sandbox, &cfg.env_pass, paths, None);
    let cache_key = match pc.cache_key_cmd.as_deref() {
        Some(cmd) => Some(
            compute_cache_key(probe_sb.as_ref(), ws.path(), cmd)
                .map_err(|e| LoopError::err(format!("falha ao calcular cache_key_cmd: {e:#}")))?,
        ),
        None => None,
    };

    let allow_overlay = matches!(cfg.sandbox, SandboxConfig::Bwrap { .. });
    let lease = seed_workspace_caches(
        &paths.state_dir,
        &project_id,
        ws.path(),
        warm_root.path(),
        &pc.paths,
        cache_key.as_deref(),
        allow_overlay,
    )
    .map_err(|e| LoopError::err(format!("falha ao preparar cache base: {e:#}")))?;
    let overlays = lease.overlays.clone();

    let sandbox = sandbox_from_config_full(
        &cfg.sandbox,
        &cfg.env_pass,
        paths,
        Some(home_overlay_root.clone()),
        None,
        overlays.clone(),
    );

    let cancel = install_cancel_signal_flag();
    let clock = SystemClock::new();
    let total_cmds = pc.warm_cmds.len();
    for (idx, cmd_str) in pc.warm_cmds.iter().enumerate() {
        if cancel.load(Ordering::SeqCst) {
            return Err(LoopError::cancelled("aquecimento cancelado"));
        }
        eprintln!("Aquecendo caches [{}/{}]: {cmd_str}", idx + 1, total_cmds);
        let sandboxed = wrap_for_command(sandbox.as_ref(), cmd_str, ws.path()).map_err(|e| {
            LoopError::err(format!("falha ao preparar comando de aquecimento: {e:#}"))
        })?;
        let log_path = warm_root.path().join(format!("warm-{idx:02}.log"));
        let outcome = crate::loops::process::run_process(
            sandboxed,
            b"",
            &log_path,
            crate::loops::process::Limits {
                timeout: Duration::from_secs(2 * 60 * 60),
                stall: Duration::from_secs(2 * 60 * 60),
            },
            &clock,
            &cancel,
            &mut |line| eprintln!("  {line}"),
            &mut || false,
        )
        .map_err(|e| LoopError::err(format!("falha ao executar '{cmd_str}': {e:#}")))?;

        match outcome {
            crate::loops::process::Outcome::Exited(0) => {}
            crate::loops::process::Outcome::Cancelled => {
                return Err(LoopError::cancelled("aquecimento cancelado"));
            }
            other => {
                return Err(LoopError::err(format!(
                    "comando de aquecimento '{cmd_str}' falhou ({other:?}); cache anterior preservado"
                )));
            }
        }
    }

    drop(lease);

    let report = promote_workspace_caches(
        &paths.state_dir,
        &project_id,
        ws.path(),
        &pc.paths,
        &overlays,
        cache_key.as_deref(),
        "warm",
    )
    .map_err(|e| LoopError::err(format!("falha ao promover caches do projeto: {e:#}")))?;

    if let SandboxConfig::Bwrap {
        ref home_overlay,
        ref home_promote,
        ..
    } = cfg.sandbox
    {
        if !home_promote.is_empty() {
            let _ = promote_home_downloads(
                &paths.home_dir,
                ws.path(),
                home_overlay,
                home_promote,
                &home_overlay_root,
            );
        }
    }

    if report.promoted {
        println!(
            "Caches aquecidos para '{project_id}': [{}] ({}, método: {}) [geração: {}]",
            report.promoted_paths.join(", "),
            format_bytes_human(report.total_bytes),
            report.clone_method.as_str(),
            report.generation_id.as_deref().unwrap_or("-"),
        );
        if let Some(ref k) = report.cache_key {
            println!("  chave: {k}");
        }
    } else {
        println!(
            "Nenhum diretório de cache declarado foi produzido pelos comandos de aquecimento."
        );
    }
    Ok(())
}

fn cmd_cache_status(paths: &CockpitPaths) -> Result<(), LoopError> {
    let repo = find_git_repo_root().map_err(|e| LoopError::usage(format!("{e:#}")))?;
    let git_dir = {
        let out = Command::new("git")
            .arg("-C")
            .arg(&repo)
            .args(["rev-parse", "--absolute-git-dir"])
            .output()
            .map_err(|e| LoopError::err(format!("falha ao localizar .git: {e:#}")))?;
        if !out.status.success() {
            return Err(LoopError::usage(
                "diretório atual não é um repositório git válido",
            ));
        }
        PathBuf::from(String::from_utf8_lossy(&out.stdout).trim())
    };
    let project_id =
        project_id_for_git_dir(&git_dir).map_err(|e| LoopError::err(format!("{e:#}")))?;
    let proj_status = inspect_project_cache_status(&paths.state_dir, &project_id)
        .map_err(|e| LoopError::err(format!("{e:#}")))?;
    let status = inspect_cache_status(&paths.state_dir, &project_id)
        .map_err(|e| LoopError::err(format!("{e:#}")))?;

    println!("Projeto: {project_id}");
    if let (Some(gen_id), Some(meta)) = (&proj_status.active_generation, &proj_status.meta) {
        let real = measure_path_disk_usage(&proj_status.cache_dir);
        println!("Caches do projeto ([caches]):");
        println!("  Diretório: {}", proj_status.cache_dir.display());
        println!("  Geração ativa: {gen_id}");
        println!("  Caminhos: {}", meta.paths.join(", "));
        if let Some(ref key) = meta.cache_key {
            println!("  Chave: {key}");
        }
        println!("  Origem: {}", meta.source);
        println!(
            "  Tamanho em disco: {} (aparente: {}, {} geração(ões))",
            format_bytes_human(real.disk_bytes),
            format_bytes_human(real.apparent_bytes),
            proj_status.generation_count
        );
    }
    println!("Build cache (overlay): {}", status.cache_dir.display());
    match (&status.active_generation, &status.meta) {
        (Some(gen_id), Some(meta)) => {
            println!("  Geração ativa: {gen_id}");
            println!(
                "  rustc: {}",
                meta.rustc_version.as_deref().unwrap_or("(desconhecido)")
            );
            println!("  Origem: {}", meta.source);
            println!("  Unidades de registry: {}", meta.registry_units);
            println!(
                "  Tamanho em disco: {} ({} geração(ões))",
                format_bytes_human(status.total_disk_bytes),
                status.generation_count
            );
        }
        _ => {
            if proj_status.active_generation.is_none() {
                println!("Status: vazio (rode 'tchelvis loop warm' ou finalize uma run em PASS)");
            } else {
                println!("  Status: vazio");
            }
        }
    }
    Ok(())
}

fn cmd_cache_promote(paths: &CockpitPaths, run_id: &str) -> Result<(), LoopError> {
    validate_run_id(run_id).map_err(LoopError::usage)?;
    let rec = registered_run(run_id, paths)?;
    if is_active(&rec) {
        return Err(LoopError::err(format!(
            "execução '{run_id}' ainda está ativa; aguarde terminar antes de promover o cache"
        )));
    }
    let run_dir = PathBuf::from(&rec.dir);
    let frozen_raw = read_regular_file_nofollow(&run_dir.join("frozen.json"), MAX_FROZEN_BYTES)
        .map_err(|e| LoopError::err(format!("falha ao ler frozen.json: {e:#}")))?;
    let frozen: FrozenRunConfig = serde_json::from_str(&frozen_raw)
        .map_err(|e| LoopError::err(format!("frozen.json inválido: {e:#}")))?;

    let project_id = frozen
        .project_id
        .clone()
        .or_else(|| frozen.build_cache_project_id.clone())
        .or_else(|| project_id_for_git_dir(&frozen.workspace.main_git_dir).ok())
        .ok_or_else(|| LoopError::err("não foi possível identificar o projeto desta execução"))?;

    let run_state_dir = paths.state_dir.join("loops").join(run_id);
    let mut promoted_any = false;

    if let Some(ref pc) = frozen.project_caches {
        if !pc.paths.is_empty() {
            let overlays = load_run_cache_overlays(&run_state_dir);
            let cache_key = if let Some(ref key_cmd) = pc.cache_key_cmd {
                let sb = sandbox_from_config(&frozen.sandbox, &frozen.env_pass, paths, None);
                compute_cache_key(sb.as_ref(), &frozen.workspace.workspace_path, key_cmd).ok()
            } else {
                None
            };
            let rep = promote_workspace_caches(
                &paths.state_dir,
                &project_id,
                &frozen.workspace.workspace_path,
                &pc.paths,
                &overlays,
                cache_key.as_deref(),
                "manual",
            )
            .map_err(|e| LoopError::err(format!("falha ao promover caches: {e:#}")))?;
            if rep.promoted {
                promoted_any = true;
                println!(
                    "Caches do projeto promovidos de '{run_id}': [{}] ({}, método: {})",
                    rep.promoted_paths.join(", "),
                    format_bytes_human(rep.total_bytes),
                    rep.clone_method.as_str()
                );
            }
        }
    }

    if let Some(ref bc_cfg) = frozen.build_cache {
        let upper_target = run_state_dir.join("target-overlay/upper");
        if upper_target.is_dir() {
            let sb = sandbox_from_config(&frozen.sandbox, &frozen.env_pass, paths, None);
            let rustc = detect_rustc_version(sb.as_ref(), &frozen.workspace.workspace_path);
            let cargo_home = resolve_cargo_home_override(&frozen.env_pass);
            let reg_dirs = cargo_registry_src_dirs(&paths.home_dir, cargo_home.as_deref());
            let rep = promote_from_overlay(
                &paths.state_dir,
                &project_id,
                &upper_target,
                &reg_dirs,
                &[PathBuf::from(BUILD_CACHE_MOUNT_POINT)],
                rustc.as_deref(),
                bc_cfg.max_size_bytes(),
                "manual",
            )
            .map_err(|e| LoopError::err(format!("falha ao promover build cache: {e:#}")))?;
            if rep.promoted {
                promoted_any = true;
                println!(
                    "Build cache promovido de '{run_id}': {} unidades ({})",
                    rep.total_units,
                    format_bytes_human(rep.total_bytes)
                );
            }
        }
    }

    if !promoted_any {
        println!("Nenhum artefato de cache encontrado para promover em '{run_id}'.");
    }
    Ok(())
}

fn cmd_gc(paths: &CockpitPaths, dry_run: bool) -> Result<(), LoopError> {
    let cfg = auth_loops_config(paths)?;
    let store =
        OrchStore::open(&paths.orch_db_file()).map_err(|e| LoopError::err(format!("{e:#}")))?;
    let records = store
        .list_loops()
        .map_err(|e| LoopError::err(format!("{e:#}")))?;
    let cands = build_gc_candidates(&records, &paths.state_dir, &cfg.retention);
    let known_ids: std::collections::HashSet<String> =
        records.iter().map(|r| r.run_id.clone()).collect();
    let orphans = discover_orphan_run_dirs(&paths.state_dir, &known_ids);
    let report = run_gc(&cands, &cfg.retention, unix_now_ms(), dry_run)
        .map_err(|e| LoopError::err(format!("falha ao executar gc: {e:#}")))?;

    if report.actions.is_empty() {
        println!("Nada a limpar segundo a política de retenção atual.");
        if !orphans.is_empty() {
            eprintln!(
                "aviso: {} diretório(s) órfão(s) encontrado(s) em {}/loops (use 'tchelvis loop prune --include-orphans --keep-last 5 --dry-run').",
                orphans.len(),
                paths.state_dir.display()
            );
        }
        return Ok(());
    }
    let header = if dry_run {
        "Simulação de GC (--dry-run) — ações que seriam executadas:"
    } else {
        "GC executado:"
    };
    println!("{header}");
    for act in &report.actions {
        let kind = match act.action {
            GcActionKind::RemoveCaches => "remover caches/overlays",
            GcActionKind::RemoveAllState => "remover estado/workspace",
        };
        println!(
            "  [{}] {kind} ({}) — ~{}",
            act.run_id,
            act.reason,
            format_bytes_human(act.estimated_freed_bytes)
        );
    }
    println!(
        "Total {}: {}",
        if dry_run { "a liberar" } else { "liberado" },
        format_bytes_human(report.total_freed_bytes)
    );
    if !orphans.is_empty() {
        eprintln!(
            "aviso: {} diretório(s) órfão(s) encontrado(s) em {}/loops (use 'tchelvis loop prune --include-orphans --keep-last 5 --dry-run').",
            orphans.len(),
            paths.state_dir.display()
        );
    }
    Ok(())
}

fn cmd_prune(
    paths: &CockpitPaths,
    keep_last: Option<usize>,
    older_than: Option<&str>,
    include_orphans: bool,
    dry_run: bool,
) -> Result<(), LoopError> {
    if keep_last.is_none() && older_than.is_none() {
        return Err(LoopError::usage(
            "informe --keep-last <N> e/ou --older-than <dur> (ex.: 'tchelvis loop prune --keep-last 5 --dry-run' ou '--older-than 7d --dry-run')",
        ));
    }
    let older_than_secs = match older_than {
        None => None,
        Some(raw) => Some(
            parse_duration_secs(raw)
                .map_err(|e| LoopError::usage(format!("valor inválido em --older-than: {e:#}")))?,
        ),
    };

    let cfg = auth_loops_config(paths)
        .map(|c| c.retention)
        .unwrap_or_default();
    let store =
        OrchStore::open(&paths.orch_db_file()).map_err(|e| LoopError::err(format!("{e:#}")))?;
    let records = store
        .list_loops()
        .map_err(|e| LoopError::err(format!("{e:#}")))?;
    let mut cands = build_gc_candidates(&records, &paths.state_dir, &cfg);
    if include_orphans {
        let known_ids: std::collections::HashSet<String> =
            records.iter().map(|r| r.run_id.clone()).collect();
        cands.extend(discover_orphan_run_dirs(&paths.state_dir, &known_ids));
    }

    let report = prune_runs(&cands, keep_last, older_than_secs, unix_now_ms(), dry_run)
        .map_err(|e| LoopError::err(format!("falha ao executar prune: {e:#}")))?;

    if report.actions.is_empty() {
        println!("Nenhum diretório de execução elegível para remoção.");
        return Ok(());
    }
    let header = if dry_run {
        "Simulação de prune (--dry-run) — diretórios que seriam removidos:"
    } else {
        "Prune executado:"
    };
    println!("{header}");
    for act in &report.actions {
        println!(
            "  [{}] remover estado/workspace ({}) — ~{}",
            act.run_id,
            act.reason,
            format_bytes_human(act.estimated_freed_bytes)
        );
    }
    println!(
        "Total {}: {}",
        if dry_run { "a liberar" } else { "liberado" },
        format_bytes_human(report.total_freed_bytes)
    );
    Ok(())
}

fn cmd_du(paths: &CockpitPaths, json: bool) -> Result<(), LoopError> {
    let store =
        OrchStore::open(&paths.orch_db_file()).map_err(|e| LoopError::err(format!("{e:#}")))?;
    let mut records = store
        .list_loops()
        .map_err(|e| LoopError::err(format!("{e:#}")))?;
    records.sort_by_key(|r| std::cmp::Reverse(r.created_at_ms));

    let now_ms = unix_now_ms();
    let mut runs = Vec::new();
    let mut total_disk = 0u64;
    let mut total_reclaim = 0u64;
    let mut total_apparent = 0u64;

    for rec in records {
        let state_dir = paths.state_dir.join("loops").join(&rec.run_id);
        let run_dir = PathBuf::from(&rec.dir);
        if !state_dir.exists() && !run_dir.exists() {
            continue;
        }
        let st_usage = measure_path_disk_usage(&state_dir);
        let rd_usage = measure_path_disk_usage(&run_dir);
        let disk_bytes = st_usage.disk_bytes.saturating_add(rd_usage.disk_bytes);
        let reclaimable_bytes = st_usage
            .reclaimable_bytes
            .saturating_add(rd_usage.reclaimable_bytes);
        let apparent_bytes = st_usage
            .apparent_bytes
            .saturating_add(rd_usage.apparent_bytes);
        let shared_bytes = st_usage.shared_bytes.saturating_add(rd_usage.shared_bytes);
        let age_secs = now_ms.saturating_sub(rec.created_at_ms).max(0) as u64 / 1000;

        total_disk = total_disk.saturating_add(disk_bytes);
        total_reclaim = total_reclaim.saturating_add(reclaimable_bytes);
        total_apparent = total_apparent.saturating_add(apparent_bytes);

        runs.push(RunDuEntry {
            run_id: rec.run_id,
            workflow: rec.workflow,
            status: rec.status,
            age_secs,
            disk_bytes,
            reclaimable_bytes,
            apparent_bytes,
            shared_bytes,
        });
    }

    let base_caches_disk_bytes = measure_path_disk_usage(&paths.state_dir.join("caches"))
        .disk_bytes
        .saturating_add(measure_path_disk_usage(&paths.state_dir.join("build-cache")).disk_bytes);
    let free = free_disk_bytes(&paths.state_dir).ok();
    let loops_dir_bytes = measure_path_disk_usage(&paths.state_dir.join("loops")).disk_bytes;
    let warn_cfg = auth_loops_config(paths)
        .map(|c| c.retention)
        .unwrap_or_default();
    for msg in check_loops_dir_warnings(loops_dir_bytes, free, &warn_cfg) {
        eprintln!("{msg}");
    }

    let report = LoopDuReport {
        runs,
        total_runs_disk_bytes: total_disk,
        total_runs_reclaimable_bytes: total_reclaim,
        total_runs_apparent_bytes: total_apparent,
        base_caches_disk_bytes,
        free_disk_bytes: free,
    };

    if json {
        let out = serde_json::to_string_pretty(&report)
            .map_err(|e| LoopError::err(format!("falha ao serializar JSON: {e}")))?;
        println!("{out}");
    } else {
        print!("{}", render_du_table(&report));
    }
    Ok(())
}

fn cmd_cache_clean(paths: &CockpitPaths, all: bool, yes: bool) -> Result<(), LoopError> {
    if all {
        if !yes {
            if !std::io::stdin().is_terminal() {
                return Err(LoopError::err(
                    "recusando limpeza do cache sem --yes fora de terminal interativo",
                ));
            }
            eprint!("Confirmar remoção de todos os caches de build? [y/N]: ");
            let _ = std::io::stderr().flush();
            let mut answer = String::new();
            if std::io::stdin().read_line(&mut answer).is_err()
                || !matches!(
                    answer.trim().to_ascii_lowercase().as_str(),
                    "y" | "yes" | "s" | "sim"
                )
            {
                println!("Limpeza cancelada.");
                return Ok(());
            }
        }
        let (mut removed, mut skipped) =
            clean_all_caches(&paths.state_dir).map_err(|e| LoopError::err(format!("{e:#}")))?;
        let (removed_pc, skipped_pc) = clean_all_project_caches(&paths.state_dir)
            .map_err(|e| LoopError::err(format!("{e:#}")))?;
        for id in removed_pc {
            if !removed.contains(&id) {
                removed.push(id);
            }
        }
        for id in skipped_pc {
            if !skipped.contains(&id) {
                skipped.push(id);
            }
        }
        removed.sort();
        skipped.sort();
        if removed.is_empty() && skipped.is_empty() {
            println!("Nenhum cache de build encontrado.");
        } else {
            for id in &removed {
                println!("Cache removido: {id}");
            }
            for id in &skipped {
                eprintln!("Cache em uso (ignorado): {id}");
            }
        }
        return Ok(());
    }

    let repo = find_git_repo_root().map_err(|e| LoopError::usage(format!("{e:#}")))?;
    let git_dir = {
        let out = Command::new("git")
            .arg("-C")
            .arg(&repo)
            .args(["rev-parse", "--absolute-git-dir"])
            .output()
            .map_err(|e| LoopError::err(format!("falha ao localizar .git: {e:#}")))?;
        if !out.status.success() {
            return Err(LoopError::usage(
                "diretório atual não é um repositório git válido",
            ));
        }
        PathBuf::from(String::from_utf8_lossy(&out.stdout).trim())
    };
    let project_id =
        project_id_for_git_dir(&git_dir).map_err(|e| LoopError::err(format!("{e:#}")))?;
    let status = inspect_cache_status(&paths.state_dir, &project_id)
        .map_err(|e| LoopError::err(format!("{e:#}")))?;
    let proj_status = inspect_project_cache_status(&paths.state_dir, &project_id)
        .map_err(|e| LoopError::err(format!("{e:#}")))?;
    if !status.cache_dir.exists() && !proj_status.cache_dir.exists() {
        println!("Nenhum cache de build encontrado para '{project_id}'.");
        return Ok(());
    }
    if !yes {
        if !std::io::stdin().is_terminal() {
            return Err(LoopError::err(
                "recusando limpeza do cache sem --yes fora de terminal interativo",
            ));
        }
        eprint!(
            "Confirmar remoção do cache de build de '{project_id}' ({})? [y/N]: ",
            format_bytes_human(
                status
                    .total_disk_bytes
                    .saturating_add(proj_status.total_disk_bytes)
            )
        );
        let _ = std::io::stderr().flush();
        let mut answer = String::new();
        if std::io::stdin().read_line(&mut answer).is_err()
            || !matches!(
                answer.trim().to_ascii_lowercase().as_str(),
                "y" | "yes" | "s" | "sim"
            )
        {
            println!("Limpeza cancelada.");
            return Ok(());
        }
    }
    let removed_bc = clean_project_cache(&paths.state_dir, &project_id)
        .map_err(|e| LoopError::err(format!("{e:#}")))?;
    let removed_pc = clean_project_caches(&paths.state_dir, &project_id)
        .map_err(|e| LoopError::err(format!("{e:#}")))?;
    if removed_bc || removed_pc {
        println!("Cache de build removido para '{project_id}'.");
    }
    Ok(())
}

pub async fn execute_loop_command(cmd: LoopCommands, paths: &CockpitPaths) -> i32 {
    let extra = collect_extra_secrets(None);
    let result: Result<i32, LoopError> = match cmd {
        LoopCommands::Init { local, global } => {
            debug_assert!(!(local && global));
            cmd_init(paths, global).map(|()| EXIT_PASS)
        }
        LoopCommands::New { name, stages } => cmd_new(paths, &name, &stages).map(|()| EXIT_PASS),
        LoopCommands::List { runs, active, all } => {
            cmd_list(paths, runs, active, all).map(|()| EXIT_PASS)
        }
        LoopCommands::Check {
            workflow,
            live,
            use_overrides,
            interactive,
        } => cmd_check(paths, &workflow, live, &use_overrides, interactive).map(|()| EXIT_PASS),
        LoopCommands::Models { action, workflow } => {
            cmd_models(paths, action, workflow).map(|()| EXIT_PASS)
        }
        LoopCommands::Auth { action } => cmd_auth(paths, action).await.map(|()| EXIT_PASS),
        LoopCommands::Run {
            workflow,
            prompt,
            input_file,
            from_head,
            from_ref,
            strict,
            max_cycles,
            max_turns,
            max_tokens,
            max_cost_usd,
            use_overrides,
            interactive,
            detach,
            caller,
            verbose,
            ticket,
            gate_cmds,
            smoke,
            commit_on_pass,
            run_id,
        } => {
            cmd_run(
                paths,
                workflow,
                prompt,
                input_file,
                from_head,
                from_ref,
                strict,
                max_cycles,
                max_turns,
                max_tokens,
                max_cost_usd,
                use_overrides,
                interactive,
                detach,
                caller,
                verbose,
                ticket,
                gate_cmds,
                smoke,
                commit_on_pass,
                run_id,
            )
            .await
        }
        LoopCommands::Resume {
            run_id,
            all_paused,
            extra_cycles,
            max_cycles,
            use_overrides,
            note,
            note_file,
            from_stage,
            interactive,
            detach,
            caller,
            verbose,
        } => {
            cmd_resume(
                paths,
                run_id,
                all_paused,
                extra_cycles,
                max_cycles,
                use_overrides,
                note,
                note_file,
                from_stage,
                interactive,
                detach,
                caller,
                verbose,
            )
            .await
        }
        LoopCommands::Status { run_id, json } => {
            cmd_status(paths, run_id.as_deref(), json).map(|()| EXIT_PASS)
        }
        LoopCommands::Inspect { run_id, json } => {
            cmd_inspect(paths, run_id.as_deref(), json).map(|()| EXIT_PASS)
        }
        LoopCommands::Result { run_id, json, yaml } => {
            cmd_result(paths, run_id.as_deref(), json, yaml).map(|()| EXIT_PASS)
        }
        LoopCommands::Stats {
            since,
            until,
            project,
            campaign,
            workflow,
            model,
            status,
            failure_kind,
            by,
            cost_benefit,
            json,
            csv,
        } => cmd_stats(
            paths,
            StatsArgs {
                since,
                until,
                project,
                campaign,
                workflow,
                model,
                status,
                failure_kind,
                by,
                cost_benefit,
                json,
                csv,
            },
        )
        .map(|()| EXIT_PASS),
        LoopCommands::Logs {
            run_id,
            stage,
            json,
        } => cmd_logs(paths, run_id.as_deref(), stage.as_deref(), json).map(|()| EXIT_PASS),
        LoopCommands::Report { run_id } => cmd_report(paths, run_id.as_deref()).map(|()| EXIT_PASS),
        LoopCommands::Watch { run_id } => cmd_watch(paths, run_id.as_deref()).map(|()| EXIT_PASS),
        LoopCommands::Stop { run_id } => cmd_stop(paths, run_id.as_deref()).map(|()| EXIT_PASS),
        LoopCommands::Clean { run_id, yes, purge } => {
            cmd_clean(paths, run_id.as_deref(), yes, purge).map(|()| EXIT_PASS)
        }
        LoopCommands::Warm { git_ref } => cmd_warm(paths, git_ref.as_deref()).map(|()| EXIT_PASS),
        LoopCommands::Cache { action } => match action {
            CacheSubcommand::Status => cmd_cache_status(paths).map(|()| EXIT_PASS),
            CacheSubcommand::Promote { run_id } => {
                cmd_cache_promote(paths, &run_id).map(|()| EXIT_PASS)
            }
            CacheSubcommand::Clean { all, yes } => {
                cmd_cache_clean(paths, all, yes).map(|()| EXIT_PASS)
            }
        },
        LoopCommands::Gc { dry_run } => cmd_gc(paths, dry_run).map(|()| EXIT_PASS),
        LoopCommands::Prune {
            keep_last,
            older_than,
            include_orphans,
            dry_run,
        } => cmd_prune(
            paths,
            keep_last,
            older_than.as_deref(),
            include_orphans,
            dry_run,
        )
        .map(|()| EXIT_PASS),
        LoopCommands::Du { json } => cmd_du(paths, json).map(|()| EXIT_PASS),
        LoopCommands::Engine { run_id } => cmd_engine(paths, run_id).await,
    };

    match result {
        Ok(code) => code,
        Err(err) => {
            eprint_redacted(&format!("Erro: {}", err.message), &extra);
            err.code
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::loops::workflow::{RoleDefault, RoleDefaults};
    use tempfile::TempDir;

    fn all_defaults() -> RoleDefaults {
        let mut map = BTreeMap::new();
        for role in [
            "designer", "planner", "worker", "tester", "reviewer", "critic", "auditor",
        ] {
            map.insert(
                role.to_string(),
                RoleDefault {
                    provider: Provider::Claude,
                    model: Some("sonnet".to_string()),
                    fallback: Vec::new(),
                    escalate: Vec::new(),
                    ladder: Vec::new(),
                },
            );
        }
        map
    }

    #[test]
    fn opencode_key_resolution_ignores_shell_startup_noise_and_handles_slow_or_failing_shells() {
        let tmp = TempDir::new().unwrap();

        // Direct env wins without invoking shell.
        assert_eq!(
            resolve_opencode_api_key_with(
                Some("env-key-123"),
                Some(std::ffi::OsStr::new("/nonexistent/shell")),
                Duration::from_millis(200),
            ),
            Some("env-key-123".to_string())
        );

        // Shell with startup noise + exported OPENCODE_API_KEY
        let noisy_shell = tmp.path().join("noisy-sh");
        crate::test_support::write_executable(
            &noisy_shell,
            "#!/usr/bin/env sh\n\
             echo 'welcome to interactive shell'\n\
             echo 'some MOTD banner line' >&2\n\
             export OPENCODE_API_KEY='shell-secret-999'\n\
             shift\n\
             sh -c \"$1\"\n",
        );
        assert_eq!(
            resolve_opencode_api_key_with(
                None,
                Some(noisy_shell.as_os_str()),
                Duration::from_secs(2),
            ),
            Some("shell-secret-999".to_string())
        );

        // Failing shell -> None ("absent", not error)
        let failing_shell = tmp.path().join("fail-sh");
        crate::test_support::write_executable(&failing_shell, "#!/usr/bin/env sh\nexit 1\n");
        assert_eq!(
            resolve_opencode_api_key_with(
                None,
                Some(failing_shell.as_os_str()),
                Duration::from_secs(1),
            ),
            None
        );

        // Slow shell -> times out cleanly -> None ("absent", not error)
        let slow_shell = tmp.path().join("slow-sh");
        crate::test_support::write_executable(&slow_shell, "#!/usr/bin/env sh\nsleep 5\n");
        let started = Instant::now();
        assert_eq!(
            resolve_opencode_api_key_with(
                None,
                Some(slow_shell.as_os_str()),
                Duration::from_millis(120),
            ),
            None
        );
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn loop_new_generates_preset_shapes_repeated_roles_and_unknown_roles_that_validate() {
        let defaults = all_defaults();

        let shapes: Vec<(&str, &[&str])> = vec![
            ("wrc", &["worker", "reviewer", "critic"]),
            ("dwr", &["designer", "worker", "reviewer"]),
            ("pwtc", &["planner", "worker", "tester", "critic"]),
            ("fwr", &["worker", "reviewer"]),
            (
                "custom-shape",
                &["planner", "worker", "worker", "auditor", "reviewer"],
            ),
        ];

        for (name, raw_stages) in shapes {
            let stages: Vec<String> = raw_stages.iter().map(|s| (*s).to_string()).collect();
            let (toml, roles) = build_generated_workflow_and_roles(name, &stages).unwrap();
            let unresolved = parse_workflow_unresolved(&toml).expect("valid unresolved workflow");
            let res = resolve_workflow(unresolved, WorkflowOrigin::Repo, &[], None, &defaults)
                .expect("resolves cleanly");
            assert_eq!(res.workflow.stages.len(), stages.len());
            assert!(toml.contains("tool_stall_secs = 1200"));
            assert_eq!(res.workflow.tool_stall_secs, 1200);

            if name == "custom-shape" {
                assert!(roles.contains_key("auditor"));
                let stage_ids: Vec<&str> =
                    res.workflow.stages.iter().map(|s| s.id.as_str()).collect();
                assert_eq!(
                    stage_ids,
                    ["planner", "worker", "worker-2", "auditor", "reviewer"]
                );
                assert_eq!(res.workflow.stages[1].on_retry, None);
                assert_eq!(res.workflow.stages[4].on_retry.as_deref(), Some("worker"));
                // First editing stage receives reads from later stages
                assert!(res.workflow.stages[1]
                    .reads
                    .contains(&"auditor.md".to_string()));
                assert!(res.workflow.stages[1]
                    .reads
                    .contains(&"review.md".to_string()));
                assert_eq!(res.workflow.stages[3].writes.as_deref(), Some("auditor.md"));
            }
        }
    }

    #[test]
    fn loop_new_rejects_invalid_shapes_and_writes_nothing() {
        // No editing stage
        assert!(build_generated_workflow_and_roles(
            "no-edit",
            &["planner".into(), "reviewer".into()]
        )
        .is_err());

        // Editing stage last
        assert!(build_generated_workflow_and_roles(
            "edit-last",
            &["planner".into(), "worker".into()]
        )
        .is_err());
        assert!(build_generated_workflow_and_roles(
            "tester-last",
            &["worker".into(), "tester".into()]
        )
        .is_err());

        // Invalid role name
        assert!(build_generated_workflow_and_roles(
            "bad-role",
            &["worker".into(), "BadRole!".into()]
        )
        .is_err());

        // Invalid workflow name
        assert!(build_generated_workflow_and_roles(
            "../escape",
            &["worker".into(), "reviewer".into()]
        )
        .is_err());
    }

    #[test]
    fn validate_run_id_rejects_path_traversal_and_special_chars() {
        assert!(validate_run_id("20261123-182500-a1b2").is_ok());
        assert!(validate_run_id("run_01").is_ok());
        for bad in ["../x", "a/b", ".hidden", "", "a\\b", "id with spaces"] {
            assert!(validate_run_id(bad).is_err(), "{bad:?} should be rejected");
        }
    }

    #[test]
    fn only_opencode_go_needs_the_key() {
        assert!(needs_opencode_key(Some("opencode-go/hy4-flash-free")));
        for other in [
            Some("opencode/deepseek-free"),
            Some("openrouter/x:free"),
            None,
        ] {
            assert!(!needs_opencode_key(other), "{other:?}");
        }
    }

    #[test]
    fn a_shell_that_leaves_a_process_holding_its_output_does_not_block() {
        let tmp = tempfile::tempdir().unwrap();
        let shell = tmp.path().join("sh");
        crate::test_support::write_executable(
            &shell,
            "#!/bin/sh\nsetsid sleep 20 &\nOPENCODE_API_KEY=k1 /bin/sh -c \"$2\"\n",
        );
        let start = Instant::now();
        let key =
            resolve_opencode_api_key_with(None, Some(shell.as_os_str()), Duration::from_secs(5));
        assert_eq!(key.as_deref(), Some("k1"));
        assert!(start.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn claude_without_a_known_account_has_no_evidence_identity() {
        let tmp = TempDir::new().unwrap();
        let identity = |status: Option<ClaudeStatus>| {
            let outcomes = BTreeMap::from([(
                Provider::Claude,
                ProviderFreeOutcome {
                    provider: Provider::Claude,
                    account_ok: Ok(()),
                    models: Vec::new(),
                    list_known: status.is_some(),
                    claude_status: status,
                    pi_accounts: BTreeMap::new(),
                },
            )]);
            build_cli_identity_for_provider(
                Provider::Claude,
                &outcomes,
                tmp.path(),
                None,
                None,
                "bwrap",
                &[7u8; 32],
                None,
            )
        };
        let logged_in = |expires: Option<&str>| {
            Some(ClaudeStatus::LoggedIn {
                email: None,
                org_id: None,
                org_name: None,
                login_expires_at: expires.map(str::to_string),
            })
        };
        assert!(identity(None).is_none());
        assert!(identity(Some(ClaudeStatus::Unknown("hang".into()))).is_none());
        assert!(identity(logged_in(None)).is_none());
        let a = identity(logged_in(Some("2026-12-09T01:02:03.456Z"))).unwrap();
        let b = identity(logged_in(Some("2026-12-09T01:02:03.457Z"))).unwrap();
        assert_ne!(a.account, b.account);

        // Some logins report no expiry either: the credential file then stands for the account,
        // by its metadata only, and a rewritten file is another account.
        let cred = tmp.path().join(".claude/.credentials.json");
        fs::create_dir_all(cred.parent().unwrap()).unwrap();
        fs::write(&cred, "{}").unwrap();
        let first = identity(logged_in(None)).unwrap();
        assert_eq!(identity(logged_in(None)).unwrap(), first);
        assert_ne!(first.account, a.account);
        let swapped = cred.with_extension("new");
        fs::write(&swapped, "{}").unwrap();
        fs::rename(&swapped, &cred).unwrap();
        assert_ne!(identity(logged_in(None)).unwrap().account, first.account);
        fs::write(&cred, "").unwrap();
        assert!(identity(logged_in(None)).is_none());
        assert!(identity(None).is_none());
    }

    #[test]
    fn the_user_agy_directory_keeps_its_permissions() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path().join(".gemini/antigravity-cli");
        fs::create_dir_all(&dir).unwrap();
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(ensure_agy_target_dir(tmp.path()).unwrap(), dir);
        let mode = fs::metadata(&dir).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o755);
    }

    #[test]
    fn agy_evidence_identity_tracks_chosen_credential_location() {
        let tmp = TempDir::new().unwrap();
        let home = tmp.path().join("home");
        let state = tmp.path().join("state");
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&state).unwrap();

        let id_for = |agy_state: Option<&Path>| {
            build_cli_identity_for_provider(
                Provider::Agy,
                &BTreeMap::new(),
                &home,
                agy_state,
                None,
                "bwrap",
                &[9u8; 32],
                None,
            )
            .unwrap()
        };

        let id_none = id_for(Some(&state));

        let def_tok = home.join(crate::loops::sandbox::AGY_TOKEN_REL);
        fs::create_dir_all(def_tok.parent().unwrap()).unwrap();
        fs::write(&def_tok, "default-tok").unwrap();
        let id_default = id_for(Some(&state));
        assert_ne!(id_none.account, id_default.account);

        let loop_tok = state
            .join(crate::loops::sandbox::AGY_LOGIN_DIR_REL)
            .join(crate::loops::sandbox::AGY_TOKEN_FILE);
        fs::create_dir_all(loop_tok.parent().unwrap()).unwrap();
        fs::write(&loop_tok, "loop-tok").unwrap();
        let id_loop = id_for(Some(&state));
        assert_ne!(id_default.account, id_loop.account);
        // Another login rewrites the file: evidence of the first account is not its own.
        let swapped = loop_tok.with_extension("new");
        fs::write(&swapped, "loop-tok").unwrap();
        fs::rename(&swapped, &loop_tok).unwrap();
        let first_login = id_loop;
        let id_loop = id_for(Some(&state));
        assert_ne!(id_loop.account, first_login.account);
        assert_eq!(id_for(Some(&state)), id_loop);
        assert_ne!(id_none.account, id_loop.account);

        // Inherited (state_dir = None) ignores the loop login and still uses the default file.
        let id_inherited = id_for(None);
        assert_eq!(id_inherited.account, id_default.account);

        // Removing the default file does not change loop identity, but makes inherited absent.
        fs::remove_file(&def_tok).unwrap();
        assert_eq!(id_for(Some(&state)).account, id_loop.account);
        assert_eq!(id_for(None).account, id_none.account);
    }

    #[test]
    fn pi_free_check_maps_account_and_listing() {
        let tmp = TempDir::new().unwrap();
        let home = tmp.path().join("home");
        let target = |model: &str| ProbeTarget {
            choice: ModelChoice {
                provider: Provider::Pi,
                model: Some(model.to_string()),
            },
            stage_ids: vec!["implement".to_string()],
        };

        let not_ready = target("anthropic/claude-x");
        let mut accounts = BTreeMap::new();
        accounts.insert(
            "anthropic".to_string(),
            PiAccount::NotReady("credentials_not_configured".to_string()),
        );
        let mut outcomes = BTreeMap::new();
        outcomes.insert(
            Provider::Pi,
            ProviderFreeOutcome {
                provider: Provider::Pi,
                account_ok: Ok(()),
                models: Vec::new(),
                list_known: false,
                claude_status: None,
                pi_accounts: accounts,
            },
        );
        let checks =
            build_free_checks_for_targets(&[not_ready], &outcomes, &home, None, None, "bwrap");
        let reason = checks[0].account_ok.clone().unwrap_err();
        assert!(
            reason.contains("rode 'tchelvis loop auth login pi anthropic'"),
            "got: {reason}"
        );

        let ready_target = target("opencode-go/glm-5.3");
        let mut accounts = BTreeMap::new();
        accounts.insert("opencode-go".to_string(), PiAccount::Ready);
        let mut outcomes = BTreeMap::new();
        outcomes.insert(
            Provider::Pi,
            ProviderFreeOutcome {
                provider: Provider::Pi,
                account_ok: Ok(()),
                models: vec!["opencode-go/glm-5.3".to_string()],
                list_known: true,
                claude_status: None,
                pi_accounts: accounts,
            },
        );
        let checks =
            build_free_checks_for_targets(&[ready_target], &outcomes, &home, None, None, "bwrap");
        assert!(checks[0].account_ok.is_ok());
        assert_eq!(checks[0].listed, Listed::Yes);

        let unknown_target = target("opencode-go/glm-5.3");
        let checks = build_free_checks_for_targets(
            &[unknown_target],
            &BTreeMap::new(),
            &home,
            None,
            None,
            "bwrap",
        );
        assert!(checks[0].account_ok.is_ok());
        assert_eq!(checks[0].listed, Listed::Unknown);
    }

    fn pi_install_fixture(tmp: &TempDir) -> (PathBuf, PathBuf) {
        let home = tmp.path().join("home");
        let agent_bin = home.join(".pi/agent/bin");
        fs::create_dir_all(&agent_bin).unwrap();
        crate::test_support::write_executable(agent_bin.join("pi"), "#!/usr/bin/env sh\nexit 0\n");
        fs::create_dir_all(home.join(".pi/agent/install")).unwrap();
        fs::write(home.join(".pi/agent/install/current-version"), "1.2.3\n").unwrap();
        let path_dir = tmp.path().join("path-bin");
        fs::create_dir_all(&path_dir).unwrap();
        std::os::unix::fs::symlink(agent_bin.join("pi"), path_dir.join("pi")).unwrap();
        (home, path_dir)
    }

    #[test]
    fn pi_identity_changes_with_auth_file_and_version() {
        let tmp = TempDir::new().unwrap();
        let (home, path_dir) = pi_install_fixture(&tmp);
        let salt = [11u8; 32];
        let identity = || {
            build_cli_identity_for_provider(
                Provider::Pi,
                &BTreeMap::new(),
                &home,
                None,
                None,
                "bwrap",
                &salt,
                Some(path_dir.as_os_str()),
            )
        };
        assert!(identity().is_none(), "no auth.json means no account");

        let auth = home.join(".pi/agent/auth.json");
        fs::write(&auth, "{\"token\":\"one\"}").unwrap();
        let first = identity().expect("identity with auth file");
        assert!(first.account.starts_with("pi:"));
        assert!(first.executable.contains("1.2.3"), "{}", first.executable);

        fs::write(&auth, "{\"token\":\"one\",\"refreshed\":true}").unwrap();
        let second = identity().unwrap();
        assert_ne!(second.account, first.account);
        assert_eq!(second.executable, first.executable);

        fs::write(home.join(".pi/agent/install/current-version"), "2.0.0\n").unwrap();
        let third = identity().unwrap();
        assert_ne!(third.executable, second.executable);
        assert!(third.executable.contains("2.0.0"));
        assert_eq!(third.account, second.account);
    }

    #[test]
    fn pi_auth_line_texts() {
        let list = crate::loops::free_check::parse_model_list(
            Provider::Pi,
            include_str!("../../tests/fixtures/loop/free_pi_models.txt"),
        );
        let outcome = ProviderFreeOutcome {
            provider: Provider::Pi,
            account_ok: Ok(()),
            models: list,
            list_known: true,
            claude_status: None,
            pi_accounts: BTreeMap::new(),
        };
        let install = Ok(PiInstall {
            agent_dir: PathBuf::from("/home/u/.pi/agent"),
            version: "1.2.3".to_string(),
        });
        assert_eq!(
            pi_auth_line(Some(&outcome), &install),
            "pi:       34 modelo(s) de opencode-go (pi --list-models)"
        );

        let empty = ProviderFreeOutcome {
            models: Vec::new(),
            list_known: true,
            ..outcome.clone()
        };
        assert_eq!(
            pi_auth_line(Some(&empty), &install),
            "pi:       nenhum provedor com credencial (rode 'tchelvis loop auth login pi <provedor>')"
        );

        let bad = Err(crate::loops::sandbox::PI_UNRECOGNIZED.to_string());
        assert_eq!(
            pi_auth_line(Some(&outcome), &bad),
            format!("pi:       {}", crate::loops::sandbox::PI_UNRECOGNIZED)
        );
    }

    #[test]
    fn auth_login_pi_requires_provider() {
        let err = |res: Result<Vec<String>, LoopError>| res.unwrap_err().message.clone();

        assert_eq!(
            err(login_argv("pi", None)),
            "informe o provedor: tchelvis loop auth login pi <provedor>"
        );
        assert!(err(login_argv("pi", Some("Bad Name"))).contains("provedor inválido"));
        let ok = |res: Result<Vec<String>, LoopError>| res.map_err(|e| e.message).unwrap();
        assert_eq!(
            ok(login_argv("pi", Some("opencode-go"))),
            vec!["pi", "auth", "login", "opencode-go"]
        );
        assert_eq!(
            ok(login_argv("claude", None)),
            vec!["claude", "auth", "login"]
        );
        assert_eq!(
            ok(login_argv("opencode", None)),
            vec!["opencode", "auth", "login"]
        );
        assert!(err(login_argv("nope", None)).contains("CLI desconhecido 'nope'"));
        assert!(err(login_argv("nope", None)).contains("claude, agy, opencode ou pi"));
    }

    #[test]
    fn check_warns_pi_credentials_and_fails_unrecognized_install() {
        let stage = |provider: Provider| crate::loops::workflow::Stage {
            id: "s1".to_string(),
            role: "worker".to_string(),
            provider: Some(provider),
            model: Some("opencode-go/glm-5.3".to_string()),
            command: None,
            timeout_secs: None,
            max_output_bytes: None,
            max_turns: None,
            max_tokens: None,
            max_cost_usd: None,
            gate_retries: 0,
            checks: Vec::new(),
            gate_mode: crate::loops::workflow::GateMode::FailFast,
            expect_fail: false,
            reads: Vec::new(),
            writes: Some("out.md".to_string()),
            edits: false,
            next: None,
            verdict_gate: false,
            on_pass: None,
            on_retry: None,
            on_fail: None,
            on_escalate: None,
            when: None,
            fallback: Vec::new(),
            escalate: Vec::new(),
            heavy: false,
            diff_only: false,
            autofix: Default::default(),
        };
        let wf = |provider: Provider| crate::loops::workflow::Workflow {
            name: "wf".to_string(),
            description: String::new(),
            max_cycles: 1,
            max_turns: None,
            max_tokens: None,
            max_cost_usd: None,
            stage_timeout_secs: 60,
            stall_secs: 60,
            tool_stall_secs: 1200,
            warn_stall_secs: None,
            max_duration_secs: 600,
            commit_on_pass: false,
            smoke_gates: Vec::new(),
            run_smoke: false,
            tool_timeout_cap_secs: None,
            tool_extension_slice_secs: None,
            stage_timeouts: BTreeMap::new(),
            stages: vec![stage(provider)],
        };
        let install = Ok(PiInstall {
            agent_dir: PathBuf::from("/home/u/.pi/agent"),
            version: "1.2.3".to_string(),
        });

        assert_eq!(
            pi_check_notes(&wf(Provider::Pi), &install, "bwrap").unwrap(),
            vec!["aviso: pi: a etapa vê todas as credenciais de ~/.pi/agent/auth.json".to_string()]
        );
        assert!(pi_check_notes(&wf(Provider::Claude), &install, "bwrap")
            .unwrap()
            .is_empty());

        let bad = Err(crate::loops::sandbox::PI_UNRECOGNIZED.to_string());
        assert_eq!(
            pi_check_notes(&wf(Provider::Pi), &bad, "bwrap").unwrap_err(),
            crate::loops::sandbox::PI_UNRECOGNIZED
        );
    }

    #[test]
    fn agy_free_check_respects_state_dir_for_loop_login() {
        let tmp = TempDir::new().unwrap();
        let home = tmp.path().join("home");
        let state = tmp.path().join("state");
        let loop_tok = state
            .join(crate::loops::sandbox::AGY_LOGIN_DIR_REL)
            .join(crate::loops::sandbox::AGY_TOKEN_FILE);
        fs::create_dir_all(loop_tok.parent().unwrap()).unwrap();
        fs::write(&loop_tok, "loop-tok").unwrap();

        let targets = vec![ProbeTarget {
            choice: ModelChoice {
                provider: Provider::Agy,
                model: None,
            },
            stage_ids: vec!["s1".to_string()],
        }];
        let with_state = build_free_checks_for_targets(
            &targets,
            &BTreeMap::new(),
            &home,
            Some(&state),
            None,
            "bwrap",
        );
        assert!(with_state[0].account_ok.is_ok());

        let without_state =
            build_free_checks_for_targets(&targets, &BTreeMap::new(), &home, None, None, "bwrap");
        assert_eq!(
            without_state[0]
                .account_ok
                .as_ref()
                .err()
                .map(String::as_str),
            Some(AGY_ABSENT_REASON)
        );
    }

    #[test]
    fn sandbox_from_config_kinds() {
        let tmp = TempDir::new().unwrap();
        let paths = CockpitPaths {
            home_dir: tmp.path().to_path_buf(),
            config_dir: tmp.path().join("config"),
            data_dir: tmp.path().join("data"),
            state_dir: tmp.path().join("state"),
            runtime_dir: tmp.path().join("state/run"),
        };
        let none = sandbox_from_config(&SandboxConfig::Unsandboxed, &[], &paths, None);
        assert_eq!(none.kind(), "none");
        assert!(none.agy_state_dir().is_none());

        let inherited = sandbox_from_config(&SandboxConfig::Inherited, &[], &paths, None);
        assert_eq!(inherited.kind(), "inherited");

        let bwrap = sandbox_from_config(
            &SandboxConfig::Bwrap {
                home_ro: Vec::new(),
                home_overlay: Vec::new(),
                home_promote: Vec::new(),
                command_network: true,
            },
            &[],
            &paths,
            None,
        );
        assert_eq!(bwrap.kind(), "bwrap");
    }

    #[test]
    fn pi_check_notes_requires_the_managed_install_only_under_bwrap() {
        let stage = crate::loops::workflow::Stage {
            id: "s1".to_string(),
            role: "worker".to_string(),
            provider: Some(Provider::Pi),
            model: Some("opencode-go/glm-5.3".to_string()),
            command: None,
            timeout_secs: None,
            max_output_bytes: None,
            max_turns: None,
            max_tokens: None,
            max_cost_usd: None,
            gate_retries: 0,
            checks: Vec::new(),
            gate_mode: crate::loops::workflow::GateMode::FailFast,
            expect_fail: false,
            reads: Vec::new(),
            writes: Some("out.md".to_string()),
            edits: false,
            next: None,
            verdict_gate: false,
            on_pass: None,
            on_retry: None,
            on_fail: None,
            on_escalate: None,
            when: None,
            fallback: Vec::new(),
            escalate: Vec::new(),
            heavy: false,
            diff_only: false,
            autofix: Default::default(),
        };
        let wf = crate::loops::workflow::Workflow {
            name: "wf".to_string(),
            description: String::new(),
            max_cycles: 1,
            max_turns: None,
            max_tokens: None,
            max_cost_usd: None,
            stage_timeout_secs: 60,
            stall_secs: 60,
            tool_stall_secs: 1200,
            warn_stall_secs: None,
            max_duration_secs: 600,
            commit_on_pass: false,
            smoke_gates: Vec::new(),
            run_smoke: false,
            tool_timeout_cap_secs: None,
            tool_extension_slice_secs: None,
            stage_timeouts: BTreeMap::new(),
            stages: vec![stage],
        };
        let install = Ok(PiInstall {
            agent_dir: PathBuf::from("/home/u/.pi/agent"),
            version: "1.2.3".to_string(),
        });
        let unrecognized = Err(crate::loops::sandbox::PI_UNRECOGNIZED.to_string());
        let warning =
            "aviso: pi: a etapa vê todas as credenciais de ~/.pi/agent/auth.json".to_string();

        assert_eq!(
            pi_check_notes(&wf, &unrecognized, "bwrap").unwrap_err(),
            crate::loops::sandbox::PI_UNRECOGNIZED
        );
        for kind in ["none", "inherited"] {
            assert_eq!(
                pi_check_notes(&wf, &unrecognized, kind).unwrap(),
                vec![warning.clone()],
                "{kind}"
            );
        }
        assert_eq!(
            pi_check_notes(&wf, &install, "bwrap").unwrap(),
            vec![warning]
        );
    }

    #[test]
    fn pi_run_gate_refuses_like_check_but_carries_no_note() {
        let stage = crate::loops::workflow::Stage {
            id: "s1".to_string(),
            role: "worker".to_string(),
            provider: Some(Provider::Pi),
            model: Some("opencode-go/glm-5.3".to_string()),
            command: None,
            timeout_secs: None,
            max_output_bytes: None,
            max_turns: None,
            max_tokens: None,
            max_cost_usd: None,
            gate_retries: 0,
            checks: Vec::new(),
            gate_mode: crate::loops::workflow::GateMode::FailFast,
            expect_fail: false,
            reads: Vec::new(),
            writes: Some("out.md".to_string()),
            edits: false,
            next: None,
            verdict_gate: false,
            on_pass: None,
            on_retry: None,
            on_fail: None,
            on_escalate: None,
            when: None,
            fallback: Vec::new(),
            escalate: Vec::new(),
            heavy: false,
            diff_only: false,
            autofix: Default::default(),
        };
        let wf = crate::loops::workflow::Workflow {
            name: "wf".to_string(),
            description: String::new(),
            max_cycles: 1,
            max_turns: None,
            max_tokens: None,
            max_cost_usd: None,
            stage_timeout_secs: 60,
            stall_secs: 60,
            tool_stall_secs: 1200,
            warn_stall_secs: None,
            max_duration_secs: 600,
            commit_on_pass: false,
            smoke_gates: Vec::new(),
            run_smoke: false,
            tool_timeout_cap_secs: None,
            tool_extension_slice_secs: None,
            stage_timeouts: BTreeMap::new(),
            stages: vec![stage],
        };
        let install = Ok(PiInstall {
            agent_dir: PathBuf::from("/home/u/.pi/agent"),
            version: "1.2.3".to_string(),
        });
        let unrecognized = Err(crate::loops::sandbox::PI_UNRECOGNIZED.to_string());

        assert_eq!(pi_run_gate(&wf, &install, "bwrap"), Ok(()));
        assert_eq!(
            pi_run_gate(&wf, &unrecognized, "bwrap"),
            Err(pi_check_notes(&wf, &unrecognized, "bwrap").unwrap_err())
        );
        for kind in ["inherited", "none"] {
            assert_eq!(pi_run_gate(&wf, &unrecognized, kind), Ok(()), "{kind}");
        }
        assert_eq!(
            pi_check_notes(&wf, &install, "bwrap").unwrap(),
            vec!["aviso: pi: a etapa vê todas as credenciais de ~/.pi/agent/auth.json".to_string()]
        );
    }

    #[test]
    fn check_header_texts() {
        assert_eq!(
            check_header("wf", "bwrap"),
            "Workflow 'wf' válido (sandbox: bwrap)."
        );
        assert_eq!(
            check_header("wf", "inherited"),
            "Workflow 'wf' válido (sandbox: inherited)."
        );
        assert_eq!(
            check_header("wf", "none"),
            "Workflow 'wf' válido (sandbox: none — SEM SANDBOX)."
        );
    }

    #[test]
    fn agy_account_unsandboxed_uses_list_or_file() {
        let tmp = TempDir::new().unwrap();
        let home = tmp.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        let targets = vec![ProbeTarget {
            choice: ModelChoice {
                provider: Provider::Agy,
                model: None,
            },
            stage_ids: vec!["s1".to_string()],
        }];
        let listed = ProviderFreeOutcome {
            provider: Provider::Agy,
            account_ok: Ok(()),
            models: vec!["m1".to_string()],
            list_known: true,
            claude_status: None,
            pi_accounts: BTreeMap::new(),
        };
        let mut outcomes = BTreeMap::new();
        outcomes.insert(Provider::Agy, listed);

        let checks = build_free_checks_for_targets(&targets, &outcomes, &home, None, None, "none");
        assert!(checks[0].account_ok.is_ok(), "{:?}", checks[0].account_ok);

        let checks =
            build_free_checks_for_targets(&targets, &BTreeMap::new(), &home, None, None, "none");
        assert_eq!(
            checks[0].account_ok.as_ref().err(),
            Some(&AGY_ABSENT_REASON_UNSANDBOXED.to_string())
        );

        let checks =
            build_free_checks_for_targets(&targets, &BTreeMap::new(), &home, None, None, "bwrap");
        assert_eq!(
            checks[0].account_ok.as_ref().err(),
            Some(&AGY_ABSENT_REASON.to_string())
        );

        let token = home.join(crate::loops::sandbox::AGY_TOKEN_REL);
        std::fs::create_dir_all(token.parent().unwrap()).unwrap();
        std::fs::write(&token, "tok").unwrap();
        let checks =
            build_free_checks_for_targets(&targets, &BTreeMap::new(), &home, None, None, "none");
        assert!(checks[0].account_ok.is_ok());
    }

    #[test]
    fn auth_header_only_for_none() {
        assert_eq!(
            auth_header("none"),
            Some("modo sem sandbox: os CLIs usam os logins normais do HOME")
        );
        assert_eq!(auth_header("bwrap"), None);
        assert_eq!(auth_header("inherited"), None);
    }

    #[test]
    fn agy_login_argv_by_kind() {
        let login = Path::new("/state/loops/agy-login");
        let target = Path::new("/home/u/.gemini/antigravity-cli");
        let bwrap = Path::new("/usr/bin/bwrap");
        let expected = vec![
            "/usr/bin/bwrap",
            "--dev-bind",
            "/",
            "/",
            "--bind",
            "/state/loops/agy-login",
            "/home/u/.gemini/antigravity-cli",
            "--die-with-parent",
            "--",
            "/usr/bin/env",
            "AGY_CLI_FORCE_FILE_TOKEN_STORAGE=1",
            "agy",
        ];

        assert_eq!(
            agy_login_argv(&SandboxConfig::Unsandboxed, None, login, target)
                .map_err(|e| e.message)
                .unwrap(),
            vec!["agy"]
        );
        for sandbox in [
            SandboxConfig::Bwrap {
                home_ro: vec![],
                home_overlay: vec![],
                home_promote: vec![],
                command_network: true,
            },
            SandboxConfig::Inherited,
        ] {
            assert_eq!(
                agy_login_argv(&sandbox, Some(bwrap), login, target)
                    .map_err(|e| e.message)
                    .unwrap(),
                expected
            );
            let err = match agy_login_argv(&sandbox, None, login, target) {
                Ok(argv) => panic!("bwrap ausente deveria falhar, veio {argv:?}"),
                Err(e) => e,
            };
            assert!(err.message.contains("bubblewrap"), "{}", err.message);
        }
    }

    fn sample_run_state(status: RunStatus) -> RunState {
        RunState {
            schema_version: crate::loops::state::LOOP_STATE_SCHEMA_VERSION,
            run_id: "20261201-150000-abcd".to_string(),
            workflow: "worker-reviewer".to_string(),
            status,
            failure_kind: (status == RunStatus::Paused).then_some(FailureKind::Infra),
            reason: None,
            sandbox: "bwrap".to_string(),
            sandbox_exposures: Vec::new(),
            preflight: Vec::new(),
            current_cycle: 1,
            max_cycles: 2,
            branch: Some("loop/wf-run".to_string()),
            base_commit: None,
            engine_pid: None,
            engine_start_ticks: None,
            caller: None,
            heartbeat_at_ms: 1,
            last_activity_at_ms: 1,
            started_at_ms: 1,
            finished_at_ms: Some(2),
            executions: Vec::new(),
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

    fn sample_registered_loop(run_id: &str) -> LoopRunRecord {
        LoopRunRecord {
            run_id: run_id.to_string(),
            dir: format!("/tmp/loops/{run_id}"),
            workflow: "worker-reviewer-critic".to_string(),
            status: "RUNNING".to_string(),
            caller_terminal: Some("t1".to_string()),
            caller_created_ms: Some(1_000),
            engine_pid: Some(42),
            engine_start_ticks: Some(999),
            orch_run_id: None,
            notify_state: "pending".to_string(),
            created_at_ms: 1_000,
            updated_at_ms: 1_000,
        }
    }

    #[test]
    fn loop_run_refusal_honors_global_and_provider_infra_latches() {
        let tmp = TempDir::new().unwrap();
        let store = OrchStore::open(&tmp.path().join("orch.db")).unwrap();
        let global = PauseLatch {
            scope: "global".to_string(),
            reason: "ENOSPC: no space left on device".to_string(),
            provider: None,
            paused_at_ms: 1_000,
            sample_run_id: Some("r1".to_string()),
        };
        assert!(store.record_infra_pause(&global).unwrap());
        let err = ensure_no_infra_pause(&store, &[]).unwrap_err();
        assert!(err.message.contains("ENOSPC"), "{}", err.message);
        assert!(
            err.message.contains("resume --all-paused"),
            "{}",
            err.message
        );
        store.clear_infra_pauses().unwrap();

        let provider = PauseLatch {
            scope: "provider:claude".to_string(),
            reason: "OAuth token revoked".to_string(),
            provider: Some("claude".to_string()),
            paused_at_ms: 2_000,
            sample_run_id: Some("r2".to_string()),
        };
        store.record_infra_pause(&provider).unwrap();
        // The early global-only check lets a provider latch through...
        ensure_no_infra_pause(&store, &[]).unwrap();
        // ...the workflow-aware check refuses only the matching provider.
        assert!(ensure_no_infra_pause(&store, &[Provider::Claude]).is_err());
        ensure_no_infra_pause(&store, &[Provider::Pi]).unwrap();
    }

    #[test]
    fn resume_all_paused_clears_latches_and_selects_only_paused_runs() {
        let tmp = TempDir::new().unwrap();
        let store = OrchStore::open(&tmp.path().join("orch.db")).unwrap();
        store
            .register_loop(&sample_registered_loop("paused-1"))
            .unwrap();
        store
            .register_loop(&sample_registered_loop("done-1"))
            .unwrap();
        store
            .register_loop(&sample_registered_loop("paused-2"))
            .unwrap();
        store
            .register_loop(&sample_registered_loop("child-1"))
            .unwrap();
        store
            .record_loop_final("paused-1", "PAUSED", 2_000)
            .unwrap();
        store
            .record_loop_final("paused-2", "PAUSED", 2_000)
            .unwrap();
        store.record_loop_final("done-1", "PASS", 2_000).unwrap();
        store
            .set_loop_resumed_from("child-1", "paused-2", 2_100)
            .unwrap();
        store
            .record_infra_pause(&PauseLatch {
                scope: "global".to_string(),
                reason: "bwrap: namespace failed".to_string(),
                provider: None,
                paused_at_ms: 1_000,
                sample_run_id: Some("paused-1".to_string()),
            })
            .unwrap();

        let latches = store.list_infra_pauses().unwrap();
        let (cleared, candidates) = prepare_all_paused_resume(&store, &latches).unwrap();
        assert_eq!(cleared, 1);
        assert_eq!(
            candidates
                .iter()
                .map(|rec| rec.run_id.as_str())
                .collect::<Vec<_>>(),
            vec!["paused-1"]
        );
        assert!(store.list_infra_pauses().unwrap().is_empty());
    }

    #[test]
    fn paused_ticket_final_stays_running_instead_of_failed() {
        use crate::tickets::{TicketRecord, TicketStatus};

        let tmp = TempDir::new().unwrap();
        let store = OrchStore::open(&tmp.path().join("orch.db")).unwrap();
        let ticket = TicketRecord {
            id: "infra/01".to_string(),
            repo_root: "/repo".to_string(),
            feature: "infra".to_string(),
            title: "Infra pause".to_string(),
            status: TicketStatus::Ready,
            blocked_by: vec![],
            files: vec![],
            workflow: Some("worker-reviewer".to_string()),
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
            created_at_ms: 1,
            updated_at_ms: 1,
        };
        store.create_ticket(&ticket).unwrap();
        store
            .link_ticket_loop("infra/01", "run-paused", None, 2)
            .unwrap();
        let mut state = sample_run_state(RunStatus::Paused);
        state.run_id = "run-paused".to_string();

        record_ticket_final(&store, &state);

        let updated = store.get_ticket("infra/01").unwrap().unwrap();
        assert_eq!(updated.status, TicketStatus::Running);
        assert_eq!(updated.last_verdict.as_deref(), Some("PAUSED"));
    }

    #[test]
    fn terminal_ticket_status_survives_loop_finalization() {
        use crate::tickets::{TicketPatch, TicketRecord, TicketStatus};

        let tmp = TempDir::new().unwrap();
        let feature_dir = tmp.path().join(".loops/tickets/infra");
        std::fs::create_dir_all(&feature_dir).unwrap();
        let source = feature_dir.join("03-merged.md");
        std::fs::write(
            &source,
            "---\nid: \"03\"\ntitle: Merged\nstatus: merged\n---\nDone already.\n",
        )
        .unwrap();

        let store = OrchStore::open(&tmp.path().join("orch.db")).unwrap();
        let ticket = TicketRecord {
            id: "infra/03".to_string(),
            repo_root: tmp.path().to_string_lossy().to_string(),
            feature: "infra".to_string(),
            title: "Merged".to_string(),
            status: TicketStatus::Ready,
            blocked_by: vec![],
            files: vec![],
            workflow: Some("worker-reviewer".to_string()),
            gate_cmds: vec![],
            domain: vec![],
            priority: "normal".to_string(),
            source_path: Some(source.to_string_lossy().to_string()),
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
        };
        store.create_ticket(&ticket).unwrap();
        store
            .link_ticket_loop("infra/03", "run-terminal", None, 2)
            .unwrap();
        // The campaign merges the ticket while the loop run is still linked.
        store
            .update_ticket(
                "infra/03",
                &TicketPatch {
                    status: Some(TicketStatus::Merged),
                    ..Default::default()
                },
                3,
            )
            .unwrap();

        for status in [RunStatus::Pass, RunStatus::Error, RunStatus::Cancelled] {
            let mut state = sample_run_state(status);
            state.run_id = "run-terminal".to_string();
            record_ticket_final(&store, &state);

            let db = store.get_ticket("infra/03").unwrap().unwrap();
            assert_eq!(db.status, TicketStatus::Merged);
            let frontmatter = std::fs::read_to_string(&source).unwrap();
            assert!(frontmatter.contains("status: merged"), "{frontmatter}");
            assert!(!frontmatter.contains("status: failed"), "{frontmatter}");
            assert!(
                !frontmatter.contains("status: needs_decision"),
                "{frontmatter}"
            );
        }
    }

    #[test]
    fn ticket_run_injects_feature_shared_context_into_every_stage() {
        use crate::loops::artifacts::{CAMPAIGN_CONTEXT_ARTIFACT, MAX_CAMPAIGN_CONTEXT_BYTES};
        use crate::tickets::{TicketRecord, TicketStatus};

        let tmp = TempDir::new().unwrap();
        let feature_dir = tmp.path().join(".loops/tickets/infra");
        std::fs::create_dir_all(&feature_dir).unwrap();
        std::fs::write(
            feature_dir.join("_common.md"),
            "# Regras da feature\nSempre rode `cargo fmt`.\n",
        )
        .unwrap();
        std::fs::write(
            feature_dir.join("notes.md"),
            "---\nkind: context\nstatus: not-a-status\n---\nNotas compartilhadas.\n",
        )
        .unwrap();
        std::fs::write(
            feature_dir.join("01-task.md"),
            "---\nid: \"01\"\ntitle: Task\nstatus: ready\n---\nDo the task.\n",
        )
        .unwrap();

        let ticket = TicketRecord {
            id: "infra/01".to_string(),
            repo_root: tmp.path().to_string_lossy().to_string(),
            feature: "infra".to_string(),
            title: "Task".to_string(),
            status: TicketStatus::Ready,
            blocked_by: vec![],
            files: vec![],
            workflow: Some("worker-reviewer".to_string()),
            gate_cmds: vec![],
            domain: vec![],
            priority: "normal".to_string(),
            source_path: Some(feature_dir.join("01-task.md").to_string_lossy().to_string()),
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
        };

        let run_dir = tmp.path().join("runs/r-context");
        std::fs::create_dir_all(&run_dir).unwrap();
        assert!(write_campaign_context(&run_dir, &ticket).unwrap());

        let rendered = std::fs::read_to_string(run_dir.join(CAMPAIGN_CONTEXT_ARTIFACT)).unwrap();
        assert!(rendered.contains("Sempre rode `cargo fmt`"), "{rendered}");
        assert!(rendered.contains("Notas compartilhadas"), "{rendered}");
        assert!(!rendered.contains("Do the task"), "{rendered}");
        assert!(rendered.len() <= MAX_CAMPAIGN_CONTEXT_BYTES);

        // The engine treats it as a run-level read injected into every stage.
        let reads = crate::loops::engine::run_level_reads(&run_dir);
        assert!(reads
            .iter()
            .any(|(name, path)| name == CAMPAIGN_CONTEXT_ARTIFACT && path.is_file()));
    }

    #[test]
    fn resume_relinks_the_ticket_from_the_paused_parent_to_the_child() {
        use crate::tickets::{TicketRecord, TicketStatus};

        let tmp = TempDir::new().unwrap();
        let store = OrchStore::open(&tmp.path().join("orch.db")).unwrap();
        let ticket = TicketRecord {
            id: "infra/02".to_string(),
            repo_root: "/repo".to_string(),
            feature: "infra".to_string(),
            title: "Relink".to_string(),
            status: TicketStatus::Ready,
            blocked_by: vec![],
            files: vec![],
            workflow: Some("worker-reviewer".to_string()),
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
            created_at_ms: 1,
            updated_at_ms: 1,
        };
        store.create_ticket(&ticket).unwrap();
        store
            .link_ticket_loop("infra/02", "paused-parent", None, 2)
            .unwrap();

        relink_resumed_ticket(&store, "paused-parent", "child-run", "/ws/child", 3);

        assert!(store
            .ticket_id_for_loop_run("paused-parent")
            .unwrap()
            .is_none());
        assert_eq!(
            store
                .ticket_id_for_loop_run("child-run")
                .unwrap()
                .as_deref(),
            Some("infra/02")
        );
        let updated = store.get_ticket("infra/02").unwrap().unwrap();
        assert_eq!(updated.status, TicketStatus::Running);
        assert_eq!(updated.active_loop_run_id.as_deref(), Some("child-run"));
        assert_eq!(updated.worktree_path.as_deref(), Some("/ws/child"));
    }

    #[test]
    fn prepare_all_paused_resume_clears_latches_even_without_paused_runs() {
        let tmp = TempDir::new().unwrap();
        let store = OrchStore::open(&tmp.path().join("orch.db")).unwrap();
        store
            .record_infra_pause(&PauseLatch {
                scope: "global".to_string(),
                reason: "ENOSPC".to_string(),
                provider: None,
                paused_at_ms: 1_000,
                sample_run_id: Some("gone".to_string()),
            })
            .unwrap();

        let latches = store.list_infra_pauses().unwrap();
        let (cleared, candidates) = prepare_all_paused_resume(&store, &latches).unwrap();
        assert_eq!(cleared, 1);
        assert!(candidates.is_empty());
        assert!(store.list_infra_pauses().unwrap().is_empty());
    }

    #[test]
    fn all_paused_preflight_covers_provider_latches_without_paused_runs() {
        let provider = PauseLatch {
            scope: "provider:claude".to_string(),
            reason: "OAuth token revoked".to_string(),
            provider: Some("claude".to_string()),
            paused_at_ms: 1_000,
            sample_run_id: Some("gone".to_string()),
        };
        let global = PauseLatch {
            scope: "global".to_string(),
            reason: "ENOSPC".to_string(),
            provider: None,
            paused_at_ms: 1_000,
            sample_run_id: Some("gone".to_string()),
        };
        let targets = latch_probe_targets(&[provider, global]);
        assert_eq!(targets.len(), 1);
        assert_eq!(targets[0].choice.provider, Provider::Claude);
        assert_eq!(targets[0].choice.model, None);

        // A latch that was not part of the preflight stays active instead of being cleared blind.
        let tmp = TempDir::new().unwrap();
        let store = OrchStore::open(&tmp.path().join("orch.db")).unwrap();
        store
            .record_infra_pause(&PauseLatch {
                scope: "provider:agy".to_string(),
                reason: "nova pausa".to_string(),
                provider: Some("agy".to_string()),
                paused_at_ms: 2_000,
                sample_run_id: Some("run-late".to_string()),
            })
            .unwrap();
        let (cleared, _) = prepare_all_paused_resume(&store, &[]).unwrap();
        assert_eq!(cleared, 0);
        assert_eq!(store.list_infra_pauses().unwrap().len(), 1);
    }

    #[test]
    fn reading_a_final_run_from_the_caller_records_and_acks_the_notice() {
        let tmp = TempDir::new().unwrap();
        let store = OrchStore::open(&tmp.path().join("orch.db")).unwrap();
        store.register_loop(&sample_registered_loop("r1")).unwrap();

        assert!(ack_read_notice(&store, "r1", RunStatus::Pass, "t1", 5_000).unwrap());

        let rec = store.get_loop("r1").unwrap().unwrap();
        assert_eq!(rec.status, "PASS");
        assert_eq!(rec.notify_state, "acknowledged");
        let msgs = store.list_messages_for_run("loop_r1").unwrap();
        assert_eq!(msgs.len(), 1);
        assert_eq!(
            msgs[0].pointer_state,
            crate::orch::PointerState::Acknowledged
        );
        assert!(store
            .pending_pointer_targets(10_000_000)
            .unwrap()
            .is_empty());
        // A later watcher pass has nothing to record.
        assert!(store
            .record_loop_final("r1", "PASS", 6_000)
            .unwrap()
            .is_none());
    }

    #[test]
    fn reading_from_another_terminal_or_while_running_changes_nothing() {
        let tmp = TempDir::new().unwrap();
        let store = OrchStore::open(&tmp.path().join("orch.db")).unwrap();
        store.register_loop(&sample_registered_loop("r2")).unwrap();
        store.register_loop(&sample_registered_loop("r3")).unwrap();

        assert!(!ack_read_notice(&store, "r2", RunStatus::Pass, "t9", 5_000).unwrap());
        assert!(store.list_messages_for_run("loop_r2").unwrap().is_empty());

        // The watcher records it later, so the real caller still gets the notice.
        assert!(store
            .record_loop_final("r2", "PASS", 6_000)
            .unwrap()
            .is_some());
        let msgs = store.list_messages_for_run("loop_r2").unwrap();
        assert_eq!(msgs[0].pointer_state, crate::orch::PointerState::Pending);
        let targets = store
            .pending_pointer_targets(6_000 + crate::orch::store::LOOP_NOTIFY_GRACE_MS + 1)
            .unwrap();
        assert!(targets.iter().any(|t| t.run_id == "loop_r2"));

        assert!(!ack_read_notice(&store, "r3", RunStatus::Running, "t1", 5_000).unwrap());
        assert_eq!(store.get_loop("r3").unwrap().unwrap().status, "RUNNING");

        assert!(!ack_read_notice(&store, "unknown", RunStatus::Pass, "t1", 5_000).unwrap());
    }

    #[test]
    fn reading_after_the_watcher_still_acks() {
        let tmp = TempDir::new().unwrap();
        let store = OrchStore::open(&tmp.path().join("orch.db")).unwrap();
        store.register_loop(&sample_registered_loop("r4")).unwrap();
        store.record_loop_final("r4", "ESCALATE", 2_000).unwrap();
        store
            .mark_pointer_delivered("t1", "loop_r4", 2_500)
            .unwrap();

        assert!(ack_read_notice(&store, "r4", RunStatus::Escalate, "t1", 3_000).unwrap());
        let msgs = store.list_messages_for_run("loop_r4").unwrap();
        assert_eq!(
            msgs[0].pointer_state,
            crate::orch::PointerState::Acknowledged
        );
    }

    #[test]
    fn ack_read_notice_and_cmd_watch_ack_warnings_while_loop_is_running() {
        let tmp = TempDir::new().unwrap();
        let store = OrchStore::open(&tmp.path().join("orch.db")).unwrap();
        store
            .register_loop(&sample_registered_loop("r-warn"))
            .unwrap();
        store
            .record_loop_warning(
                "r-warn",
                "msg_loop_warn_r-warn_1000",
                "t1",
                "etapa silenciosa",
                2_000,
            )
            .unwrap();

        // While the loop is still RUNNING, reading from a different caller changes nothing.
        assert!(!ack_read_notice(&store, "r-warn", RunStatus::Running, "t9", 3_000).unwrap());
        let msgs = store.list_messages_for_run("loop_r-warn").unwrap();
        assert_eq!(msgs[0].pointer_state, crate::orch::PointerState::Pending);

        // The matching caller auto-cancels the warning while the run stays RUNNING.
        assert!(ack_read_notice(&store, "r-warn", RunStatus::Running, "t1", 3_001).unwrap());
        let msgs = store.list_messages_for_run("loop_r-warn").unwrap();
        assert_eq!(
            msgs[0].pointer_state,
            crate::orch::PointerState::Acknowledged
        );
        assert_eq!(store.get_loop("r-warn").unwrap().unwrap().status, "RUNNING");
        // A subsequent read has nothing left to acknowledge.
        assert!(!ack_read_notice(&store, "r-warn", RunStatus::Running, "t1", 3_002).unwrap());
    }

    #[test]
    fn load_roles_for_workflow_skips_command_stages() {
        use crate::loops::workflow::Stage;

        let tmp = TempDir::new().unwrap();
        let paths = CockpitPaths {
            home_dir: tmp.path().to_path_buf(),
            config_dir: tmp.path().join("config"),
            data_dir: tmp.path().join("data"),
            state_dir: tmp.path().join("state"),
            runtime_dir: tmp.path().join("runtime"),
        };
        let wf = Workflow {
            name: "cmd-wf".to_string(),
            description: "desc".to_string(),
            max_cycles: 3,
            max_turns: None,
            max_tokens: None,
            max_cost_usd: None,
            stage_timeout_secs: 60,
            stall_secs: 60,
            tool_stall_secs: 1200,
            warn_stall_secs: None,
            max_duration_secs: 300,
            commit_on_pass: false,
            smoke_gates: Vec::new(),
            run_smoke: false,
            tool_timeout_cap_secs: None,
            tool_extension_slice_secs: None,
            stage_timeouts: BTreeMap::new(),
            stages: vec![
                Stage {
                    id: "implement".to_string(),
                    role: "worker".to_string(),
                    command: None,
                    timeout_secs: None,
                    max_output_bytes: None,
                    max_turns: None,
                    max_tokens: None,
                    max_cost_usd: None,
                    gate_retries: 0,
                    checks: Vec::new(),
                    gate_mode: crate::loops::workflow::GateMode::FailFast,
                    expect_fail: false,
                    provider: Some(Provider::Claude),
                    model: Some("sonnet".to_string()),
                    reads: Vec::new(),
                    writes: None,
                    edits: true,
                    next: Some("gate".to_string()),
                    verdict_gate: false,
                    on_pass: None,
                    on_retry: None,
                    on_fail: None,
                    on_escalate: None,
                    when: None,
                    fallback: Vec::new(),
                    escalate: Vec::new(),
                    heavy: false,
                    diff_only: false,
                    autofix: Default::default(),
                },
                Stage {
                    id: "gate".to_string(),
                    role: String::new(),
                    command: Some("cargo test".to_string()),
                    timeout_secs: Some(300),
                    max_output_bytes: None,
                    max_turns: None,
                    max_tokens: None,
                    max_cost_usd: None,
                    gate_retries: 0,
                    checks: Vec::new(),
                    gate_mode: crate::loops::workflow::GateMode::FailFast,
                    expect_fail: false,
                    provider: None,
                    model: None,
                    reads: Vec::new(),
                    writes: Some("gate.log".to_string()),
                    edits: false,
                    next: None,
                    verdict_gate: false,
                    on_pass: Some("done".to_string()),
                    on_retry: None,
                    on_fail: Some("implement".to_string()),
                    on_escalate: None,
                    when: None,
                    fallback: Vec::new(),
                    escalate: Vec::new(),
                    heavy: false,
                    diff_only: false,
                    autofix: Default::default(),
                },
            ],
        };
        let roles = load_roles_for_workflow(&wf, None, &paths).unwrap();
        assert!(roles.contains_key("worker"));
        assert_eq!(roles.len(), 1);
    }

    #[test]
    fn workflow_uses_provider_checks_fallback_and_escalate_and_skips_command() {
        use crate::loops::models::CycleEscalation;
        use crate::loops::workflow::Stage;

        let wf = Workflow {
            name: "fb-esc-wf".to_string(),
            description: "desc".to_string(),
            max_cycles: 3,
            max_turns: None,
            max_tokens: None,
            max_cost_usd: None,
            stage_timeout_secs: 60,
            stall_secs: 60,
            tool_stall_secs: 1200,
            warn_stall_secs: None,
            max_duration_secs: 300,
            commit_on_pass: false,
            smoke_gates: Vec::new(),
            run_smoke: false,
            tool_timeout_cap_secs: None,
            tool_extension_slice_secs: None,
            stage_timeouts: BTreeMap::new(),
            stages: vec![
                Stage {
                    id: "implement".to_string(),
                    role: "worker".to_string(),
                    command: None,
                    timeout_secs: None,
                    max_output_bytes: None,
                    max_turns: None,
                    max_tokens: None,
                    max_cost_usd: None,
                    gate_retries: 0,
                    checks: Vec::new(),
                    gate_mode: crate::loops::workflow::GateMode::FailFast,
                    expect_fail: false,
                    provider: Some(Provider::Claude),
                    model: Some("haiku".to_string()),
                    reads: Vec::new(),
                    writes: None,
                    edits: true,
                    next: Some("gate".to_string()),
                    verdict_gate: false,
                    on_pass: None,
                    on_retry: None,
                    on_fail: None,
                    on_escalate: None,
                    when: None,
                    fallback: vec![ModelChoice {
                        provider: Provider::Opencode,
                        model: Some("zai/glm-5.3-flash".to_string()),
                    }],
                    escalate: vec![CycleEscalation {
                        from_cycle: 2,
                        choice: ModelChoice {
                            provider: Provider::Pi,
                            model: Some("zai/glm-5".to_string()),
                        },
                    }],
                    heavy: false,
                    diff_only: false,
                    autofix: Default::default(),
                },
                Stage {
                    id: "gate".to_string(),
                    role: String::new(),
                    command: Some("cargo test".to_string()),
                    timeout_secs: Some(300),
                    max_output_bytes: None,
                    max_turns: None,
                    max_tokens: None,
                    max_cost_usd: None,
                    gate_retries: 0,
                    checks: Vec::new(),
                    gate_mode: crate::loops::workflow::GateMode::FailFast,
                    expect_fail: false,
                    provider: None,
                    model: None,
                    reads: Vec::new(),
                    writes: None,
                    edits: false,
                    next: None,
                    verdict_gate: false,
                    on_pass: Some("done".to_string()),
                    on_retry: None,
                    on_fail: Some("implement".to_string()),
                    on_escalate: None,
                    when: None,
                    fallback: Vec::new(),
                    escalate: Vec::new(),
                    heavy: false,
                    diff_only: false,
                    autofix: Default::default(),
                },
            ],
        };

        assert!(workflow_uses_provider(&wf, Provider::Claude));
        assert!(workflow_uses_provider(&wf, Provider::Opencode));
        assert!(workflow_uses_provider(&wf, Provider::Pi));
        assert!(!workflow_uses_provider(&wf, Provider::Agy));

        let err = pi_run_gate(&wf, &Err("pi ausente".to_string()), "bwrap").unwrap_err();
        assert_eq!(err, "pi ausente");
    }

    fn frozen_for_test(wf: Workflow, expected_build_secs: Option<u64>) -> FrozenRunConfig {
        FrozenRunConfig {
            run_id: "r-test".to_string(),
            workflow: wf,
            roles: BTreeMap::from([("worker".to_string(), "work".to_string())]),
            input_prompt: "fix".to_string(),
            sandbox_kind: "inherited".to_string(),
            sandbox: SandboxConfig::Inherited,
            env_pass: Vec::new(),
            sandbox_exposures: Vec::new(),
            branch: "loop/full-wf-r-test".to_string(),
            base_commit: Some("abc".to_string()),
            caller: None,
            model_sources: BTreeMap::new(),
            preflight: Vec::new(),
            evidence_identities: BTreeMap::new(),
            evidence_salt: None,
            workspace: FrozenWorkspaceMeta {
                main_git_dir: PathBuf::from("/tmp/repo/.git"),
                workspace_path: PathBuf::from("/tmp/ws"),
                index_file: PathBuf::from("/tmp/idx"),
                branch: "loop/full-wf-r-test".to_string(),
                base_commit: "abc".to_string(),
                base_tree: "def".to_string(),
                base_gitlinks: BTreeMap::new(),
                disabled_filters: Vec::new(),
                lfs_enabled: false,
                cache_paths: Vec::new(),
            },
            path: None,
            execution_mode: ExecutionMode::Interactive,
            warn_before_timeout_secs: 120,
            warn_stall_secs: 0,
            expected_build_secs,
            start_cycle: None,
            start_stage: None,
            resumed_from: None,
            parent_branch: None,
            allowed_files: Vec::new(),
            scope_ignore: Vec::new(),
            domain_skills: BTreeMap::new(),
            build_cache: None,
            build_cache_project_id: None,
            project_caches: None,
            project_id: None,
            retention: RetentionConfig::default(),
            max_heavy: DEFAULT_MAX_HEAVY,
            inherited_caches: false,
            routing_notices: Vec::new(),
            sticky_stages: Vec::new(),
            force_start_stage: false,
            rejected_trees: Vec::new(),
            had_prior_retry: false,
            critic_sensitive_paths: Vec::new(),
        }
    }

    #[test]
    fn ticket_expected_build_widens_the_frozen_effective_cap() {
        let md = "---\nid: \"05\"\ntitle: t\nstatus: ready\nexpected_build: \"1h\"\n---\nbody\n";
        let expected = crate::tickets::markdown::parse_ticket_markdown(md)
            .expect("valid ticket frontmatter")
            .frontmatter
            .expected_build_secs;
        assert_eq!(expected, Some(3600));

        let frozen = frozen_for_test(test_workflow_for_resume(), expected);
        assert_eq!(frozen.expected_build_secs, Some(3600));
        let effective = frozen
            .workflow
            .effective_stage_timeouts("implement", frozen.expected_build_secs);
        assert_eq!(effective.tool_timeout_cap_secs, 3600);
        assert!(effective.max_duration_secs >= 3600);
    }

    #[test]
    fn interactive_support_is_validated_before_any_run() {
        let mut wf = test_workflow_for_resume();
        wf.stages[1].provider = Some(Provider::Pi);
        wf.stages[1].model = Some("opencode-go/glm-5.3".to_string());

        let mut probed = Vec::new();
        let err = ensure_interactive_support_with(&wf, |provider| {
            probed.push(provider);
            if provider == Provider::Pi {
                bail!("'pi' não expõe '--mode rpc'");
            }
            Ok(())
        })
        .expect_err("unsupported provider must fail before spending tokens");

        assert_eq!(probed.len(), 2, "{probed:?}");
        assert!(probed.contains(&Provider::Claude));
        assert!(probed.contains(&Provider::Pi));
        let text = format!("{err:#}");
        assert!(text.contains("pi"), "{text}");
        assert!(text.contains("modo interativo"), "{text}");
    }

    #[test]
    fn interactive_support_covers_fallback_and_escalate_providers() {
        let mut wf = test_workflow_for_resume();
        wf.stages[0].provider = Some(Provider::Claude);
        wf.stages[0].fallback = vec![ModelChoice {
            provider: Provider::Agy,
            model: None,
        }];
        wf.stages[0].escalate = vec![crate::loops::models::CycleEscalation {
            from_cycle: 2,
            choice: ModelChoice {
                provider: Provider::Pi,
                model: Some("opencode-go/glm-5.3".to_string()),
            },
        }];

        let mut probed = Vec::new();
        ensure_interactive_support_with(&wf, |provider| {
            probed.push(provider);
            Ok(())
        })
        .expect("all providers are supported");

        assert_eq!(
            probed,
            vec![Provider::Claude, Provider::Agy, Provider::Pi],
            "fallback and escalate providers must be validated too"
        );
    }

    #[test]
    fn frozen_run_config_roundtrips_command_fallback_escalate_and_timeout() {
        use crate::loops::models::CycleEscalation;
        use crate::loops::workflow::Stage;

        let wf = Workflow {
            name: "full-wf".to_string(),
            description: "desc".to_string(),
            max_cycles: 3,
            max_turns: None,
            max_tokens: None,
            max_cost_usd: None,
            stage_timeout_secs: 60,
            stall_secs: 60,
            tool_stall_secs: 1200,
            warn_stall_secs: None,
            max_duration_secs: 300,
            commit_on_pass: false,
            smoke_gates: Vec::new(),
            run_smoke: false,
            tool_timeout_cap_secs: None,
            tool_extension_slice_secs: None,
            stage_timeouts: BTreeMap::new(),
            stages: vec![
                Stage {
                    id: "implement".to_string(),
                    role: "worker".to_string(),
                    command: None,
                    timeout_secs: Some(900),
                    max_output_bytes: None,
                    max_turns: None,
                    max_tokens: None,
                    max_cost_usd: None,
                    gate_retries: 0,
                    checks: Vec::new(),
                    gate_mode: crate::loops::workflow::GateMode::FailFast,
                    expect_fail: false,
                    provider: Some(Provider::Claude),
                    model: Some("haiku".to_string()),
                    reads: Vec::new(),
                    writes: None,
                    edits: true,
                    next: Some("gate".to_string()),
                    verdict_gate: false,
                    on_pass: None,
                    on_retry: None,
                    on_fail: None,
                    on_escalate: None,
                    when: None,
                    fallback: vec![ModelChoice {
                        provider: Provider::Agy,
                        model: Some("gemini-test".to_string()),
                    }],
                    escalate: vec![CycleEscalation {
                        from_cycle: 2,
                        choice: ModelChoice {
                            provider: Provider::Claude,
                            model: Some("sonnet".to_string()),
                        },
                    }],
                    heavy: false,
                    diff_only: false,
                    autofix: Default::default(),
                },
                Stage {
                    id: "gate".to_string(),
                    role: String::new(),
                    command: Some("cargo test".to_string()),
                    timeout_secs: Some(1500),
                    max_output_bytes: None,
                    max_turns: None,
                    max_tokens: None,
                    max_cost_usd: None,
                    gate_retries: 0,
                    checks: Vec::new(),
                    gate_mode: crate::loops::workflow::GateMode::FailFast,
                    expect_fail: false,
                    provider: None,
                    model: None,
                    reads: Vec::new(),
                    writes: Some("gate.log".to_string()),
                    edits: false,
                    next: None,
                    verdict_gate: false,
                    on_pass: Some("done".to_string()),
                    on_retry: None,
                    on_fail: Some("implement".to_string()),
                    on_escalate: None,
                    when: None,
                    fallback: Vec::new(),
                    escalate: Vec::new(),
                    heavy: false,
                    diff_only: false,
                    autofix: Default::default(),
                },
            ],
        };

        let frozen = frozen_for_test(wf.clone(), Some(2400));

        let json = serde_json::to_string(&frozen).unwrap();
        let decoded: FrozenRunConfig = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded.workflow, wf);
        assert_eq!(decoded.execution_mode, ExecutionMode::Interactive);
        assert_eq!(decoded.warn_before_timeout_secs, 120);
        assert_eq!(decoded.expected_build_secs, Some(2400));
    }

    #[test]
    fn init_usage_dir_creates_directory_and_gitignore_and_refuses_symlinks() {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path().join("repo");
        fs::create_dir_all(&repo).unwrap();

        let usage_dir = init_usage_dir(&repo)
            .map_err(|e| e.message)
            .expect("init_usage_dir");
        assert!(usage_dir.is_dir());
        assert_eq!(usage_dir, repo.join(".loops/loop-usage"));
        assert_eq!(
            fs::read_to_string(usage_dir.join(".gitignore")).unwrap(),
            "*\n"
        );

        // Symlinked .loops/loop-usage must be rejected
        let sym_repo = tmp.path().join("sym-repo");
        fs::create_dir_all(sym_repo.join(".loops")).unwrap();
        let outside = tmp.path().join("outside");
        fs::create_dir_all(&outside).unwrap();
        std::os::unix::fs::symlink(&outside, sym_repo.join(".loops/loop-usage")).unwrap();
        assert!(init_usage_dir(&sym_repo).is_err());
    }

    #[test]
    fn cmd_clean_removes_run_dir_while_preserving_loop_usage_reports() {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path().join("repo");
        let run_id = "20261201-150000-ab12";
        let run_dir = repo.join(".loops/runs").join(run_id);
        fs::create_dir_all(&run_dir).unwrap();
        fs::write(run_dir.join("report.md"), "report").unwrap();

        let usage_dir = init_usage_dir(&repo)
            .map_err(|e| e.message)
            .expect("init_usage_dir");
        let md_path = usage_dir.join(format!("{run_id}.md"));
        let json_path = usage_dir.join(format!("{run_id}.json"));
        fs::write(&md_path, "# Usage\n").unwrap();
        fs::write(&json_path, "{\"schema_version\":1}\n").unwrap();

        let paths = CockpitPaths {
            home_dir: tmp.path().to_path_buf(),
            config_dir: tmp.path().join("cfg"),
            data_dir: tmp.path().join("data"),
            state_dir: tmp.path().join("state"),
            runtime_dir: tmp.path().join("runtime"),
        };
        fs::create_dir_all(&paths.state_dir).unwrap();
        let store = OrchStore::open(&paths.orch_db_file()).unwrap();
        let mut reg = sample_registered_loop(run_id);
        reg.dir = run_dir.display().to_string();
        store.register_loop(&reg).unwrap();
        store.record_loop_final(run_id, "PASS", 2_000).unwrap();

        cmd_clean(&paths, Some(run_id), true, false)
            .map_err(|e| e.message)
            .expect("cmd_clean");
        assert!(!run_dir.exists(), "run_dir should be removed by clean");
        assert!(md_path.is_file(), "loop-usage .md must be preserved");
        assert!(json_path.is_file(), "loop-usage .json must be preserved");
    }

    fn cli_temp_paths(tmp: &TempDir) -> CockpitPaths {
        let paths = CockpitPaths {
            home_dir: tmp.path().to_path_buf(),
            config_dir: tmp.path().join("cfg"),
            data_dir: tmp.path().join("data"),
            state_dir: tmp.path().join("state"),
            runtime_dir: tmp.path().join("runtime"),
        };
        fs::create_dir_all(&paths.state_dir).unwrap();
        paths
    }

    #[test]
    fn orphan_run_is_listed_measured_and_cleanable_without_its_worktree() {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path().join("repo");
        let run_id = "20261211-210000-orph";
        let run_dir = repo.join(".loops/runs").join(run_id);
        // The origin worktree (and its run directory) is already gone.
        let paths = cli_temp_paths(&tmp);
        let store = OrchStore::open(&paths.orch_db_file()).unwrap();
        let mut reg = sample_registered_loop(run_id);
        reg.dir = run_dir.display().to_string();
        reg.status = "PASS".to_string();
        reg.engine_pid = None;
        store.register_loop(&reg).unwrap();
        store.record_loop_final(run_id, "PASS", 2_000).unwrap();

        let workspace = paths.state_dir.join("loops").join(run_id);
        fs::create_dir_all(workspace.join("workspace/src")).unwrap();
        fs::write(workspace.join("workspace/src/main.rs"), "fn main() {}").unwrap();

        let rec = store.get_loop(run_id).unwrap().unwrap();
        let line = format_run_list_line(&rec);
        assert!(line.contains("órfã"), "{line}");
        assert_eq!(project_root_from_run_dir(&reg.dir), Some(repo.clone()));

        // Both work by run_id through orch.db, with no dependency on a git worktree.
        cmd_du(&paths, true).map_err(|e| e.message).expect("du");
        cmd_clean(&paths, Some(run_id), true, false)
            .map_err(|e| e.message)
            .expect("clean");
        assert!(!workspace.exists(), "orphan workspace should be removed");
        assert!(
            store.get_loop(run_id).unwrap().is_some(),
            "history must remain in orch.db"
        );
    }

    #[test]
    fn merging_a_ticket_with_clean_on_merge_reclaims_the_linked_run_workspace() {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path().join("repo");
        fs::create_dir_all(&repo).unwrap();
        let paths = cli_temp_paths(&tmp);
        fs::create_dir_all(&paths.config_dir).unwrap();
        fs::write(
            paths.config_dir.join("loops.toml"),
            "[retention]\nclean_on_merge = true\n",
        )
        .unwrap();
        let store = OrchStore::open(&paths.orch_db_file()).unwrap();
        let run_id = "20261211-210000-merg";
        let mut reg = sample_registered_loop(run_id);
        reg.dir = repo.join(".loops/runs").join(run_id).display().to_string();
        reg.status = "PASS".to_string();
        reg.engine_pid = None;
        store.register_loop(&reg).unwrap();
        store.record_loop_final(run_id, "PASS", 2_000).unwrap();
        let workspace = paths.state_dir.join("loops").join(run_id);
        fs::create_dir_all(workspace.join("workspace/src")).unwrap();

        let ticket = crate::tickets::TicketRecord {
            id: "feature/14".to_string(),
            repo_root: repo.display().to_string(),
            feature: "feature".to_string(),
            title: "Ticket".to_string(),
            status: crate::tickets::TicketStatus::NeedsDecision,
            blocked_by: Vec::new(),
            files: Vec::new(),
            workflow: None,
            gate_cmds: Vec::new(),
            domain: Vec::new(),
            priority: "normal".to_string(),
            source_path: None,
            content_hash: None,
            briefing_md: String::new(),
            active_loop_run_id: Some(run_id.to_string()),
            last_cycle: None,
            last_stage: None,
            last_verdict: None,
            summary_md: None,
            worktree_path: None,
            created_at_ms: 1,
            updated_at_ms: 1,
        };
        store.create_ticket(&ticket).unwrap();

        crate::tickets::cli::execute_ticket_command(
            crate::tickets::cli::TicketCommands::Update {
                id: ticket.id.clone(),
                title: None,
                status: Some("merged".to_string()),
                blocked_by: None,
                workflow: None,
                summary: None,
                run_id: None,
                write_frontmatter: false,
                json: false,
            },
            &paths,
        )
        .unwrap();

        assert!(
            !workspace.exists(),
            "merged ticket must release its run state"
        );
        assert!(store.get_loop(run_id).unwrap().is_some());
        assert_eq!(
            store.get_ticket(&ticket.id).unwrap().unwrap().status,
            crate::tickets::TicketStatus::Merged
        );
    }

    #[test]
    fn project_size_quota_blocks_dispatch_before_creating_a_run() {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path().join("repo");
        let run_id = "20261211-210000-quot";
        let run_dir = repo.join(".loops/runs").join(run_id);
        let paths = cli_temp_paths(&tmp);
        let store = OrchStore::open(&paths.orch_db_file()).unwrap();
        let mut reg = sample_registered_loop(run_id);
        reg.dir = run_dir.display().to_string();
        reg.status = "PASS".to_string();
        reg.engine_pid = None;
        store.register_loop(&reg).unwrap();
        let state = paths.state_dir.join("loops").join(run_id);
        fs::create_dir_all(state.join("workspace/target")).unwrap();
        fs::write(
            state.join("workspace/target/blob.bin"),
            vec![7u8; 64 * 1024],
        )
        .unwrap();

        let mut retention = RetentionConfig {
            max_project_size_bytes: Some(1024),
            ..Default::default()
        };
        let err = check_project_size_quota(&paths, &retention, &repo, None).unwrap_err();
        assert!(err.message.contains("max_project_size"), "{}", err.message);
        assert!(
            err.message.contains("loop gc"),
            "the refusal points at the recovery command: {}",
            err.message
        );

        retention.max_project_size_bytes = Some(1024 * 1024 * 1024);
        check_project_size_quota(&paths, &retention, &repo, None).expect("under quota");
    }

    #[test]
    fn run_list_is_scoped_to_the_current_project_unless_all_is_used() {
        let tmp = TempDir::new().unwrap();
        let repo_a = tmp.path().join("repo-a");
        let repo_b = tmp.path().join("repo-b");
        fs::create_dir_all(repo_a.join(".loops/runs/run-a")).unwrap();
        fs::create_dir_all(repo_b.join(".loops/runs/run-b")).unwrap();
        let mk = |id: &str, repo: &Path| {
            let mut rec = sample_registered_loop(id);
            rec.dir = repo.join(".loops/runs").join(id).display().to_string();
            rec
        };
        let a = mk("run-a", &repo_a);
        let b = mk("run-b", &repo_b);
        let canonical_a = fs::canonicalize(&repo_a).unwrap();
        assert!(run_belongs_to_repo(&a, &canonical_a));
        assert!(!run_belongs_to_repo(&b, &canonical_a));
        assert!(!format_run_list_line(&a).contains("órfã"));
    }

    #[test]
    fn detached_engine_argv_includes_run_id() {
        let argv = detached_engine_argv("/usr/bin/tchelvis".to_string(), "20261207-220000-ab12");
        assert_eq!(
            argv,
            vec![
                "/usr/bin/tchelvis",
                "loop",
                "engine",
                "20261207-220000-ab12"
            ]
        );
    }

    #[test]
    fn cmd_clean_removes_stuck_running_run_without_state_json_and_marks_error() {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path().join("repo");
        let run_id = "20261207-220000-st01";
        let run_dir = repo.join(".loops/runs").join(run_id);
        fs::create_dir_all(&run_dir).unwrap();
        fs::write(run_dir.join("frozen.json"), "{}").unwrap();

        let paths = CockpitPaths {
            home_dir: tmp.path().to_path_buf(),
            config_dir: tmp.path().join("cfg"),
            data_dir: tmp.path().join("data"),
            state_dir: tmp.path().join("state"),
            runtime_dir: tmp.path().join("runtime"),
        };
        fs::create_dir_all(&paths.state_dir).unwrap();
        let store = OrchStore::open(&paths.orch_db_file()).unwrap();
        let mut reg = sample_registered_loop(run_id);
        reg.dir = run_dir.display().to_string();
        reg.status = "RUNNING".to_string();
        reg.engine_pid = None;
        reg.created_at_ms = unix_now_ms();
        store.register_loop(&reg).unwrap();

        cmd_clean(&paths, Some(run_id), true, false)
            .map_err(|e| e.message)
            .expect("cmd_clean should remove stuck run without state.json");
        assert!(!run_dir.exists(), "stuck run_dir should be removed");

        let updated = store.get_loop(run_id).unwrap().unwrap();
        assert_eq!(updated.status, "ERROR");
    }

    #[test]
    fn cmd_clean_refuses_active_running_run_with_engine_lock() {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path().join("repo");
        let run_id = "20261207-220000-ac01";
        let run_dir = repo.join(".loops/runs").join(run_id);
        fs::create_dir_all(&run_dir).unwrap();
        let _lock =
            FlockGuard::try_lock_exclusive(&run_dir.join("engine.lock")).expect("acquire lock");

        let paths = CockpitPaths {
            home_dir: tmp.path().to_path_buf(),
            config_dir: tmp.path().join("cfg"),
            data_dir: tmp.path().join("data"),
            state_dir: tmp.path().join("state"),
            runtime_dir: tmp.path().join("runtime"),
        };
        fs::create_dir_all(&paths.state_dir).unwrap();
        let store = OrchStore::open(&paths.orch_db_file()).unwrap();
        let mut reg = sample_registered_loop(run_id);
        reg.dir = run_dir.display().to_string();
        reg.status = "RUNNING".to_string();
        reg.engine_pid = None;
        reg.created_at_ms = unix_now_ms();
        store.register_loop(&reg).unwrap();

        let err = cmd_clean(&paths, Some(run_id), true, false).unwrap_err();
        assert!(err.message.contains("está ativa"), "got: {}", err.message);
        assert!(run_dir.exists(), "locked active run_dir must remain");
    }

    #[test]
    fn loop_result_format_remains_five_lines_preserving_context_firewall() {
        let state = crate::loops::state::RunState {
            schema_version: crate::loops::state::LOOP_STATE_SCHEMA_VERSION,
            run_id: "20261201-150000-cd34".to_string(),
            workflow: "wf".to_string(),
            status: crate::loops::state::RunStatus::Pass,
            failure_kind: None,
            reason: None,
            sandbox: "bwrap".to_string(),
            sandbox_exposures: Vec::new(),
            preflight: Vec::new(),
            current_cycle: 1,
            max_cycles: 3,
            branch: Some("loop/wf-20261201-150000-cd34".to_string()),
            base_commit: Some("abc1234".to_string()),
            resumed_from: None,
            engine_pid: None,
            engine_start_ticks: None,
            caller: None,
            heartbeat_at_ms: 2000,
            last_activity_at_ms: 2000,
            started_at_ms: 1000,
            finished_at_ms: Some(2000),
            executions: Vec::new(),
            files: Vec::new(),
            summary: "tudo certo".to_string(),
            active_stage: None,
            routing_notices: Vec::new(),
            rework: Default::default(),
            scope_violation: None,
            rejected_trees: Vec::new(),
        };
        let output = format_result(&state);
        let lines: Vec<&str> = output.lines().collect();
        assert_eq!(lines.len(), 5, "expected 5 lines, got: {output}");
        assert!(!output.contains("loop-usage"));
    }

    #[derive(clap::Parser)]
    struct TestLoopCli {
        #[command(subcommand)]
        cmd: LoopCommands,
    }

    #[test]
    fn cli_parses_watch_with_optional_run_id() {
        use clap::Parser;
        let with_id =
            TestLoopCli::try_parse_from(["loop", "watch", "20261211-210000-wa7c"]).unwrap();
        assert!(matches!(
            with_id.cmd,
            LoopCommands::Watch { run_id: Some(ref id) } if id == "20261211-210000-wa7c"
        ));

        let latest = TestLoopCli::try_parse_from(["loop", "watch"]).unwrap();
        assert!(matches!(latest.cmd, LoopCommands::Watch { run_id: None }));
    }

    #[test]
    fn loop_help_text_calls_the_unit_a_loop_and_keeps_argument_names() {
        use clap::CommandFactory;
        let help_of = |name: &str| {
            let mut cmd = TestLoopCli::command();
            cmd.find_subcommand_mut(name)
                .expect("subcommand exists")
                .render_help()
                .to_string()
        };
        let new_help = help_of("new");
        assert!(new_help.contains("Create a new loop"), "{new_help}");
        let run_help = help_of("run");
        assert!(run_help.contains("Run a multi-agent loop"), "{run_help}");
        assert!(run_help.contains("Loop name"), "{run_help}");
        // The positional argument keeps its name (only help text changes).
        assert!(run_help.contains("[WORKFLOW]"), "{run_help}");
        assert!(help_of("list").contains("List available loops"));
    }

    #[test]
    fn result_cli_parses_json_and_yaml_and_rejects_both() {
        use clap::Parser;
        let json_cmd = TestLoopCli::try_parse_from(["loop", "result", "r1", "--json"]).unwrap();
        assert!(matches!(
            json_cmd.cmd,
            LoopCommands::Result {
                run_id: Some(ref id),
                json: true,
                yaml: false
            } if id == "r1"
        ));

        let yaml_cmd = TestLoopCli::try_parse_from(["loop", "result", "--yaml"]).unwrap();
        assert!(matches!(
            yaml_cmd.cmd,
            LoopCommands::Result {
                run_id: None,
                json: false,
                yaml: true
            }
        ));

        assert!(TestLoopCli::try_parse_from(["loop", "result", "--json", "--yaml"]).is_err());
    }

    #[test]
    fn stats_cli_parses_since_by_and_json() {
        use clap::Parser;
        let def = TestLoopCli::try_parse_from(["loop", "stats"]).unwrap();
        assert!(matches!(
            def.cmd,
            LoopCommands::Stats {
                since: None,
                until: None,
                project: None,
                campaign: None,
                workflow: None,
                model: None,
                status: None,
                failure_kind: None,
                by: StatsGroupByArg::Workflow,
                cost_benefit: false,
                json: false,
                csv: false
            }
        ));

        let filtered = TestLoopCli::try_parse_from([
            "loop",
            "stats",
            "--since",
            "2026-12-01",
            "--until",
            "2026-12-02",
            "--project",
            "alpha",
            "--campaign",
            "camp-1",
            "--workflow",
            "wf",
            "--model",
            "sonnet",
            "--status",
            "PASS",
            "--failure-kind",
            "gate_failed",
            "--by",
            "failure-kind",
            "--csv",
        ])
        .unwrap();
        assert!(matches!(
            filtered.cmd,
            LoopCommands::Stats {
                since: Some(ref since),
                until: Some(ref until),
                project: Some(ref project),
                campaign: Some(ref campaign),
                workflow: Some(ref workflow),
                model: Some(ref model),
                status: Some(ref status),
                failure_kind: Some(ref failure_kind),
                by: StatsGroupByArg::FailureKind,
                cost_benefit: false,
                json: false,
                csv: true,
            } if since == "2026-12-01"
                && until == "2026-12-02"
                && project == "alpha"
                && campaign == "camp-1"
                && workflow == "wf"
                && model == "sonnet"
                && status == "PASS"
                && failure_kind == "gate_failed"
        ));

        for (by, expected) in [
            ("workflow", StatsGroupByArg::Workflow),
            ("provider", StatsGroupByArg::Provider),
            ("model", StatsGroupByArg::Model),
            ("failure_kind", StatsGroupByArg::FailureKind),
            ("failure-kind", StatsGroupByArg::FailureKind),
            ("project", StatsGroupByArg::Project),
            ("campaign", StatsGroupByArg::Campaign),
        ] {
            let parsed = TestLoopCli::try_parse_from(["loop", "stats", "--by", by]).unwrap();
            assert!(matches!(
                parsed.cmd,
                LoopCommands::Stats { by: got, .. } if got == expected
            ));
        }

        let cost_benefit = TestLoopCli::try_parse_from([
            "loop",
            "stats",
            "--cost-benefit",
            "--by",
            "model",
            "--csv",
        ])
        .unwrap();
        assert!(matches!(
            cost_benefit.cmd,
            LoopCommands::Stats {
                by: StatsGroupByArg::Model,
                cost_benefit: true,
                json: false,
                csv: true,
                ..
            }
        ));

        let clean =
            TestLoopCli::try_parse_from(["loop", "clean", "r1", "--purge", "--yes"]).unwrap();
        assert!(matches!(
            clean.cmd,
            LoopCommands::Clean {
                run_id: Some(ref id),
                yes: true,
                purge: true,
            } if id == "r1"
        ));

        let custom = TestLoopCli::try_parse_from([
            "loop",
            "stats",
            "--since",
            "2026-12-01",
            "--by",
            "model",
            "--json",
        ])
        .unwrap();
        assert!(matches!(
            custom.cmd,
            LoopCommands::Stats {
                since: Some(ref s),
                until: None,
                project: None,
                campaign: None,
                workflow: None,
                model: None,
                status: None,
                failure_kind: None,
                by: StatsGroupByArg::Model,
                cost_benefit: false,
                json: true,
                csv: false
            } if s == "2026-12-01"
        ));
    }

    fn test_workflow_for_resume() -> Workflow {
        use crate::loops::workflow::{GateMode, Stage};
        Workflow {
            name: "wf".to_string(),
            description: String::new(),
            max_cycles: 2,
            max_turns: None,
            max_tokens: None,
            max_cost_usd: None,
            stage_timeout_secs: DEFAULT_STAGE_TIMEOUT_SECS,
            stall_secs: DEFAULT_STALL_SECS,
            tool_stall_secs: DEFAULT_TOOL_STALL_SECS,
            warn_stall_secs: None,
            max_duration_secs: DEFAULT_MAX_DURATION_SECS,
            commit_on_pass: false,
            smoke_gates: Vec::new(),
            run_smoke: false,
            tool_timeout_cap_secs: None,
            tool_extension_slice_secs: None,
            stage_timeouts: BTreeMap::new(),
            stages: vec![
                Stage {
                    id: "implement".to_string(),
                    role: "worker".to_string(),
                    provider: Some(Provider::Claude),
                    model: Some("haiku".to_string()),
                    command: None,
                    checks: Vec::new(),
                    gate_mode: GateMode::FailFast,
                    expect_fail: false,
                    timeout_secs: None,
                    max_output_bytes: None,
                    max_turns: None,
                    max_tokens: None,
                    max_cost_usd: None,
                    gate_retries: 0,
                    reads: Vec::new(),
                    writes: None,
                    edits: true,
                    next: Some("review".to_string()),
                    verdict_gate: false,
                    on_pass: None,
                    on_retry: None,
                    on_fail: None,
                    on_escalate: None,
                    when: None,
                    fallback: Vec::new(),
                    escalate: Vec::new(),
                    heavy: false,
                    diff_only: false,
                    autofix: Default::default(),
                },
                Stage {
                    id: "review".to_string(),
                    role: "reviewer".to_string(),
                    provider: Some(Provider::Claude),
                    model: Some("haiku".to_string()),
                    command: None,
                    checks: Vec::new(),
                    gate_mode: GateMode::FailFast,
                    expect_fail: false,
                    timeout_secs: None,
                    max_output_bytes: None,
                    max_turns: None,
                    max_tokens: None,
                    max_cost_usd: None,
                    gate_retries: 0,
                    reads: Vec::new(),
                    writes: None,
                    edits: false,
                    next: None,
                    verdict_gate: true,
                    on_pass: Some("done".to_string()),
                    on_retry: Some("implement".to_string()),
                    on_fail: Some("implement".to_string()),
                    on_escalate: None,
                    when: None,
                    fallback: Vec::new(),
                    escalate: Vec::new(),
                    heavy: false,
                    diff_only: false,
                    autofix: Default::default(),
                },
            ],
        }
    }

    fn test_parent_state(cycle: u32, max_cycles: u32, stage_id: &str, outcome: &str) -> RunState {
        RunState {
            schema_version: crate::loops::state::LOOP_STATE_SCHEMA_VERSION,
            run_id: "r-parent".to_string(),
            workflow: "wf".to_string(),
            status: crate::loops::state::RunStatus::Escalate,
            failure_kind: None,
            reason: Some("parou".to_string()),
            sandbox: "inherited".to_string(),
            sandbox_exposures: Vec::new(),
            preflight: Vec::new(),
            current_cycle: cycle,
            max_cycles,
            branch: Some("loop/wf-r-parent".to_string()),
            base_commit: Some("abc1234".to_string()),
            resumed_from: None,
            engine_pid: None,
            engine_start_ticks: None,
            caller: None,
            heartbeat_at_ms: 2000,
            last_activity_at_ms: 2000,
            started_at_ms: 1000,
            finished_at_ms: Some(2000),
            executions: vec![crate::loops::state::Execution {
                cycle,
                stage_id: stage_id.to_string(),
                role: "reviewer".to_string(),
                provider: Some(Provider::Claude),
                model: Some("haiku".to_string()),
                model_source: None,
                command: None,
                fallback_from: None,
                escalated_from_cycle: None,
                started_at_ms: 1000,
                finished_at_ms: Some(1100),
                duration_ms: 100,
                usage: Usage::default(),
                verdict: None,
                outcome: outcome.to_string(),
                error: None,
                log_file: Some("logs/001.log".to_string()),
                stop: None,
                tool_silence: None,
                gate_retry: None,
                tool_extensions: None,
                confidence: None,
            }],
            files: Vec::new(),
            summary: "resumo".to_string(),
            active_stage: None,
            routing_notices: Vec::new(),
            rework: Default::default(),
            scope_violation: None,
            rejected_trees: Vec::new(),
        }
    }

    #[test]
    fn compute_resume_point_handles_retry_stalled_from_stage_and_bounds() {
        let wf = test_workflow_for_resume();

        // 1. RETRY with cycle exhausted -> advances cycle + follows on_retry
        let state_retry = test_parent_state(1, 1, "review", "RETRY");
        let pt_retry = compute_resume_point(&wf, &state_retry, None, Some(1), None).unwrap();
        assert_eq!(
            pt_retry,
            ResumePoint {
                start_cycle: 2,
                start_stage: "implement".to_string(),
                max_cycles: 2,
            }
        );

        // 2. STALLED mid-cycle -> stays on same cycle and same stage
        let state_stalled = test_parent_state(2, 3, "review", "STALLED");
        let pt_stalled = compute_resume_point(&wf, &state_stalled, None, None, None).unwrap();
        assert_eq!(
            pt_stalled,
            ResumePoint {
                start_cycle: 2,
                start_stage: "review".to_string(),
                max_cycles: 3,
            }
        );

        // 3. --from-stage with exhausted cycle -> advances cycle and uses explicit stage
        let pt_from_stage =
            compute_resume_point(&wf, &state_retry, Some("review"), None, None).unwrap();
        assert_eq!(
            pt_from_stage,
            ResumePoint {
                start_cycle: 2,
                start_stage: "review".to_string(),
                max_cycles: 2,
            }
        );
        assert!(compute_resume_point(&wf, &state_retry, Some("unknown"), None, None).is_err());

        // 4. --extra-cycles exceeding 20 -> rejected
        let state_high = test_parent_state(19, 19, "review", "RETRY");
        assert!(compute_resume_point(&wf, &state_high, None, Some(2), None).is_err());
        assert_eq!(
            compute_resume_point(&wf, &state_high, None, Some(1), None)
                .unwrap()
                .max_cycles,
            20
        );

        // 5. --max-cycles too small (< start_cycle) -> rejected
        assert!(compute_resume_point(&wf, &state_retry, None, None, Some(1)).is_err());
        assert_eq!(
            compute_resume_point(&wf, &state_retry, None, None, Some(4))
                .unwrap()
                .max_cycles,
            4
        );
    }

    #[test]
    fn compute_resume_point_advances_on_skipped_and_routes_escalate_to_on_escalate() {
        let mut wf = test_workflow_for_resume();
        wf.stages[1].on_pass = Some("implement".to_string());
        wf.stages[1].on_escalate = Some("implement".to_string());

        let state_skipped = test_parent_state(1, 2, "review", "SKIPPED");
        let pt = compute_resume_point(&wf, &state_skipped, None, None, None).unwrap();
        assert_eq!(
            pt,
            ResumePoint {
                start_cycle: 1,
                start_stage: "implement".to_string(),
                max_cycles: 2,
            }
        );

        let state_escalated = test_parent_state(1, 2, "review", "ESCALATE");
        let pt = compute_resume_point(&wf, &state_escalated, None, None, None).unwrap();
        assert_eq!(
            pt,
            ResumePoint {
                start_cycle: 1,
                start_stage: "implement".to_string(),
                max_cycles: 2,
            }
        );

        // Without `on_escalate`, ESCALATE keeps the stage unchanged instead of becoming PASS.
        wf.stages[1].on_escalate = None;
        let pt = compute_resume_point(&wf, &state_escalated, None, None, None).unwrap();
        assert_eq!(pt.start_stage, "review");
        assert_eq!(pt.start_cycle, 1);
    }

    #[test]
    fn resume_continuity_carries_sticky_and_force_start_stage() {
        let mut wf = test_workflow_for_resume();
        wf.stages[1].when = Some(crate::loops::workflow::StageCondition {
            on_low_confidence: true,
            ..Default::default()
        });
        let pt = ResumePoint {
            start_cycle: 2,
            start_stage: "review".to_string(),
            max_cycles: 2,
        };

        let mut retry_state = test_parent_state(1, 2, "review", "RETRY");
        let (sticky, force) = resume_continuity(&wf, &retry_state, &pt);
        assert_eq!(sticky, vec!["review".to_string()]);
        assert!(!force);

        retry_state.executions[0].outcome = "PASS".to_string();
        retry_state.executions[0].confidence = Some(crate::loops::verdict::Confidence::Low);
        let (sticky, force) = resume_continuity(&wf, &retry_state, &pt);
        assert!(sticky.is_empty());
        assert!(
            force,
            "low confidence must force the conditional start stage"
        );

        retry_state.executions[0].outcome = "ESCALATE".to_string();
        retry_state.executions[0].confidence = None;
        let (_, force) = resume_continuity(&wf, &retry_state, &pt);
        assert!(force, "ESCALATE must force the conditional start stage");
    }

    struct PreflightTestSandbox {
        path_env: String,
        home_dir: PathBuf,
    }

    impl Sandbox for PreflightTestSandbox {
        fn kind(&self) -> &'static str {
            "fake"
        }

        fn check(&self, _workspace: &Path) -> anyhow::Result<Vec<String>> {
            Ok(Vec::new())
        }

        fn wrap(
            &self,
            argv: &[std::ffi::OsString],
            workspace: &Path,
        ) -> anyhow::Result<crate::loops::sandbox::SandboxedCommand> {
            Ok(crate::loops::sandbox::SandboxedCommand {
                argv: argv.to_vec(),
                env: vec![
                    (
                        std::ffi::OsString::from("PATH"),
                        std::ffi::OsString::from(&self.path_env),
                    ),
                    (
                        std::ffi::OsString::from("HOME"),
                        self.home_dir.as_os_str().to_owned(),
                    ),
                ],
                cwd: workspace.to_path_buf(),
            })
        }
    }

    fn preflight_test_config() -> LoopsConfig {
        LoopsConfig {
            max_concurrent: DEFAULT_MAX_CONCURRENT,
            max_heavy: DEFAULT_MAX_HEAVY,
            auto_approve_in_sandbox: true,
            allow_unsandboxed: false,
            env_pass: Vec::new(),
            sandbox: SandboxConfig::Inherited,
            build_cache: Default::default(),
            retention: RetentionConfig::default(),
            defaults: RoleDefaults::default(),
            preflight: PreflightConfig::default(),
            agy_warning: false,
            warn_before_timeout_secs: DEFAULT_WARN_BEFORE_TIMEOUT_SECS,
            warn_stall_secs: DEFAULT_WARN_STALL_SECS,
            dirty_tree_policy: crate::loops::config::DirtyTreePolicy::default(),
            dirty_tree_ignore: Vec::new(),
            scope_ignore: Vec::new(),
            routing: crate::loops::config::RoutingConfig::default(),
            gate: crate::loops::smoke::GateConfig::default(),
        }
    }

    fn deferred_preflight_workflow(escalation: crate::loops::models::CycleEscalation) -> Workflow {
        use crate::loops::workflow::{GateMode, Stage};
        Workflow {
            name: "deferred-preflight".to_string(),
            description: String::new(),
            max_cycles: 3,
            max_turns: None,
            max_tokens: None,
            max_cost_usd: None,
            stage_timeout_secs: DEFAULT_STAGE_TIMEOUT_SECS,
            stall_secs: DEFAULT_STALL_SECS,
            tool_stall_secs: DEFAULT_TOOL_STALL_SECS,
            warn_stall_secs: None,
            max_duration_secs: DEFAULT_MAX_DURATION_SECS,
            commit_on_pass: false,
            smoke_gates: Vec::new(),
            run_smoke: false,
            tool_timeout_cap_secs: None,
            tool_extension_slice_secs: None,
            stage_timeouts: BTreeMap::new(),
            stages: vec![Stage {
                id: "implement".to_string(),
                role: "worker".to_string(),
                provider: Some(Provider::Claude),
                model: Some("haiku".to_string()),
                command: None,
                checks: Vec::new(),
                gate_mode: GateMode::FailFast,
                expect_fail: false,
                timeout_secs: None,
                max_output_bytes: None,
                max_turns: None,
                max_tokens: None,
                max_cost_usd: None,
                gate_retries: 0,
                reads: Vec::new(),
                writes: None,
                edits: true,
                next: Some("done".to_string()),
                verdict_gate: false,
                on_pass: None,
                on_retry: None,
                on_fail: None,
                on_escalate: None,
                when: None,
                fallback: Vec::new(),
                escalate: vec![escalation],
                heavy: false,
                diff_only: false,
                autofix: Default::default(),
            }],
        }
    }

    #[tokio::test]
    async fn preflight_fails_hard_on_deferred_level1_auth_error_but_skips_level3_probe() {
        use crate::loops::models::CycleEscalation;

        let tmp = TempDir::new().unwrap();
        let home = tmp.path().join("home");
        let bin = tmp.path().join("bin");
        let state = tmp.path().join("state");
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&bin).unwrap();
        fs::create_dir_all(state.join("loops")).unwrap();

        let probe_trace = tmp.path().join("claude-probes.log");
        let claude_script = r#"#!/usr/bin/env sh
if [ "$1" = "auth" ]; then
  printf '%s\n' '{"loggedIn":true,"email":"user@example.com","orgId":"org","orgName":"Org","loginExpiresAt":"2026-12-09T00:00:00Z"}'
else
  printf '%s\n' "$*" >> "__TRACE__"
  printf '%s\n' '{"type":"result","is_error":false,"result":"OK","num_turns":1,"usage":{"input_tokens":1,"output_tokens":1}}'
fi
"#
        .replace("__TRACE__", &probe_trace.display().to_string());
        crate::test_support::write_executable(bin.join("claude"), &claude_script);
        crate::test_support::write_executable(bin.join("opencode"), "#!/usr/bin/env sh\nexit 0\n");

        let orig_path = std::env::var("PATH").unwrap_or_default();
        let sandbox = PreflightTestSandbox {
            path_env: format!("{}:{orig_path}", bin.display()),
            home_dir: home.clone(),
        };
        let paths = CockpitPaths {
            home_dir: home,
            config_dir: tmp.path().join("config"),
            data_dir: tmp.path().join("data"),
            state_dir: state,
            runtime_dir: tmp.path().join("runtime"),
        };
        let cfg = preflight_test_config();

        // A deferred target still gets Level-1 auth checks and fails hard before any run.
        let broken = deferred_preflight_workflow(CycleEscalation {
            from_cycle: 2,
            choice: ModelChoice {
                provider: Provider::Opencode,
                model: Some("opencode-go/paid".to_string()),
            },
        });
        let err = match run_three_level_preflight(
            &paths,
            &cfg,
            &sandbox,
            &broken,
            1,
            None,
            "preflight-deferred-fail",
            None,
            &[],
            false,
        ) {
            Ok(_) => panic!("deferred Level-1 auth failure must abort preflight"),
            Err(err) => err,
        };
        assert!(
            err.message.contains("pré-verificação falhou"),
            "{}",
            err.message
        );
        assert!(err.message.contains("OPENCODE_API_KEY"), "{}", err.message);
        assert!(
            !probe_trace.exists(),
            "no Level-3 probe should run when deferred Level-1 auth is broken"
        );

        // Healthy deferred model without evidence is skipped by Level 3; only required runs.
        let healthy = deferred_preflight_workflow(CycleEscalation {
            from_cycle: 2,
            choice: ModelChoice {
                provider: Provider::Claude,
                model: Some("opus".to_string()),
            },
        });
        let output = match run_three_level_preflight(
            &paths,
            &cfg,
            &sandbox,
            &healthy,
            1,
            None,
            "preflight-deferred-skip",
            None,
            &[],
            false,
        ) {
            Ok(output) => output,
            Err(err) => panic!("healthy deferred preflight failed: {}", err.message),
        };
        assert_eq!(output.preflight_records.len(), 1);
        assert_eq!(output.preflight_records[0].model.as_deref(), Some("haiku"));
        let trace = fs::read_to_string(&probe_trace).unwrap_or_default();
        assert!(
            trace.contains("haiku"),
            "required target should be probed: {trace:?}"
        );
        assert!(
            !trace.contains("opus"),
            "deferred target must not be probed in loop run: {trace:?}"
        );
    }

    #[test]
    fn loop_run_parses_smoke_flag() {
        use clap::Parser;

        let parsed = TestLoopCli::try_parse_from(["loop", "run", "wf", "task", "--smoke"]).unwrap();
        assert!(matches!(parsed.cmd, LoopCommands::Run { smoke: true, .. }));
        let default = TestLoopCli::try_parse_from(["loop", "run", "wf", "task"]).unwrap();
        assert!(matches!(
            default.cmd,
            LoopCommands::Run { smoke: false, .. }
        ));
    }

    #[test]
    fn loop_run_parses_budget_flags_and_failure_kind_from_db_handles_guardrails() {
        use clap::Parser;

        let parsed = TestLoopCli::try_parse_from([
            "loop",
            "run",
            "wf",
            "task",
            "--max-turns",
            "12",
            "--max-tokens",
            "50000",
            "--max-cost-usd",
            "1.25",
        ])
        .unwrap();
        match parsed.cmd {
            LoopCommands::Run {
                max_turns,
                max_tokens,
                max_cost_usd,
                ..
            } => {
                assert_eq!(max_turns, Some(12));
                assert_eq!(max_tokens, Some(50_000));
                assert_eq!(max_cost_usd, Some(1.25));
            }
            other => panic!("unexpected cmd: {other:?}"),
        }

        assert_eq!(
            failure_kind_from_db(Some("no_progress")),
            Some(FailureKind::NoProgress)
        );
        assert_eq!(
            failure_kind_from_db(Some("budget_exceeded")),
            Some(FailureKind::BudgetExceeded)
        );
    }

    #[test]
    fn resume_from_ref_inspect_and_logs_json_cli_parsing() {
        use clap::Parser;

        let run_ref =
            TestLoopCli::try_parse_from(["loop", "run", "wf", "task", "--from-ref", "feature/x"])
                .unwrap();
        assert!(matches!(
            run_ref.cmd,
            LoopCommands::Run {
                workflow: Some(ref w),
                from_ref: Some(ref r),
                from_head: false,
                ..
            } if w == "wf" && r == "feature/x"
        ));
        let run_ticket_only =
            TestLoopCli::try_parse_from(["loop", "run", "--ticket", "ui/01", "--detach"]).unwrap();
        assert!(matches!(
            run_ticket_only.cmd,
            LoopCommands::Run {
                workflow: None,
                ticket: Some(ref t),
                detach: true,
                interactive: false,
                ..
            } if t == "ui/01"
        ));
        let run_interactive =
            TestLoopCli::try_parse_from(["loop", "run", "wf", "task", "--interactive"]).unwrap();
        assert!(matches!(
            run_interactive.cmd,
            LoopCommands::Run {
                interactive: true,
                ..
            }
        ));
        let check_interactive =
            TestLoopCli::try_parse_from(["loop", "check", "wf", "--interactive"]).unwrap();
        assert!(matches!(
            check_interactive.cmd,
            LoopCommands::Check {
                interactive: true,
                ..
            }
        ));
        assert!(TestLoopCli::try_parse_from([
            "loop",
            "run",
            "wf",
            "task",
            "--from-ref",
            "feature/x",
            "--from-head",
        ])
        .is_err());

        let resume_cmd = TestLoopCli::try_parse_from([
            "loop",
            "resume",
            "r-123",
            "--extra-cycles",
            "2",
            "--note",
            "fix test",
            "--from-stage",
            "review",
            "--use",
            "review=claude:sonnet",
            "--detach",
            "--verbose",
        ])
        .unwrap();
        assert!(matches!(
            resume_cmd.cmd,
            LoopCommands::Resume {
                ref run_id,
                extra_cycles: Some(2),
                max_cycles: None,
                note: Some(ref n),
                note_file: None,
                from_stage: Some(ref st),
                detach: true,
                verbose: true,
                ..
            } if run_id.as_deref() == Some("r-123") && n == "fix test" && st == "review"
        ));
        let resume_interactive =
            TestLoopCli::try_parse_from(["loop", "resume", "r-123", "--interactive"]).unwrap();
        assert!(matches!(
            resume_interactive.cmd,
            LoopCommands::Resume {
                interactive: true,
                ..
            }
        ));
        assert!(TestLoopCli::try_parse_from([
            "loop",
            "resume",
            "r-123",
            "--extra-cycles",
            "1",
            "--max-cycles",
            "3",
        ])
        .is_err());
        assert!(TestLoopCli::try_parse_from([
            "loop",
            "resume",
            "r-123",
            "--note",
            "a",
            "--note-file",
            "b.md",
        ])
        .is_err());

        let inspect_cmd =
            TestLoopCli::try_parse_from(["loop", "inspect", "r-1", "--json"]).unwrap();
        assert!(matches!(
            inspect_cmd.cmd,
            LoopCommands::Inspect {
                run_id: Some(ref id),
                json: true,
            } if id == "r-1"
        ));

        let logs_cmd = TestLoopCli::try_parse_from(["loop", "logs", "r-1", "--json"]).unwrap();
        assert!(matches!(
            logs_cmd.cmd,
            LoopCommands::Logs {
                run_id: Some(ref id),
                stage: None,
                json: true,
            } if id == "r-1"
        ));
    }

    fn init_test_paths(root: &Path) -> CockpitPaths {
        CockpitPaths {
            home_dir: root.join("home"),
            config_dir: root.join("config"),
            data_dir: root.join("data"),
            state_dir: root.join("state"),
            runtime_dir: root.join("state/run"),
        }
    }

    #[test]
    fn init_cli_separates_local_and_global() {
        use clap::Parser;
        let default = TestLoopCli::try_parse_from(["loop", "init"]).unwrap();
        assert!(matches!(
            default.cmd,
            LoopCommands::Init {
                local: false,
                global: false
            }
        ));
        let local = TestLoopCli::try_parse_from(["loop", "init", "--local"]).unwrap();
        assert!(matches!(
            local.cmd,
            LoopCommands::Init {
                local: true,
                global: false
            }
        ));
        let global = TestLoopCli::try_parse_from(["loop", "init", "--global"]).unwrap();
        assert!(matches!(
            global.cmd,
            LoopCommands::Init {
                local: false,
                global: true
            }
        ));
        assert!(TestLoopCli::try_parse_from(["loop", "init", "--local", "--global"]).is_err());
    }

    #[test]
    fn init_local_creates_layout_and_preserves_user_files_without_global_config() {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path().join("repo");
        fs::create_dir_all(&repo).unwrap();
        let paths = init_test_paths(tmp.path());

        cmd_init_with(&paths, false, Some(repo.clone()), |_| {
            panic!("local init must not prompt about the global config")
        })
        .unwrap();

        for seg in [
            "loops",
            "workflows",
            "roles",
            "tickets",
            "runs",
            "loop-usage",
        ] {
            assert!(
                repo.join(".loops").join(seg).is_dir(),
                ".loops/{seg} must exist"
            );
        }
        assert_eq!(
            fs::read_to_string(repo.join(".loops/runs/.gitignore")).unwrap(),
            "*\n"
        );
        assert_eq!(
            fs::read_to_string(repo.join(".loops/loop-usage/.gitignore")).unwrap(),
            "*\n"
        );
        for (name, content) in PRESET_WORKFLOWS {
            assert_eq!(
                fs::read_to_string(repo.join(".loops/loops").join(format!("{name}.toml"))).unwrap(),
                *content
            );
        }
        for (name, content) in DEFAULT_ROLES {
            assert_eq!(
                fs::read_to_string(repo.join(".loops/roles").join(format!("{name}.md"))).unwrap(),
                *content
            );
        }
        assert!(
            !paths.config_dir.exists(),
            "local init must not create ~/.config/tchelvis"
        );

        fs::write(repo.join(".loops/loops/worker.toml"), "user workflow\n").unwrap();
        fs::write(repo.join(".loops/roles/worker.md"), "user role\n").unwrap();
        cmd_init_with(&paths, false, Some(repo.clone()), |_| {
            panic!("local init must not prompt about the global config")
        })
        .unwrap();
        assert_eq!(
            fs::read_to_string(repo.join(".loops/loops/worker.toml")).unwrap(),
            "user workflow\n"
        );
        assert_eq!(
            fs::read_to_string(repo.join(".loops/roles/worker.md")).unwrap(),
            "user role\n"
        );
        assert!(!paths.config_dir.exists());
    }

    #[test]
    fn init_local_outside_git_repo_is_a_usage_error_without_global_config() {
        let tmp = TempDir::new().unwrap();
        let paths = init_test_paths(tmp.path());

        let err = cmd_init_with(&paths, false, None, |_| {
            panic!("local init must not prompt about the global config")
        })
        .unwrap_err();
        assert_eq!(err.code, EXIT_USAGE);
        assert!(err.message.contains("repositório git"), "{}", err.message);
        assert!(!paths.config_dir.exists());
    }

    #[test]
    fn init_global_creates_private_config_and_repo_loops() {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path().join("repo");
        fs::create_dir_all(&repo).unwrap();
        let paths = init_test_paths(tmp.path());

        cmd_init_with(&paths, true, Some(repo.clone()), |_| {
            panic!("confirm must not be called when loops.toml does not exist")
        })
        .unwrap();

        let cfg_path = paths.config_dir.join("loops.toml");
        assert_eq!(
            fs::read_to_string(&cfg_path).unwrap(),
            default_loops_toml_template()
        );
        assert_eq!(
            fs::metadata(&cfg_path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        for seg in [
            "loops",
            "workflows",
            "roles",
            "tickets",
            "runs",
            "loop-usage",
        ] {
            assert!(repo.join(".loops").join(seg).is_dir());
        }

        fs::write(&cfg_path, "max_concurrent = 9\n").unwrap();
        cmd_init_with(&paths, true, Some(repo), |_| false).unwrap();
        assert_eq!(
            fs::read_to_string(&cfg_path).unwrap(),
            "max_concurrent = 9\n"
        );
    }

    #[test]
    fn init_global_outside_git_repo_only_creates_config() {
        let tmp = TempDir::new().unwrap();
        let paths = init_test_paths(tmp.path());

        cmd_init_with(&paths, true, None, |_| {
            panic!("confirm must not be called when loops.toml does not exist")
        })
        .unwrap();

        let cfg_path = paths.config_dir.join("loops.toml");
        assert!(cfg_path.is_file());
        assert_eq!(
            fs::metadata(&cfg_path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert!(!tmp.path().join(".loops").exists());
    }

    #[test]
    fn init_loops_config_creates_then_prompts_before_overwriting() {
        let tmp = tempfile::tempdir().unwrap();
        let cfg_path = tmp.path().join("loops.toml");

        // 1. Absent -> creates without calling confirm
        let out1 = init_loops_config_with_confirm(&cfg_path, |_| {
            panic!("confirm must not be called when loops.toml does not exist")
        })
        .unwrap();
        assert_eq!(out1, LoopsConfigInitOutcome::Created);
        assert_eq!(
            fs::read_to_string(&cfg_path).unwrap(),
            default_loops_toml_template()
        );

        // 2. Exists + confirm=false -> keeps user edits
        fs::write(&cfg_path, "max_concurrent = 9\n").unwrap();
        let out2 = init_loops_config_with_confirm(&cfg_path, |_| false).unwrap();
        assert_eq!(out2, LoopsConfigInitOutcome::Kept);
        assert_eq!(
            fs::read_to_string(&cfg_path).unwrap(),
            "max_concurrent = 9\n"
        );

        // 3. Exists + confirm=true -> overwrites with defaults
        let out3 = init_loops_config_with_confirm(&cfg_path, |_| true).unwrap();
        assert_eq!(out3, LoopsConfigInitOutcome::Overwritten);
        assert_eq!(
            fs::read_to_string(&cfg_path).unwrap(),
            default_loops_toml_template()
        );
    }

    #[test]
    fn load_domain_skills_precedence_repo_over_hub_and_global() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let repo = tmp.path().join("repo");

        let repo_skill = repo.join(".agents/skills/rust-perf");
        let hub_skill = home.join(".agent-hub/skills/rust-perf");
        let global_skill = home.join(".agents/skills/rust-perf");
        fs::create_dir_all(&repo_skill).unwrap();
        fs::create_dir_all(&hub_skill).unwrap();
        fs::create_dir_all(&global_skill).unwrap();

        fs::write(repo_skill.join("SKILL.md"), "repo version").unwrap();
        fs::write(hub_skill.join("SKILL.md"), "hub version").unwrap();
        fs::write(global_skill.join("SKILL.md"), "global version").unwrap();

        let loaded = load_domain_skills(&["rust-perf".to_string()], &repo, &home).unwrap();
        assert_eq!(
            loaded.get("domain-rust-perf.md").map(String::as_str),
            Some("repo version")
        );
    }

    #[test]
    fn load_domain_skills_fallback_hub_then_global_and_missing_lists_paths() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let repo = tmp.path().join("repo");
        fs::create_dir_all(&repo).unwrap();

        let hub_a = home.join(".agent-hub/skills/skill-a");
        let global_a = home.join(".agents/skills/skill-a");
        let global_b = home.join(".agents/skills/skill-b");
        fs::create_dir_all(&hub_a).unwrap();
        fs::create_dir_all(&global_a).unwrap();
        fs::create_dir_all(&global_b).unwrap();

        fs::write(hub_a.join("SKILL.md"), "hub skill-a").unwrap();
        fs::write(global_a.join("SKILL.md"), "global skill-a").unwrap();
        fs::write(global_b.join("SKILL.md"), "global skill-b").unwrap();

        let loaded = load_domain_skills(
            &["skill-a".to_string(), "skill-b".to_string()],
            &repo,
            &home,
        )
        .unwrap();
        assert_eq!(
            loaded.get("domain-skill-a.md").map(String::as_str),
            Some("hub skill-a")
        );
        assert_eq!(
            loaded.get("domain-skill-b.md").map(String::as_str),
            Some("global skill-b")
        );

        let missing = load_domain_skills(&["missing-skill".to_string()], &repo, &home).unwrap_err();
        let msg = missing.to_string();
        assert!(
            msg.contains(
                &repo
                    .join(".agents/skills/missing-skill/SKILL.md")
                    .display()
                    .to_string()
            ),
            "missing repo path in error: {msg}"
        );
        assert!(
            msg.contains(
                &home
                    .join(".agent-hub/skills/missing-skill/SKILL.md")
                    .display()
                    .to_string()
            ),
            "missing agent-hub path in error: {msg}"
        );
        assert!(
            msg.contains(
                &home
                    .join(".agents/skills/missing-skill/SKILL.md")
                    .display()
                    .to_string()
            ),
            "missing global path in error: {msg}"
        );
    }

    #[test]
    fn load_domain_skills_follows_repo_symlink_to_agent_hub() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let repo = tmp.path().join("repo");
        let hub = home.join(".agent-hub/skills/godot-shaders");
        let repo_skills = repo.join(".agents/skills");
        fs::create_dir_all(&hub).unwrap();
        fs::create_dir_all(&repo_skills).unwrap();

        fs::write(hub.join("SKILL.md"), "# Godot Shaders\nUse canvas_item.\n").unwrap();
        std::os::unix::fs::symlink(&hub, repo_skills.join("godot-shaders")).unwrap();

        let loaded = load_domain_skills(&["godot-shaders".to_string()], &repo, &home).unwrap();
        assert_eq!(
            loaded.get("domain-godot-shaders.md").map(String::as_str),
            Some("# Godot Shaders\nUse canvas_item.\n")
        );
    }

    #[test]
    fn load_domain_skills_rejects_escapes_and_invalid_tags() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let repo = tmp.path().join("repo");
        let outside = tmp.path().join("outside");
        let repo_skills = repo.join(".agents/skills");
        let home_skills = home.join(".agents/skills");
        fs::create_dir_all(&repo_skills).unwrap();
        fs::create_dir_all(&home_skills).unwrap();
        fs::create_dir_all(&outside).unwrap();

        fs::write(outside.join("SKILL.md"), "secret").unwrap();

        std::os::unix::fs::symlink(&outside, repo_skills.join("escape-repo")).unwrap();
        std::os::unix::fs::symlink(&outside, home_skills.join("escape-home")).unwrap();

        let err_repo = load_domain_skills(&["escape-repo".to_string()], &repo, &home).unwrap_err();
        assert!(
            err_repo.to_string().contains("fora de HOME"),
            "got: {err_repo}"
        );

        let err_home = load_domain_skills(&["escape-home".to_string()], &repo, &home).unwrap_err();
        assert!(
            err_home.to_string().contains("fora de HOME"),
            "got: {err_home}"
        );

        for invalid in ["../etc", "foo/bar", "foo\\bar", ""] {
            let bad_tag = load_domain_skills(&[invalid.to_string()], &repo, &home).unwrap_err();
            assert!(
                bad_tag.to_string().contains("inválida"),
                "expected invalid tag error for '{invalid}', got: {bad_tag}"
            );
        }
    }

    #[test]
    fn loop_run_and_resume_parse_caller_flag() {
        use clap::Parser;

        let run_caller =
            TestLoopCli::try_parse_from(["loop", "run", "wf", "task", "--caller", "25769803802"])
                .unwrap();
        assert!(matches!(
            run_caller.cmd,
            LoopCommands::Run {
                caller: Some(ref c),
                detach: false,
                ..
            } if c == "25769803802"
        ));

        let resume_caller =
            TestLoopCli::try_parse_from(["loop", "resume", "r-123", "--caller", "t1"]).unwrap();
        assert!(matches!(
            resume_caller.cmd,
            LoopCommands::Resume {
                ref run_id,
                caller: Some(ref c),
                detach: false,
                ..
            } if run_id.as_deref() == Some("r-123") && c == "t1"
        ));
        let resume_all_paused =
            TestLoopCli::try_parse_from(["loop", "resume", "--all-paused"]).unwrap();
        assert!(matches!(
            resume_all_paused.cmd,
            LoopCommands::Resume {
                run_id: None,
                all_paused: true,
                ..
            }
        ));
        assert!(TestLoopCli::try_parse_from(["loop", "resume", "r-123", "--all-paused"]).is_err());
        assert!(TestLoopCli::try_parse_from(["loop", "resume"]).is_err());
    }

    #[test]
    fn resolve_loop_caller_source_precedence_and_validation() {
        // Explicit --caller wins over TCHELVIS_CALLER and ambient env.
        assert_eq!(
            resolve_loop_caller_source(Some(" pane-flag "), Some("pane-env"), Some("t1"), false)
                .unwrap(),
            Some(LoopCallerSource::ExplicitFlag("pane-flag".to_string()))
        );

        // TCHELVIS_CALLER works on foreground runs and overrides ambient env.
        assert_eq!(
            resolve_loop_caller_source(None, Some(" 25769803802 "), Some("t1"), false).unwrap(),
            Some(LoopCallerSource::ExplicitEnv("25769803802".to_string()))
        );

        // Foreground without --caller / TCHELVIS_CALLER ignores ambient env (e.g., HC_TERMINAL_ID).
        assert_eq!(
            resolve_loop_caller_source(None, Some("   "), Some("t1"), false).unwrap(),
            None
        );

        // Detached falls back to ambient env when --caller and TCHELVIS_CALLER are absent.
        assert_eq!(
            resolve_loop_caller_source(None, None, Some("t1"), true).unwrap(),
            Some(LoopCallerSource::AmbientEnv("t1".to_string()))
        );

        // Empty --caller is rejected.
        let empty_err = resolve_loop_caller_source(Some("   "), None, None, false).unwrap_err();
        assert!(empty_err.message.contains("--caller"));

        // Detached without any caller source is rejected.
        let detach_err = resolve_loop_caller_source(None, None, None, true).unwrap_err();
        assert!(detach_err.message.contains("--detach"));
    }

    #[test]
    fn remove_tree_forcing_perms_deletes_mode_000_subdirs_and_ignores_missing() {
        let tmp = TempDir::new().unwrap();
        let overlay = tmp.path().join("home-overlay");
        let work_inner = overlay.join("00/work/work");
        fs::create_dir_all(&work_inner).unwrap();
        fs::create_dir_all(overlay.join("00/upper")).unwrap();
        fs::write(overlay.join("00/upper/crate.crate"), "bytes").unwrap();
        // Overlayfs leaves work/work with mode 000.
        fs::set_permissions(&work_inner, fs::Permissions::from_mode(0o000)).unwrap();

        remove_tree_forcing_perms(&overlay).expect("should remove tree with mode-000 dir");
        assert!(!overlay.exists());

        // Missing paths are ignored.
        remove_tree_forcing_perms(&overlay).expect("missing path should return Ok");
    }

    #[test]
    fn cmd_clean_removes_target_overlay_and_preserves_build_cache() {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path().join("repo");
        let run_id = "20261210-150000-bc01";
        let run_dir = repo.join(".loops/runs").join(run_id);
        fs::create_dir_all(&run_dir).unwrap();

        let paths = CockpitPaths {
            home_dir: tmp.path().to_path_buf(),
            config_dir: tmp.path().join("cfg"),
            data_dir: tmp.path().join("data"),
            state_dir: tmp.path().join("state"),
            runtime_dir: tmp.path().join("runtime"),
        };
        let ws_parent = paths.state_dir.join("loops").join(run_id);
        let work_inner = ws_parent.join("target-overlay/work/work");
        fs::create_dir_all(&work_inner).unwrap();
        fs::create_dir_all(ws_parent.join("target-overlay/upper")).unwrap();
        fs::write(ws_parent.join("target-overlay/upper/artifact.rlib"), "bin").unwrap();
        fs::set_permissions(&work_inner, fs::Permissions::from_mode(0o000)).unwrap();

        // Populate a build cache under state_dir/build-cache/<project-id>
        let cache_marker = paths
            .state_dir
            .join("build-cache/my-proj-1234567890ab/generations/g1/target/marker");
        fs::create_dir_all(cache_marker.parent().unwrap()).unwrap();
        fs::write(&cache_marker, "cached").unwrap();

        let store = OrchStore::open(&paths.orch_db_file()).unwrap();
        let mut reg = sample_registered_loop(run_id);
        reg.dir = run_dir.display().to_string();
        reg.status = "PASS".to_string();
        store.register_loop(&reg).unwrap();

        cmd_clean(&paths, Some(run_id), true, false).expect("clean should succeed");
        assert!(!run_dir.exists(), "run_dir should be removed");
        assert!(
            !ws_parent.exists(),
            "run workspace + target-overlay should be removed"
        );
        assert!(
            cache_marker.is_file(),
            "build cache must NOT be removed by loop clean"
        );
    }

    #[test]
    fn clean_without_purge_preserves_history_and_result_reads_it_from_db() {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path().join("repo");
        let run_id = "20261211-120000-hst1";
        let run_dir = repo.join(".loops/runs").join(run_id);
        fs::create_dir_all(&run_dir).unwrap();

        let paths = CockpitPaths {
            home_dir: tmp.path().to_path_buf(),
            config_dir: tmp.path().join("cfg"),
            data_dir: tmp.path().join("data"),
            state_dir: tmp.path().join("state"),
            runtime_dir: tmp.path().join("runtime"),
        };
        fs::create_dir_all(&paths.state_dir).unwrap();
        let store = OrchStore::open(&paths.orch_db_file()).unwrap();
        let mut reg = sample_registered_loop(run_id);
        reg.dir = run_dir.display().to_string();
        reg.status = "PASS".to_string();
        reg.engine_pid = None;
        reg.engine_start_ticks = None;
        reg.notify_state = "none".to_string();
        store.register_loop(&reg).unwrap();

        let mut state = test_parent_state(2, 3, "review", "OK");
        state.run_id = run_id.to_string();
        state.status = RunStatus::Pass;
        state.failure_kind = None;
        state.summary = "Everything verified cleanly".to_string();
        state.files = vec!["src/a.rs".to_string(), "src/b.rs".to_string()];
        record_loop_durable_history(&store, &state, Some("/repo"), Some("headless"), None, &[]);

        cmd_clean(&paths, Some(run_id), true, false).expect("clean without purge");
        assert!(!run_dir.exists());
        let history = store
            .get_loop_run_history(run_id)
            .unwrap()
            .expect("history survives clean");
        assert!(history.cleaned_at_ms.is_some());
        assert_eq!(history.status, "PASS");
        assert_eq!(
            history.summary.as_deref(),
            Some("Everything verified cleanly")
        );

        let receipt = result_from_history(&history, true);
        assert_eq!(receipt.status, "PASS");
        assert_eq!(receipt.run_id, run_id);
        assert_eq!(receipt.summary, "Everything verified cleanly");
        assert_eq!(receipt.files, vec!["src/a.rs", "src/b.rs"]);
        assert_eq!(receipt.branch.as_deref(), Some("loop/wf-r-parent"));
        assert_eq!(receipt.current_cycle, 2);
        assert_eq!(receipt.max_cycles, 3);

        let usage_dir = repo.join(".loops/loop-usage");
        let (runs, _) = crate::loops::usage_report::load_stats_runs(&store, Some(&usage_dir))
            .expect("stats read from orch.db");
        assert!(runs.iter().any(|r| r.run_id == run_id));

        cmd_clean(&paths, Some(run_id), true, true).expect("clean with purge");
        assert!(store.get_loop_run_history(run_id).unwrap().is_none());
        assert!(store
            .list_loops()
            .unwrap()
            .iter()
            .all(|r| r.run_id != run_id));
        assert!(store.list_loop_stage_executions(run_id).unwrap().is_empty());
    }

    #[test]
    fn cmd_stats_reads_orch_db_without_a_git_repo() {
        let tmp = TempDir::new().unwrap();
        let paths = CockpitPaths {
            home_dir: tmp.path().to_path_buf(),
            config_dir: tmp.path().join("cfg"),
            data_dir: tmp.path().join("data"),
            state_dir: tmp.path().join("state"),
            runtime_dir: tmp.path().join("runtime"),
        };
        fs::create_dir_all(&paths.state_dir).unwrap();
        let run_id = "20261211-140000-nogit";
        let store = OrchStore::open(&paths.orch_db_file()).unwrap();
        let mut history = LoopRunHistoryRecord::empty(run_id);
        history.workflow = "code-review".to_string();
        history.status = "PASS".to_string();
        history.summary = Some("done".to_string());
        history.started_at_ms = Some(10_000);
        history.finished_at_ms = Some(12_000);
        history.duration_ms = 2_000;
        store.record_loop_run_history(&history).unwrap();
        drop(store);

        // `None` means no git repo was found: the legacy import is skipped but
        // `orch.db` must still be readable (including multi-project filters).
        let args = StatsArgs {
            since: None,
            until: None,
            project: Some("/repo/alpha".to_string()),
            campaign: None,
            workflow: None,
            model: None,
            status: None,
            failure_kind: None,
            by: StatsGroupByArg::Project,
            json: true,
            csv: false,
            cost_benefit: false,
        };
        cmd_stats_with_repo(&paths, args, None).expect("stats must work outside a git repo");
        let runs = crate::loops::usage_report::load_stats_runs_from_store(
            &OrchStore::open(&paths.orch_db_file()).unwrap(),
        )
        .unwrap();
        assert!(runs.iter().any(|r| r.run_id == run_id));
    }

    #[test]
    fn inherited_project_caches_are_not_counted_as_a_miss() {
        assert_eq!(project_cache_outcome(true, true, false), None);
        assert_eq!(project_cache_outcome(true, false, true), Some(true));
        assert_eq!(project_cache_outcome(true, false, false), Some(false));
        assert_eq!(project_cache_outcome(false, false, true), None);
    }

    #[test]
    fn durable_history_redacts_secrets_and_persists_stage_usage() {
        let store = OrchStore::open_in_memory().unwrap();
        let secret = "sk-super-secret";
        let mut state = test_parent_state(2, 3, "review", "OK");
        state.run_id = "20261211-130000-sec1".to_string();
        state.status = RunStatus::Error;
        state.failure_kind = Some(FailureKind::GateFailed);
        state.reason = Some(format!("falha com {secret}"));
        state.summary = format!("resumo com {secret}");
        state.files = vec!["src/a.rs".to_string()];
        state.executions[0].usage = Usage {
            turns: Some(2),
            input_tokens: Some(100),
            output_tokens: Some(40),
            cache_read_tokens: Some(20),
            cost_usd: Some(0.01),
        };
        state.executions[0].verdict = Some(crate::loops::verdict::Verdict::Pass);
        state.rework = ReworkMetrics {
            command_stage_reruns: 2,
            cache_hits: 3,
            cache_misses: 1,
            cold_builds: 0,
            cycle_retries: 1,
            resume_chain_depth: 2,
        };

        record_loop_durable_history(
            &store,
            &state,
            Some("/repo"),
            Some("interactive"),
            Some("20261210-120000-prev"),
            &[secret.to_string()],
        );

        let history = store.get_loop_run_history(&state.run_id).unwrap().unwrap();
        assert_eq!(history.status, "ERROR");
        assert_eq!(history.failure_kind.as_deref(), Some("gate_failed"));
        assert_eq!(history.project_root.as_deref(), Some("/repo"));
        assert_eq!(history.execution_mode.as_deref(), Some("interactive"));
        assert_eq!(
            history.resumed_from.as_deref(),
            Some("20261210-120000-prev")
        );
        assert_eq!(history.files, vec!["src/a.rs"]);
        assert_eq!(history.branch.as_deref(), Some("loop/wf-r-parent"));
        assert_eq!(history.commit_sha.as_deref(), Some("abc1234"));
        let rework: ReworkMetrics = serde_json::from_str(
            history
                .rework_json
                .as_deref()
                .expect("rework_json persisted"),
        )
        .unwrap();
        assert_eq!(rework.command_stage_reruns, 2);
        assert_eq!(rework.cache_hits, 3);
        assert_eq!(rework.resume_chain_depth, 2);
        let stored_text = format!(
            "{} {} {:?}",
            history.summary.as_deref().unwrap_or(""),
            history.reason.as_deref().unwrap_or(""),
            history.files,
        );
        assert!(
            !stored_text.contains(secret),
            "secret leaked: {stored_text}"
        );
        assert!(stored_text.contains("[REDACTED]"));

        let stages = store.list_loop_stage_executions(&state.run_id).unwrap();
        assert_eq!(stages.len(), 1);
        assert_eq!(stages[0].stage_id, "review");
        assert_eq!(stages[0].provider.as_deref(), Some("claude"));
        assert_eq!(stages[0].model.as_deref(), Some("haiku"));
        assert_eq!(stages[0].verdict.as_deref(), Some("PASS"));
        assert_eq!(stages[0].turns, Some(2));
        assert_eq!(stages[0].input_tokens, Some(100));
        assert_eq!(stages[0].output_tokens, Some(40));
        assert_eq!(stages[0].cache_read_tokens, Some(20));
        assert_eq!(stages[0].cost_usd, Some(0.01));
    }

    #[test]
    fn cli_parses_warm_and_cache_subcommands() {
        use clap::Parser;
        let parsed = TestLoopCli::try_parse_from(["loop", "warm", "--ref", "main"]).unwrap();
        assert!(matches!(
            parsed.cmd,
            LoopCommands::Warm { git_ref: Some(ref r) } if r == "main"
        ));

        let parsed_default = TestLoopCli::try_parse_from(["loop", "warm"]).unwrap();
        assert!(matches!(
            parsed_default.cmd,
            LoopCommands::Warm { git_ref: None }
        ));

        let parsed_status = TestLoopCli::try_parse_from(["loop", "cache", "status"]).unwrap();
        assert!(matches!(
            parsed_status.cmd,
            LoopCommands::Cache {
                action: CacheSubcommand::Status
            }
        ));

        let parsed_clean =
            TestLoopCli::try_parse_from(["loop", "cache", "clean", "--all", "--yes"]).unwrap();
        assert!(matches!(
            parsed_clean.cmd,
            LoopCommands::Cache {
                action: CacheSubcommand::Clean {
                    all: true,
                    yes: true
                }
            }
        ));

        let parsed_promote =
            TestLoopCli::try_parse_from(["loop", "cache", "promote", "run-123"]).unwrap();
        assert!(matches!(
            parsed_promote.cmd,
            LoopCommands::Cache {
                action: CacheSubcommand::Promote { ref run_id }
            } if run_id == "run-123"
        ));

        let parsed_gc = TestLoopCli::try_parse_from(["loop", "gc", "--dry-run"]).unwrap();
        assert!(matches!(parsed_gc.cmd, LoopCommands::Gc { dry_run: true }));

        let parsed_du = TestLoopCli::try_parse_from(["loop", "du", "--json"]).unwrap();
        assert!(matches!(parsed_du.cmd, LoopCommands::Du { json: true }));

        let parsed_prune = TestLoopCli::try_parse_from([
            "loop",
            "prune",
            "--keep-last",
            "5",
            "--older-than",
            "7d",
            "--include-orphans",
            "--dry-run",
        ])
        .unwrap();
        assert!(matches!(
            parsed_prune.cmd,
            LoopCommands::Prune {
                keep_last: Some(5),
                older_than: Some(ref d),
                include_orphans: true,
                dry_run: true,
            } if d == "7d"
        ));
    }

    #[test]
    fn linked_worktree_falls_back_to_main_repo_and_primary_wins() {
        let tmp = TempDir::new().unwrap();
        let main = tmp.path().join("main");
        let wt = tmp.path().join("wt");
        let cfg_home = tmp.path().join("home");
        fs::create_dir_all(&main).unwrap();
        fs::create_dir_all(&cfg_home).unwrap();

        let run_git = |dir: &Path, args: &[&str]| {
            let mut cmd = std::process::Command::new("git");
            for (k, _) in std::env::vars_os() {
                if k.to_str().is_some_and(|s| s.starts_with("GIT_")) {
                    cmd.env_remove(&k);
                }
            }
            let st = cmd
                .arg("-C")
                .arg(dir)
                .args(args)
                .env("GIT_AUTHOR_NAME", "test")
                .env("GIT_AUTHOR_EMAIL", "test@example.com")
                .env("GIT_COMMITTER_NAME", "test")
                .env("GIT_COMMITTER_EMAIL", "test@example.com")
                .status()
                .unwrap();
            assert!(st.success(), "git {args:?} failed");
        };
        run_git(&main, &["init", "-b", "main"]);
        fs::write(main.join("README.md"), "hi\n").unwrap();
        run_git(&main, &["add", "README.md"]);
        run_git(&main, &["commit", "-m", "init"]);
        run_git(
            &main,
            &["worktree", "add", "-b", "wt", wt.to_str().unwrap()],
        );

        let wf_toml = |name: &str, max_cycles: u32| {
            format!(
                "name = \"{name}\"\nmax_cycles = {max_cycles}\n\n[[stages]]\nid = \"work\"\nrole = \"custom-role\"\nreads = [\"input.md\"]\nedits = true\nnext = \"gate\"\n\n[[stages]]\nid = \"gate\"\ncommand = \"true\"\non_pass = \"done\"\non_fail = \"work\"\n"
            )
        };
        fs::create_dir_all(main.join(".loops/loops")).unwrap();
        fs::create_dir_all(main.join(".loops/roles")).unwrap();
        fs::write(main.join(".loops/loops/shared.toml"), wf_toml("shared", 3)).unwrap();
        fs::write(
            main.join(".loops/roles/custom-role.md"),
            "MAIN ROLE\nVERDICT: PASS\n",
        )
        .unwrap();
        fs::write(
            main.join(".loops/config.toml"),
            "dirty_tree_policy = \"from_head\"\n",
        )
        .unwrap();
        fs::write(
            main.join(".loops/models.toml"),
            "[defaults.worker]\nprovider = \"claude\"\nmodel = \"sonnet\"\n",
        )
        .unwrap();

        let paths = CockpitPaths::resolve_from_env(&cfg_home).unwrap();

        // Worktree has no .loops/ at all -> inherits catalog, workflow, role, config, models
        let catalog = collect_workflow_catalog(Some(&wt), &paths).unwrap();
        assert_eq!(catalog.get("shared").unwrap().1.max_cycles, 3);
        let (unresolved, origin) =
            load_workflow_unresolved("shared", Some(&wt), &paths, None).unwrap();
        assert_eq!(origin, WorkflowOrigin::Repo);
        assert_eq!(unresolved.max_cycles, 3);
        let proj_cfg = load_project_loops_config(&wt).unwrap().unwrap();
        assert_eq!(
            proj_cfg.dirty_tree_policy,
            Some(crate::loops::config::DirtyTreePolicy::FromHead)
        );
        let proj_models = load_project_models_with_fallback(&wt).unwrap().unwrap();
        assert!(proj_models.defaults.contains_key("worker"));

        // Override in worktree -> primary wins and divergence is detected
        fs::create_dir_all(wt.join(".loops/loops")).unwrap();
        fs::write(wt.join(".loops/loops/shared.toml"), wf_toml("shared", 7)).unwrap();
        let catalog2 = collect_workflow_catalog(Some(&wt), &paths).unwrap();
        assert_eq!(catalog2.get("shared").unwrap().1.max_cycles, 7);
        let (unresolved2, _) = load_workflow_unresolved("shared", Some(&wt), &paths, None).unwrap();
        assert_eq!(unresolved2.max_cycles, 7);

        let roots = LoopsRoots::for_repo(&wt);
        let divs = detect_worktree_divergences(&roots, "shared", &["custom-role"]);
        assert_eq!(divs.len(), 1);
        assert_eq!(divs[0].rel_path, ".loops/loops/shared.toml");
    }
}
