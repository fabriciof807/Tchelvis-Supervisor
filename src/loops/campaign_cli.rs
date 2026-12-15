//! `tchelvis campaign`: run, inspect, pause, resume and stop ticket DAG campaigns.
//!
//! The DAG, merge policy and durable state live in [`crate::loops::campaign`]. This module is the
//! command layer: it maps project config and CLI flags into [`CampaignOptions`], wires the real
//! `tchelvis loop run` subprocess dispatcher, and keeps `orch.db` as the source of truth for
//! `status`, `pause`, `resume` and `stop`.

use crate::loops::campaign::{
    validate_campaign_id, CampaignConfig, CampaignEngine, CampaignOptions, CampaignRunReport,
    CampaignStatus, LoopDispatch, LoopDispatcher, LoopOutcome,
};
use crate::loops::config::load_project_loops_config;
use crate::loops::state::{load_state, RunStatus};
use crate::orch::store::{CampaignRecord, OrchStore};
use crate::tickets::{TicketPatch, TicketStatus};
use anyhow::{anyhow, bail, Context, Result};
use clap::Subcommand;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::str::FromStr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

/// In-process discriminator for run ids: two threads in the same wave can share the same pid and
/// millisecond, so the suffix must also carry a counter.
static RUN_ID_SEQ: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Subcommand)]
pub enum CampaignCommands {
    /// Start a campaign and run its ticket DAG in dependency waves
    Run {
        /// Campaign name (also the ticket feature and `integration/<campaign>` branch)
        campaign: String,
        /// Maximum tickets dispatched in the same wave
        #[arg(long)]
        max_parallel: Option<u32>,
        /// Merge every PASS into the campaign integration branch (never pushes)
        #[arg(long)]
        auto_merge: bool,
        /// Start `integration/<campaign>` from this git ref instead of HEAD
        #[arg(long)]
        from_ref: Option<String>,
        /// Run loops with the structured interactive protocol
        #[arg(long)]
        interactive: bool,
        /// Start the campaign in a new session and return only its name
        #[arg(long)]
        detach: bool,
    },
    /// Show one campaign or list all campaigns for this repository
    Status {
        /// Campaign name; omit to list all campaigns
        campaign: Option<String>,
        /// Output as JSON
        #[arg(long)]
        json: bool,
    },
    /// Pause a running campaign and ask its active loops to stop
    Pause {
        /// Campaign name
        campaign: String,
    },
    /// Resume a paused campaign from its persisted DAG state
    Resume {
        /// Campaign name
        campaign: String,
    },
    /// Cancel a campaign and stop its active loops
    Stop {
        /// Campaign name
        campaign: String,
    },
}

/// Flags needed to re-exec `campaign run` detached, kept free of process state so tests can fake it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackgroundCampaign {
    pub campaign: String,
    pub max_parallel: Option<u32>,
    pub auto_merge: bool,
    pub from_ref: Option<String>,
    pub interactive: bool,
}

/// Side effects the command layer delegates, so tests can fake them.
pub struct Hooks<'a> {
    /// Stops a loop run by id (real: `tchelvis loop stop <id>`).
    pub stop_loop: &'a dyn Fn(&str) -> Result<()>,
    /// Starts a detached `tchelvis campaign run ...`.
    pub spawn_background: &'a dyn Fn(&Path, &BackgroundCampaign) -> Result<()>,
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn canonical_repo(repo: &Path) -> String {
    fs::canonicalize(repo)
        .unwrap_or_else(|_| repo.to_path_buf())
        .to_string_lossy()
        .to_string()
}

fn options_for(
    repo: &Path,
    state_dir: &Path,
    campaign: &str,
    max_parallel: Option<u32>,
    auto_merge: bool,
    from_ref: Option<String>,
) -> Result<CampaignOptions> {
    let project = load_project_loops_config(repo)?;
    let project_campaign = project.as_ref().and_then(|cfg| cfg.campaign.as_ref());
    let mut options = CampaignOptions::from_project_config(
        campaign.to_string(),
        campaign.to_string(),
        project_campaign,
    )?
    .with_state_dir(state_dir);
    if let Some(limit) = max_parallel {
        if limit == 0 {
            bail!("--max-parallel deve ser maior que zero");
        }
        options.max_parallel = limit;
    }
    if auto_merge {
        options.auto_merge.enabled = true;
    }
    if let Some(reference) = from_ref {
        if reference.trim().is_empty() {
            bail!("--from-ref não pode ser vazio");
        }
        options.from_ref = Some(reference);
    }
    Ok(options)
}

fn load_record(store: &OrchStore, campaign: &str) -> Result<CampaignRecord> {
    store
        .get_campaign(campaign)?
        .ok_or_else(|| anyhow!("campanha '{campaign}' não encontrada em orch.db"))
}

fn parse_config(record: &CampaignRecord) -> Result<CampaignConfig> {
    serde_json::from_str(&record.config_json).with_context(|| {
        format!(
            "config_json inválido na campanha '{}' ({})",
            record.id, record.config_json
        )
    })
}

fn print_report(
    report: &CampaignRunReport,
    integration_branch: &str,
    out: &mut dyn Write,
) -> Result<()> {
    writeln!(out, "campaign: {}", report.campaign_id)?;
    writeln!(out, "status: {}", report.status)?;
    writeln!(out, "branch: {integration_branch}")?;
    writeln!(
        out,
        "merged: {}",
        if report.merged.is_empty() {
            "-".to_string()
        } else {
            report.merged.join(", ")
        }
    )?;
    writeln!(out, "summary: {}", report.summary)?;
    for decision in &report.decisions {
        writeln!(
            out,
            "decision: {} ({}) {}",
            decision.ticket_id, decision.kind, decision.message
        )?;
    }
    Ok(())
}

fn print_status(
    repo: &Path,
    store: &OrchStore,
    campaign: Option<&str>,
    json: bool,
    out: &mut dyn Write,
) -> Result<()> {
    if let Some(campaign) = campaign {
        let record = load_record(store, campaign)?;
        let config = parse_config(&record)?;
        if json {
            let mut value = serde_json::to_value(&record)?;
            value["config"] = serde_json::to_value(&config)?;
            writeln!(out, "{}", serde_json::to_string_pretty(&value)?)?;
            return Ok(());
        }
        writeln!(out, "campaign: {}", record.id)?;
        writeln!(out, "status: {}", record.status)?;
        writeln!(out, "feature: {}", record.feature)?;
        writeln!(out, "branch: {}", record.integration_branch)?;
        writeln!(out, "worktree: {}", record.worktree_path)?;
        writeln!(out, "max_parallel: {}", record.max_parallel)?;
        writeln!(
            out,
            "auto_merge: {}",
            if config.auto_merge.enabled {
                "enabled"
            } else {
                "disabled"
            }
        )?;
        if let Some(summary) = config.last_summary.as_deref() {
            writeln!(out, "summary: {summary}")?;
        }
        for decision in &config.decisions {
            writeln!(
                out,
                "decision: {} ({}) {}",
                decision.ticket_id, decision.kind, decision.message
            )?;
        }
        return Ok(());
    }

    let repo_root = canonical_repo(repo);
    let records: Vec<CampaignRecord> = store
        .list_campaigns()?
        .into_iter()
        .filter(|record| record.repo_root == repo_root)
        .collect();
    if json {
        writeln!(out, "{}", serde_json::to_string_pretty(&records)?)?;
        return Ok(());
    }
    if records.is_empty() {
        writeln!(out, "Nenhuma campanha encontrada neste repositório.")?;
        return Ok(());
    }
    for record in records {
        writeln!(out, "{}\t{}\t{}", record.id, record.status, record.feature)?;
    }
    Ok(())
}

fn stop_active_loops(
    store: &OrchStore,
    record: &CampaignRecord,
    hooks: &Hooks<'_>,
) -> Result<usize> {
    let tickets = store.list_tickets(
        Some(record.repo_root.as_str()),
        Some(record.feature.as_str()),
        None,
    )?;
    let mut stopped = 0usize;
    for ticket in tickets {
        if ticket.status != TicketStatus::Running {
            continue;
        }
        if let Some(run_id) = ticket.active_loop_run_id.as_deref() {
            let _ = (hooks.stop_loop)(run_id);
            stopped += 1;
        }
        store.update_ticket(
            &ticket.id,
            &TicketPatch {
                status: Some(TicketStatus::Ready),
                active_loop_run_id: Some(None),
                ..Default::default()
            },
            now_ms(),
        )?;
    }
    Ok(stopped)
}

fn pause(store: &OrchStore, campaign: &str, hooks: &Hooks<'_>, out: &mut dyn Write) -> Result<()> {
    let id = validate_campaign_id(campaign)?;
    let record = load_record(store, &id)?;
    let status = CampaignStatus::from_str(&record.status)?;
    match status {
        CampaignStatus::Paused => {
            writeln!(out, "{}: paused (já pausada)", record.id)?;
            return Ok(());
        }
        CampaignStatus::Completed | CampaignStatus::Cancelled => {
            bail!(
                "campanha '{}' já está {} e não pode ser pausada",
                record.id,
                status
            );
        }
        CampaignStatus::Running | CampaignStatus::NeedsDecision => {}
    }
    // Persist the requested status before stopping loops: a loop process may exit as
    // `Cancelled` during `stop_active_loops`, and the engine must observe `paused` instead of
    // treating that exit as a `needs_decision` failure.
    store.update_campaign(
        &record.id,
        CampaignStatus::Paused.as_str(),
        None,
        None,
        now_ms(),
    )?;
    let stopped = stop_active_loops(store, &record, hooks)?;
    writeln!(out, "{}: paused", record.id)?;
    if stopped > 0 {
        writeln!(out, "loops interrompidos: {stopped}")?;
    }
    Ok(())
}

fn stop(
    _repo: &Path,
    store: &OrchStore,
    campaign: &str,
    hooks: &Hooks<'_>,
    out: &mut dyn Write,
) -> Result<()> {
    let id = validate_campaign_id(campaign)?;
    let record = load_record(store, &id)?;
    let status = CampaignStatus::from_str(&record.status)?;
    if status == CampaignStatus::Cancelled {
        writeln!(out, "{}: cancelled (já cancelada)", record.id)?;
        return Ok(());
    }
    // Same ordering as `pause`: the engine may see the loop exit as `Cancelled`, so the durable
    // campaign row must already say `cancelled` when that happens.
    store.update_campaign(
        &record.id,
        CampaignStatus::Cancelled.as_str(),
        None,
        None,
        now_ms(),
    )?;
    let stopped = stop_active_loops(store, &record, hooks)?;
    writeln!(out, "{}: cancelled", record.id)?;
    if stopped > 0 {
        writeln!(out, "loops interrompidos: {stopped}")?;
    }
    Ok(())
}

/// Executes one parsed command against `repo`, writing user-facing output to `out`.
pub fn run_command(
    repo: &Path,
    state_dir: &Path,
    store: &OrchStore,
    cmd: CampaignCommands,
    dispatcher: &dyn LoopDispatcher,
    hooks: &Hooks<'_>,
    out: &mut dyn Write,
) -> Result<()> {
    match cmd {
        CampaignCommands::Run {
            campaign,
            max_parallel,
            auto_merge,
            from_ref,
            interactive,
            detach,
        } => {
            let id = validate_campaign_id(&campaign)?;
            let options = options_for(
                repo,
                state_dir,
                &id,
                max_parallel,
                auto_merge,
                from_ref.clone(),
            )?;
            let repo_canon = fs::canonicalize(repo)
                .unwrap_or_else(|_| repo.to_path_buf())
                .to_string_lossy()
                .to_string();
            let tickets = store.list_tickets(
                Some(repo_canon.as_str()),
                Some(options.feature.as_str()),
                None,
            )?;
            let cycles = crate::tickets::detect_ticket_cycles(&tickets);
            if !cycles.is_empty() {
                let formatted: Vec<String> = cycles.iter().map(|c| c.join(" -> ")).collect();
                bail!(
                    "ciclo detectado nas dependências dos tickets da campanha '{}': {}",
                    options.feature,
                    formatted.join("; ")
                );
            }
            if detach {
                writeln!(out, "{id}")?;
                return (hooks.spawn_background)(
                    repo,
                    &BackgroundCampaign {
                        campaign: id,
                        max_parallel,
                        auto_merge,
                        from_ref,
                        interactive,
                    },
                );
            }
            let mut engine = CampaignEngine::start(store, repo, options)?;
            let branch = engine.record().integration_branch.clone();
            let report = engine.run(dispatcher)?;
            print_report(&report, &branch, out)
        }
        CampaignCommands::Status { campaign, json } => {
            print_status(repo, store, campaign.as_deref(), json, out)
        }
        CampaignCommands::Pause { campaign } => pause(store, &campaign, hooks, out),
        CampaignCommands::Resume { campaign } => {
            let id = validate_campaign_id(&campaign)?;
            let record = load_record(store, &id)?;
            let status = CampaignStatus::from_str(&record.status)?;
            match status {
                CampaignStatus::Running => {
                    bail!("campanha '{}' já está em execução", record.id)
                }
                CampaignStatus::Paused | CampaignStatus::NeedsDecision => {}
                CampaignStatus::Completed | CampaignStatus::Cancelled => bail!(
                    "campanha '{}' está {} e não pode ser retomada",
                    record.id,
                    status
                ),
            }
            let mut engine =
                CampaignEngine::resume(store, repo, &id, Some(state_dir.to_path_buf()))?;
            let branch = engine.record().integration_branch.clone();
            let report = engine.run(dispatcher)?;
            print_report(&report, &branch, out)
        }
        CampaignCommands::Stop { campaign } => stop(repo, store, &campaign, hooks, out),
    }
}

fn git_toplevel() -> Result<PathBuf> {
    let out = Command::new("git")
        .args(["rev-parse", "--show-toplevel"])
        .output()
        .context("failed to run git rev-parse")?;
    if !out.status.success() {
        bail!("not inside a git repository");
    }
    Ok(PathBuf::from(String::from_utf8_lossy(&out.stdout).trim()))
}

fn real_stop(loop_id: &str) -> Result<()> {
    let exe = std::env::current_exe().context("failed to locate the current executable")?;
    let status = Command::new(exe)
        .args(["loop", "stop", loop_id])
        .status()
        .context("failed to run 'loop stop'")?;
    if !status.success() {
        bail!("'tchelvis loop stop {loop_id}' exited with {status}");
    }
    Ok(())
}

fn real_spawn(repo: &Path, bg: &BackgroundCampaign) -> Result<()> {
    let exe = std::env::current_exe().context("failed to locate the current executable")?;
    let dir = repo.join(".loops").join("campaigns");
    fs::create_dir_all(&dir).with_context(|| format!("failed to create {}", dir.display()))?;
    let log_path = dir.join(format!("{}.log", bg.campaign));
    let log = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)
        .with_context(|| format!("failed to open {}", log_path.display()))?;
    let err = log.try_clone()?;
    let mut cmd = Command::new(exe);
    cmd.current_dir(repo)
        .args(["campaign", "run", &bg.campaign]);
    if let Some(limit) = bg.max_parallel {
        cmd.args(["--max-parallel", &limit.to_string()]);
    }
    if bg.auto_merge {
        cmd.arg("--auto-merge");
    }
    if let Some(reference) = bg.from_ref.as_deref() {
        cmd.args(["--from-ref", reference]);
    }
    if bg.interactive {
        cmd.arg("--interactive");
    }
    cmd.stdin(Stdio::null()).stdout(log).stderr(err);
    // SAFETY: only async-signal-safe `setsid` runs between fork and exec.
    unsafe {
        cmd.pre_exec(|| {
            if libc::setsid() < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    cmd.spawn().context("failed to start background campaign")?;
    Ok(())
}

/// Longest `--run-id` accepted by `loops::cli::validate_run_id`.
const MAX_RUN_ID_LEN: usize = 64;

/// Keeps a suggested run id inside `[a-zA-Z0-9_-]`, never empty.
fn sanitize_run_id(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '-'
            }
        })
        .collect();
    let cleaned = cleaned.trim_matches('-').to_string();
    if cleaned.is_empty() {
        "campaign".to_string()
    } else {
        cleaned
    }
}

/// Allocates the effective `--run-id` for one dispatch.
///
/// `DISPATCH_SEQ` restarts at zero in every process, so the naming suggested by the engine can
/// collide with a previous attempt after `campaign resume` (or repeat the campaign/ticket id
/// twice and exceed the 64-char limit). `loop run` refuses a forced id whose repo-local registry
/// or state-dir workspace already exists, so probe both and add a per-process/time suffix until
/// the id is free, bounded and accepted by `validate_run_id`.
fn allocate_run_id(repo_root: &Path, state_dir: &Path, suggested: &str) -> String {
    let base = sanitize_run_id(suggested);
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let mut attempt: u32 = 0;
    loop {
        let seq = RUN_ID_SEQ.fetch_add(1, Ordering::Relaxed);
        let suffix = if attempt == 0 {
            format!("-{}-{stamp:x}-{seq:x}", std::process::id())
        } else {
            format!("-{}-{stamp:x}-{seq:x}-{attempt:x}", std::process::id())
        };
        let keep = MAX_RUN_ID_LEN.saturating_sub(suffix.len());
        let head: String = base.chars().take(keep).collect();
        let candidate = format!("{head}{suffix}");
        let taken = repo_root.join(".loops/runs").join(&candidate).exists()
            || state_dir.join("loops").join(&candidate).exists();
        if !taken {
            return candidate;
        }
        attempt = attempt.saturating_add(1);
    }
}

/// Builds the `loop run` argument vector for one campaign ticket.
fn loop_run_args(request: &LoopDispatch, run_id: &str, interactive: bool) -> Vec<String> {
    let mut args = vec!["loop".to_string(), "run".to_string()];
    if let Some(workflow) = request
        .ticket
        .workflow
        .as_deref()
        .map(str::trim)
        .filter(|workflow| !workflow.is_empty())
    {
        args.push(workflow.to_string());
    }
    args.extend([
        "--ticket".to_string(),
        request.ticket.id.clone(),
        "--from-ref".to_string(),
        request.base_ref.clone(),
        "--run-id".to_string(),
        run_id.to_string(),
        "--commit-on-pass".to_string(),
    ]);
    if interactive {
        args.push("--interactive".to_string());
    }
    args
}

/// Workspace directory of a loop run under the CLI state dir (not the repo-local registry).
fn run_state_dir(state_dir: &Path, run_id: &str) -> PathBuf {
    state_dir.join("loops").join(run_id)
}

fn branch_tip(repo: &Path, branch: &str) -> Option<String> {
    let out = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(["rev-parse", "--verify", &format!("refs/heads/{branch}")])
        .output()
        .ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// Tracks the last meaningful verdict from `reviewer` or `critic`. `SKIPPED` stages are ignored,
/// so a `review (ESCALATE) -> critic (PASS)` run still counts as approved while a final `RETRY`
/// from either stage does not.
fn review_verdict_approved(executions: &[crate::loops::state::Execution]) -> (bool, bool) {
    let mut saw_verdict_stage = false;
    let mut approved = false;
    for execution in executions {
        if execution.outcome == "SKIPPED" {
            continue;
        }
        if execution.role.eq_ignore_ascii_case("reviewer")
            || execution.role.eq_ignore_ascii_case("critic")
        {
            saw_verdict_stage = true;
            approved = execution.outcome == "PASS"
                && execution.verdict == Some(crate::loops::verdict::Verdict::Pass);
        }
    }
    (saw_verdict_stage, approved)
}

/// Real backend: one `tchelvis loop run` subprocess per ready ticket, with the integration branch
/// as its base ref and `--commit-on-pass` so the campaign can merge the resulting branch.
pub struct SubprocessLoopDispatcher {
    repo_root: PathBuf,
    /// Root of the per-run workspaces (`<state_dir>/loops/<run_id>`), used for cleanup after a
    /// merge. This is *not* the repo-local `<repo>/.loops/runs/<run_id>` registry directory.
    state_dir: PathBuf,
    interactive: bool,
}

impl SubprocessLoopDispatcher {
    pub fn new(
        repo_root: impl Into<PathBuf>,
        state_dir: impl Into<PathBuf>,
        interactive: bool,
    ) -> Self {
        Self {
            repo_root: repo_root.into(),
            state_dir: state_dir.into(),
            interactive,
        }
    }
}

impl LoopDispatcher for SubprocessLoopDispatcher {
    fn dispatch(&self, request: &LoopDispatch) -> Result<LoopOutcome> {
        let exe = std::env::current_exe().context("failed to locate the current executable")?;
        // Allocate before touching disk: `loop run` rejects a duplicate forced id and would
        // otherwise leave `load_state` reading the previous attempt's `state.json`.
        let run_id = allocate_run_id(&self.repo_root, &self.state_dir, &request.run_id);
        let args = loop_run_args(request, &run_id, self.interactive);
        let output = Command::new(exe)
            .current_dir(&request.repo_root)
            .env("TCHELVIS_CAMPAIGN_ID", &request.campaign_id)
            .args(&args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .output()
            .context("failed to run 'loop run'")?;
        let stderr = String::from_utf8_lossy(&output.stderr);
        let tail: Vec<&str> = stderr.lines().rev().take(5).collect();
        let diagnostic = tail.into_iter().rev().collect::<Vec<_>>().join("\n");

        let run_dir = self.repo_root.join(".loops").join("runs").join(&run_id);
        let run_state_dir = run_state_dir(&self.state_dir, &run_id);
        let state = load_state(&run_dir).with_context(|| {
            if diagnostic.trim().is_empty() {
                format!(
                    "loop '{}' do ticket '{}' não gerou estado legível",
                    run_id, request.ticket.id
                )
            } else {
                format!(
                    "loop '{}' do ticket '{}' não gerou estado legível: {}",
                    run_id,
                    request.ticket.id,
                    diagnostic.trim()
                )
            }
        })?;

        let branch = state.branch.clone();
        let commit_sha = branch
            .as_deref()
            .and_then(|branch| branch_tip(&self.repo_root, branch));
        let summary = if state.summary.trim().is_empty() {
            state.reason.clone()
        } else {
            Some(state.summary.clone())
        };
        let unsandboxed = state.sandbox == "none";
        let passed = state.status == RunStatus::Pass;
        // Auto-merge demands evidence, not just a final PASS: the last gate command must be
        // green and the last reviewer verdict must be PASS. Missing stages stay false so a
        // campaign configured to require them refuses to merge instead of guessing.
        let mut saw_gate = false;
        let mut gate_green = false;
        for execution in &state.executions {
            if execution.command.is_some() {
                saw_gate = true;
                gate_green = execution.outcome == "PASS";
            }
        }
        let (saw_reviewer, review_approved) = review_verdict_approved(&state.executions);
        Ok(LoopOutcome {
            run_id,
            status: state.status,
            failure_kind: state.failure_kind,
            branch,
            commit_sha,
            gate_green: passed && saw_gate && gate_green,
            review_approved: passed && saw_reviewer && review_approved,
            scope_ok: passed,
            unsandboxed,
            summary,
            run_state_dir: Some(run_state_dir),
            workspace_path: None,
        })
    }
}

/// Entry point used by `main`; returns the process exit code.
pub fn execute_campaign_command(cmd: CampaignCommands, paths: &crate::config::CockpitPaths) -> i32 {
    let result = (|| -> Result<()> {
        let repo = git_toplevel()?;
        let store = OrchStore::open(&paths.orch_db_file())?;
        let interactive = matches!(
            &cmd,
            CampaignCommands::Run {
                interactive: true,
                ..
            }
        );
        let dispatcher = SubprocessLoopDispatcher::new(&repo, &paths.state_dir, interactive);
        let hooks = Hooks {
            stop_loop: &real_stop,
            spawn_background: &real_spawn,
        };
        let mut stdout = std::io::stdout();
        run_command(
            &repo,
            &paths.state_dir,
            &store,
            cmd,
            &dispatcher,
            &hooks,
            &mut stdout,
        )
    })();
    match result {
        Ok(()) => 0,
        Err(err) => {
            eprintln!("error: {}", anyhow!("{err:#}"));
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::loops::campaign::CampaignDecision;
    use crate::tickets::TicketRecord;
    use clap::{CommandFactory, Parser};
    use std::cell::RefCell;
    use std::sync::Mutex;
    use tempfile::TempDir;

    #[derive(Parser)]
    struct Wrapper {
        #[command(subcommand)]
        cmd: CampaignCommands,
    }

    struct FixedDispatcher {
        outcome: LoopOutcome,
        calls: Mutex<Vec<String>>,
    }

    impl LoopDispatcher for FixedDispatcher {
        fn dispatch(&self, request: &LoopDispatch) -> Result<LoopOutcome> {
            self.calls.lock().unwrap().push(request.ticket.id.clone());
            Ok(self.outcome.clone())
        }
    }

    fn fixed_dispatcher(outcome: LoopOutcome) -> FixedDispatcher {
        FixedDispatcher {
            outcome,
            calls: Mutex::new(Vec::new()),
        }
    }

    fn git(dir: &Path, args: &[&str]) {
        let out = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(["-c", "user.name=t", "-c", "user.email=t@t"])
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    fn repo() -> TempDir {
        let dir = TempDir::new().unwrap();
        git(dir.path(), &["init", "-q"]);
        fs::write(dir.path().join("base.txt"), "base\n").unwrap();
        git(dir.path(), &["add", "."]);
        git(dir.path(), &["commit", "-q", "-m", "base"]);
        dir
    }

    fn record(
        repo: &Path,
        id: &str,
        status: CampaignStatus,
        config: &CampaignConfig,
    ) -> CampaignRecord {
        CampaignRecord {
            id: id.to_string(),
            repo_root: canonical_repo(repo),
            feature: id.to_string(),
            integration_branch: format!("integration/{id}"),
            worktree_path: repo
                .join(".loops/campaigns")
                .join(id)
                .to_string_lossy()
                .to_string(),
            status: status.as_str().to_string(),
            max_parallel: config.max_parallel,
            config_json: serde_json::to_string(config).unwrap(),
            created_at_ms: 1,
            updated_at_ms: 1,
        }
    }

    #[test]
    fn help_lists_subcommands_and_run_flags() {
        let cmd = Wrapper::command();
        let names: Vec<_> = cmd
            .get_subcommands()
            .map(|sub| sub.get_name().to_string())
            .collect();
        assert_eq!(names, ["run", "status", "pause", "resume", "stop"]);

        let run = cmd.find_subcommand("run").unwrap();
        let longs: Vec<_> = run
            .get_arguments()
            .filter_map(|arg| arg.get_long())
            .collect();
        for flag in [
            "max-parallel",
            "auto-merge",
            "from-ref",
            "interactive",
            "detach",
        ] {
            assert!(longs.contains(&flag), "run is missing --{flag}: {longs:?}");
        }
        let status = cmd.find_subcommand("status").unwrap();
        assert!(status
            .get_arguments()
            .filter_map(|arg| arg.get_long())
            .any(|flag| flag == "json"));
    }

    #[test]
    fn parses_run_flags_and_options() {
        let parsed = Wrapper::try_parse_from([
            "campaign",
            "run",
            "feat",
            "--max-parallel",
            "3",
            "--auto-merge",
            "--from-ref",
            "origin/main",
            "--interactive",
            "--detach",
        ])
        .unwrap();
        match parsed.cmd {
            CampaignCommands::Run {
                campaign,
                max_parallel,
                auto_merge,
                from_ref,
                interactive,
                detach,
            } => {
                assert_eq!(campaign, "feat");
                assert_eq!(max_parallel, Some(3));
                assert!(auto_merge);
                assert_eq!(from_ref.as_deref(), Some("origin/main"));
                assert!(interactive);
                assert!(detach);
            }
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn status_lists_and_serializes_campaigns_for_the_current_repo() {
        let dir = repo();
        let store = OrchStore::open_in_memory().unwrap();
        let config = CampaignConfig {
            feature: "feat".into(),
            last_summary: Some("1 PASS mergeados".into()),
            decisions: vec![CampaignDecision {
                ticket_id: "feat/02".into(),
                kind: "gate_failed".into(),
                message: "gate vermelho".into(),
            }],
            ..Default::default()
        };
        store
            .upsert_campaign(&record(
                dir.path(),
                "feat",
                CampaignStatus::NeedsDecision,
                &config,
            ))
            .unwrap();
        let stopped = RefCell::new(Vec::new());
        let spawned = RefCell::new(Vec::new());
        let stop = |id: &str| -> Result<()> {
            stopped.borrow_mut().push(id.to_string());
            Ok(())
        };
        let spawn = |_: &Path, bg: &BackgroundCampaign| -> Result<()> {
            spawned.borrow_mut().push(bg.clone());
            Ok(())
        };
        let hooks = Hooks {
            stop_loop: &stop,
            spawn_background: &spawn,
        };
        let dispatcher = fixed_dispatcher(LoopOutcome::pass("r", "loop/r"));

        let mut out = Vec::new();
        run_command(
            dir.path(),
            &dir.path().join("state"),
            &store,
            CampaignCommands::Status {
                campaign: None,
                json: false,
            },
            &dispatcher,
            &hooks,
            &mut out,
        )
        .unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("feat\tneeds_decision\tfeat"), "{text}");

        let mut out = Vec::new();
        run_command(
            dir.path(),
            &dir.path().join("state"),
            &store,
            CampaignCommands::Status {
                campaign: Some("feat".into()),
                json: true,
            },
            &dispatcher,
            &hooks,
            &mut out,
        )
        .unwrap();
        let value: serde_json::Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(value["status"], "needs_decision");
        assert_eq!(value["config"]["last_summary"], "1 PASS mergeados");
        assert_eq!(value["config"]["decisions"][0]["ticket_id"], "feat/02");
    }

    #[test]
    fn pause_and_stop_stop_active_loops_and_persist_status() {
        let dir = repo();
        let store = OrchStore::open_in_memory().unwrap();
        let config = CampaignConfig::default();
        store
            .upsert_campaign(&record(
                dir.path(),
                "feat",
                CampaignStatus::Running,
                &config,
            ))
            .unwrap();
        let ticket = TicketRecord {
            id: "feat/01".into(),
            repo_root: canonical_repo(dir.path()),
            feature: "feat".into(),
            title: "01".into(),
            status: TicketStatus::Running,
            blocked_by: Vec::new(),
            files: Vec::new(),
            workflow: None,
            gate_cmds: Vec::new(),
            domain: Vec::new(),
            priority: "normal".into(),
            source_path: None,
            content_hash: None,
            briefing_md: String::new(),
            active_loop_run_id: Some("loop-1".into()),
            last_cycle: None,
            last_stage: None,
            last_verdict: None,
            summary_md: None,
            worktree_path: None,
            created_at_ms: 1,
            updated_at_ms: 1,
        };
        store.create_ticket(&ticket).unwrap();

        let stopped = RefCell::new(Vec::new());
        let statuses_when_stopping = RefCell::new(Vec::new());
        let spawned = RefCell::new(Vec::new());
        let stop = |id: &str| -> Result<()> {
            stopped.borrow_mut().push(id.to_string());
            statuses_when_stopping
                .borrow_mut()
                .push(store.get_campaign("feat").unwrap().unwrap().status);
            Ok(())
        };
        let spawn = |_: &Path, bg: &BackgroundCampaign| -> Result<()> {
            spawned.borrow_mut().push(bg.clone());
            Ok(())
        };
        let hooks = Hooks {
            stop_loop: &stop,
            spawn_background: &spawn,
        };
        let dispatcher = fixed_dispatcher(LoopOutcome::pass("r", "loop/r"));

        let mut out = Vec::new();
        run_command(
            dir.path(),
            &dir.path().join("state"),
            &store,
            CampaignCommands::Pause {
                campaign: "feat".into(),
            },
            &dispatcher,
            &hooks,
            &mut out,
        )
        .unwrap();
        assert_eq!(*stopped.borrow(), vec!["loop-1".to_string()]);
        assert_eq!(*statuses_when_stopping.borrow(), vec!["paused".to_string()]);
        assert_eq!(
            store.get_campaign("feat").unwrap().unwrap().status,
            "paused"
        );
        let ticket = store.get_ticket("feat/01").unwrap().unwrap();
        assert_eq!(ticket.status, TicketStatus::Ready);
        assert!(ticket.active_loop_run_id.is_none());

        store
            .update_campaign("feat", "running", None, None, 2)
            .unwrap();
        store
            .update_ticket(
                "feat/01",
                &TicketPatch {
                    status: Some(TicketStatus::Running),
                    active_loop_run_id: Some(Some("loop-2".into())),
                    ..Default::default()
                },
                3,
            )
            .unwrap();
        let mut out = Vec::new();
        run_command(
            dir.path(),
            &dir.path().join("state"),
            &store,
            CampaignCommands::Stop {
                campaign: "feat".into(),
            },
            &dispatcher,
            &hooks,
            &mut out,
        )
        .unwrap();
        assert_eq!(
            store.get_campaign("feat").unwrap().unwrap().status,
            "cancelled"
        );
        assert_eq!(
            *stopped.borrow(),
            vec!["loop-1".to_string(), "loop-2".to_string()]
        );
        assert_eq!(
            *statuses_when_stopping.borrow(),
            vec!["paused".to_string(), "cancelled".to_string()]
        );
    }

    #[test]
    fn subprocess_dispatcher_cleans_the_state_dir_workspace_not_the_repo_registry() {
        let state = run_state_dir(Path::new("/state"), "camp-01-0");
        assert_eq!(state, Path::new("/state/loops/camp-01-0"));
        assert_ne!(state, Path::new("/repo/.loops/runs/camp-01-0"));
    }

    #[test]
    fn detached_run_spawns_with_the_same_flags() {
        let dir = repo();
        let store = OrchStore::open_in_memory().unwrap();
        let stopped = RefCell::new(Vec::new());
        let spawned = RefCell::new(Vec::new());
        let stop = |id: &str| -> Result<()> {
            stopped.borrow_mut().push(id.to_string());
            Ok(())
        };
        let spawn = |_: &Path, bg: &BackgroundCampaign| -> Result<()> {
            spawned.borrow_mut().push(bg.clone());
            Ok(())
        };
        let hooks = Hooks {
            stop_loop: &stop,
            spawn_background: &spawn,
        };
        let dispatcher = fixed_dispatcher(LoopOutcome::pass("r", "loop/r"));
        let mut out = Vec::new();
        run_command(
            dir.path(),
            &dir.path().join("state"),
            &store,
            CampaignCommands::Run {
                campaign: "feat".into(),
                max_parallel: Some(4),
                auto_merge: true,
                from_ref: Some("main".into()),
                interactive: true,
                detach: true,
            },
            &dispatcher,
            &hooks,
            &mut out,
        )
        .unwrap();
        assert_eq!(String::from_utf8(out).unwrap(), "feat\n");
        assert_eq!(
            *spawned.borrow(),
            vec![BackgroundCampaign {
                campaign: "feat".into(),
                max_parallel: Some(4),
                auto_merge: true,
                from_ref: Some("main".into()),
                interactive: true,
            }]
        );
    }

    #[test]
    fn allocated_run_id_is_unique_bounded_and_valid() {
        let dir = repo();
        let state = dir.path().join("state");
        // Long campaign + ticket ids that would exceed the 64-char limit when concatenated.
        let suggested = format!("{}-{}", "c".repeat(64), "t".repeat(64));

        let first = allocate_run_id(dir.path(), &state, &suggested);
        assert!(
            crate::loops::cli::validate_run_id(&first).is_ok(),
            "invalid run id: {first}"
        );
        assert!(first.len() <= MAX_RUN_ID_LEN);

        fs::create_dir_all(dir.path().join(".loops/runs").join(&first)).unwrap();
        let second = allocate_run_id(dir.path(), &state, &suggested);
        assert_ne!(first, second, "a registered repo run must not be reused");
        assert!(
            crate::loops::cli::validate_run_id(&second).is_ok(),
            "invalid run id: {second}"
        );

        fs::create_dir_all(state.join("loops").join(&second)).unwrap();
        let third = allocate_run_id(dir.path(), &state, &suggested);
        assert_ne!(third, first);
        assert_ne!(third, second, "a state-dir workspace must not be reused");
        assert!(
            crate::loops::cli::validate_run_id(&third).is_ok(),
            "invalid run id: {third}"
        );
    }

    #[test]
    fn loop_run_args_use_ticket_workflow_and_base_ref() {
        let ticket = TicketRecord {
            id: "feat/01".into(),
            repo_root: String::new(),
            feature: "feat".into(),
            title: "01".into(),
            status: TicketStatus::Ready,
            blocked_by: Vec::new(),
            files: Vec::new(),
            workflow: Some("worker-reviewer".into()),
            gate_cmds: Vec::new(),
            domain: Vec::new(),
            priority: "normal".into(),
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
        let request = LoopDispatch {
            campaign_id: "feat".into(),
            run_id: "feat-01-0".into(),
            repo_root: PathBuf::from("/repo"),
            feature: "feat".into(),
            integration_branch: "integration/feat".into(),
            integration_worktree: PathBuf::from("/repo/.loops/campaigns/feat"),
            base_ref: "integration/feat".into(),
            ticket,
        };
        let args = loop_run_args(&request, "feat-01-0", true);
        assert_eq!(
            args,
            vec![
                "loop",
                "run",
                "worker-reviewer",
                "--ticket",
                "feat/01",
                "--from-ref",
                "integration/feat",
                "--run-id",
                "feat-01-0",
                "--commit-on-pass",
                "--interactive",
            ]
        );
    }

    #[test]
    fn campaign_run_rejects_dependency_cycles_even_with_detach() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        let state = tmp.path().join("state");
        fs::create_dir_all(&repo).unwrap();
        fs::create_dir_all(&state).unwrap();
        let repo_canon = fs::canonicalize(&repo)
            .unwrap()
            .to_string_lossy()
            .to_string();
        let store = OrchStore::open_in_memory().unwrap();
        for (id, dep) in [("cyc/01", "cyc/02"), ("cyc/02", "cyc/01")] {
            store
                .create_ticket(&TicketRecord {
                    id: id.into(),
                    repo_root: repo_canon.clone(),
                    feature: "cyc".into(),
                    title: id.into(),
                    status: TicketStatus::Ready,
                    blocked_by: vec![dep.into()],
                    files: vec![],
                    workflow: None,
                    gate_cmds: vec![],
                    domain: vec![],
                    priority: "normal".into(),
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
                })
                .unwrap();
        }

        let spawned = std::cell::Cell::new(false);
        let hooks = Hooks {
            stop_loop: &|_| Ok(()),
            spawn_background: &|_, _| {
                spawned.set(true);
                Ok(())
            },
        };
        let mut out = Vec::new();
        let err = run_command(
            &repo,
            &state,
            &store,
            CampaignCommands::Run {
                campaign: "cyc".into(),
                max_parallel: Some(2),
                auto_merge: false,
                from_ref: None,
                interactive: false,
                detach: true,
            },
            &SubprocessLoopDispatcher::new(&repo, &state, false),
            &hooks,
            &mut out,
        )
        .unwrap_err();
        assert!(err.to_string().contains("ciclo"), "{err:#}");
        assert!(!spawned.get(), "detach must not spawn when DAG has a cycle");
    }

    #[test]
    fn stop_active_loops_skips_non_running_tickets_with_stale_run_id() {
        let store = OrchStore::open_in_memory().unwrap();
        let mk = |id: &str, status: TicketStatus, run_id: Option<&str>| TicketRecord {
            id: id.into(),
            repo_root: "/repo".into(),
            feature: "feat".into(),
            title: id.into(),
            status,
            blocked_by: vec![],
            files: vec![],
            workflow: None,
            gate_cmds: vec![],
            domain: vec![],
            priority: "normal".into(),
            source_path: None,
            content_hash: None,
            briefing_md: String::new(),
            active_loop_run_id: run_id.map(str::to_string),
            last_cycle: None,
            last_stage: None,
            last_verdict: None,
            summary_md: None,
            worktree_path: None,
            created_at_ms: 1,
            updated_at_ms: 1,
        };
        store
            .create_ticket(&mk("feat/01", TicketStatus::Running, Some("run-live")))
            .unwrap();
        store
            .create_ticket(&mk(
                "feat/02",
                TicketStatus::NeedsDecision,
                Some("run-done"),
            ))
            .unwrap();
        store
            .create_ticket(&mk("feat/03", TicketStatus::Failed, Some("run-fail")))
            .unwrap();

        let record = CampaignRecord {
            id: "feat".into(),
            repo_root: "/repo".into(),
            feature: "feat".into(),
            integration_branch: "integration/feat".into(),
            worktree_path: "/repo/.loops/campaigns/feat".into(),
            status: "paused".into(),
            max_parallel: 2,
            config_json: "{}".into(),
            created_at_ms: 1,
            updated_at_ms: 1,
        };
        let stopped_ids = std::cell::RefCell::new(Vec::new());
        let hooks = Hooks {
            stop_loop: &|id| {
                stopped_ids.borrow_mut().push(id.to_string());
                Ok(())
            },
            spawn_background: &|_, _| Ok(()),
        };
        let count = stop_active_loops(&store, &record, &hooks).unwrap();
        assert_eq!(count, 1);
        assert_eq!(*stopped_ids.borrow(), vec!["run-live".to_string()]);
    }
    fn campaign_exec(
        stage_id: &str,
        role: &str,
        outcome: &str,
        verdict: Option<crate::loops::verdict::Verdict>,
    ) -> crate::loops::state::Execution {
        crate::loops::state::Execution {
            cycle: 1,
            stage_id: stage_id.to_string(),
            role: role.to_string(),
            provider: None,
            model: None,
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
            error: None,
            log_file: None,
            stop: None,
            tool_silence: None,
            tool_extensions: None,
            confidence: None,
            gate_retry: None,
        }
    }

    #[test]
    fn campaign_review_approved_accepts_critic_pass_after_reviewer_escalate() {
        use crate::loops::verdict::Verdict;
        let escalated_then_critic_pass = vec![
            campaign_exec("review", "reviewer", "ESCALATE", Some(Verdict::Escalate)),
            campaign_exec("critic", "critic", "PASS", Some(Verdict::Pass)),
        ];
        assert_eq!(
            review_verdict_approved(&escalated_then_critic_pass),
            (true, true)
        );

        let critic_skipped_after_review_pass = vec![
            campaign_exec("review", "reviewer", "PASS", Some(Verdict::Pass)),
            campaign_exec("critic", "critic", "SKIPPED", None),
        ];
        assert_eq!(
            review_verdict_approved(&critic_skipped_after_review_pass),
            (true, true)
        );

        let critic_retry_after_review_pass = vec![
            campaign_exec("review", "reviewer", "PASS", Some(Verdict::Pass)),
            campaign_exec("critic", "critic", "RETRY", Some(Verdict::Retry)),
        ];
        assert_eq!(
            review_verdict_approved(&critic_retry_after_review_pass),
            (true, false)
        );

        let only_skipped = vec![campaign_exec("critic", "critic", "SKIPPED", None)];
        assert_eq!(review_verdict_approved(&only_skipped), (false, false));
    }
}
