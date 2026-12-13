//! Deterministic campaign DAG and the opt-in `[campaign.auto_merge]` policy.
//!
//! A campaign owns one integration branch/worktree (`integration/<campaign>` by default) and
//! dispatches ready tickets whose dependencies are already `merged`/`done`. The dispatcher is a
//! trait so the DAG, merge safety, rollback, cleanup, and resume paths are testable without a
//! model. Merging is always local: this module never runs `git push` and refuses `main`, `master`,
//! and any branch outside the configured integration prefix.

use crate::loops::config::{
    normalize_integration_prefix, validate_integration_branch, CampaignAutoMergeConfig,
    ProjectCampaignConfig, AUTO_MERGE_GATE_GREEN, AUTO_MERGE_NO_CONFLICTS,
    AUTO_MERGE_REVIEW_APPROVED, AUTO_MERGE_SCOPE_OK, DEFAULT_AUTO_RESUME_TOOL_TIMEOUTS,
    DEFAULT_CAMPAIGN_MAX_PARALLEL, DEFAULT_INTEGRATION_PREFIX,
};
use crate::loops::disk::{clean_run_state_after_merge, remove_run_state_all};
use crate::loops::heavy_queue::{AcquireOutcome, HeavyQueue};
use crate::loops::infra::{self, PauseLatch};
use crate::loops::state::{FailureKind, RunStatus};
use crate::loops::workflow::Provider;
use crate::orch::store::{CampaignRecord, OrchStore};
use crate::tickets::markdown::{mark_ticket_status_file, parse_ticket_markdown};
use crate::tickets::{TicketPatch, TicketRecord, TicketStatus};
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::str::FromStr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

static DISPATCH_SEQ: AtomicU64 = AtomicU64::new(0);

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CampaignStatus {
    #[default]
    Running,
    Paused,
    Completed,
    NeedsDecision,
    Cancelled,
}

impl CampaignStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Paused => "paused",
            Self::Completed => "completed",
            Self::NeedsDecision => "needs_decision",
            Self::Cancelled => "cancelled",
        }
    }

    pub fn is_terminal(self) -> bool {
        matches!(
            self,
            Self::Completed | Self::NeedsDecision | Self::Cancelled
        )
    }
}

impl std::fmt::Display for CampaignStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for CampaignStatus {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "running" => Ok(Self::Running),
            "paused" => Ok(Self::Paused),
            "completed" | "done" => Ok(Self::Completed),
            "needs_decision" | "needs-decision" => Ok(Self::NeedsDecision),
            "cancelled" | "canceled" => Ok(Self::Cancelled),
            other => bail!("status de campanha desconhecido: '{other}'"),
        }
    }
}

/// One escalated/blocked ticket recorded in the campaign's durable config and aggregate summary.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CampaignDecision {
    pub ticket_id: String,
    pub kind: String,
    pub message: String,
}

/// Policy and bookkeeping persisted in `campaigns.config_json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct CampaignConfig {
    pub feature: String,
    pub from_ref: Option<String>,
    pub max_parallel: u32,
    pub auto_resume_tool_timeouts: u32,
    pub integration_prefix: String,
    pub auto_merge: CampaignAutoMergeConfig,
    pub last_summary: Option<String>,
    pub decisions: Vec<CampaignDecision>,
}

impl Default for CampaignConfig {
    fn default() -> Self {
        Self {
            feature: String::new(),
            from_ref: None,
            max_parallel: DEFAULT_CAMPAIGN_MAX_PARALLEL,
            auto_resume_tool_timeouts: DEFAULT_AUTO_RESUME_TOOL_TIMEOUTS,
            integration_prefix: DEFAULT_INTEGRATION_PREFIX.to_string(),
            auto_merge: CampaignAutoMergeConfig::default(),
            last_summary: None,
            decisions: Vec::new(),
        }
    }
}

/// Caller-facing options for starting a campaign. Project config is mapped into this by
/// [`CampaignOptions::from_project_config`].
#[derive(Debug, Clone)]
pub struct CampaignOptions {
    pub id: String,
    pub feature: String,
    pub from_ref: Option<String>,
    pub max_parallel: u32,
    pub auto_resume_tool_timeouts: u32,
    pub integration_prefix: String,
    pub auto_merge: CampaignAutoMergeConfig,
    pub state_dir: Option<PathBuf>,
    /// Optional explicit worktree path; defaults to `<repo>/.loops/campaigns/<id>`.
    pub worktree_path: Option<PathBuf>,
}

impl CampaignOptions {
    pub fn new(id: impl Into<String>, feature: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            feature: feature.into(),
            from_ref: None,
            max_parallel: DEFAULT_CAMPAIGN_MAX_PARALLEL,
            auto_resume_tool_timeouts: DEFAULT_AUTO_RESUME_TOOL_TIMEOUTS,
            integration_prefix: DEFAULT_INTEGRATION_PREFIX.to_string(),
            auto_merge: CampaignAutoMergeConfig::default(),
            state_dir: None,
            worktree_path: None,
        }
    }

    pub fn from_project_config(
        id: impl Into<String>,
        feature: impl Into<String>,
        project: Option<&ProjectCampaignConfig>,
    ) -> Result<Self> {
        let mut options = Self::new(id, feature);
        if let Some(project) = project {
            if let Some(max_parallel) = project.max_parallel {
                options.max_parallel = max_parallel;
            }
            if let Some(limit) = project.auto_resume_tool_timeouts {
                options.auto_resume_tool_timeouts = limit;
            }
            options.integration_prefix = project.integration_prefix()?;
            if let Some(policy) = &project.auto_merge {
                options.auto_merge = policy.clone();
            }
        }
        options.auto_merge.validate(&options.integration_prefix)?;
        Ok(options)
    }

    pub fn with_state_dir(mut self, state_dir: impl Into<PathBuf>) -> Self {
        self.state_dir = Some(state_dir.into());
        self
    }

    pub fn with_from_ref(mut self, from_ref: impl Into<String>) -> Self {
        self.from_ref = Some(from_ref.into());
        self
    }

    fn persisted_config(&self) -> Result<CampaignConfig> {
        Ok(CampaignConfig {
            feature: self.feature.clone(),
            from_ref: self.from_ref.clone(),
            max_parallel: self.max_parallel.max(1),
            auto_resume_tool_timeouts: self.auto_resume_tool_timeouts,
            integration_prefix: normalize_integration_prefix(&self.integration_prefix)?,
            auto_merge: self.auto_merge.clone(),
            last_summary: None,
            decisions: Vec::new(),
        })
    }
}

/// A ready ticket handed to the injected loop runner.
#[derive(Debug, Clone)]
pub struct LoopDispatch {
    pub campaign_id: String,
    /// Suggested unique run id when the dispatcher wants to reuse the campaign naming.
    pub run_id: String,
    pub repo_root: PathBuf,
    pub feature: String,
    pub integration_branch: String,
    pub integration_worktree: PathBuf,
    /// Ref the loop branch should start from (the integration branch tip).
    pub base_ref: String,
    pub ticket: TicketRecord,
}

/// Result of one loop dispatch. `PASS` carries the evidence the auto-merge policy requires.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoopOutcome {
    pub run_id: String,
    pub status: RunStatus,
    pub failure_kind: Option<FailureKind>,
    pub branch: Option<String>,
    pub commit_sha: Option<String>,
    pub gate_green: bool,
    pub review_approved: bool,
    pub scope_ok: bool,
    pub unsandboxed: bool,
    pub summary: Option<String>,
    /// Actual `<state>/loops/<run_id>` when the dispatcher wants cleanup to target it directly.
    pub run_state_dir: Option<PathBuf>,
    pub workspace_path: Option<PathBuf>,
}

impl LoopOutcome {
    fn new(run_id: impl Into<String>, status: RunStatus) -> Self {
        Self {
            run_id: run_id.into(),
            status,
            failure_kind: None,
            branch: None,
            commit_sha: None,
            gate_green: false,
            review_approved: false,
            scope_ok: false,
            unsandboxed: false,
            summary: None,
            run_state_dir: None,
            workspace_path: None,
        }
    }

    pub fn pass(run_id: impl Into<String>, branch: impl Into<String>) -> Self {
        let mut outcome = Self::new(run_id, RunStatus::Pass);
        outcome.branch = Some(branch.into());
        outcome.gate_green = true;
        outcome.review_approved = true;
        outcome.scope_ok = true;
        outcome
    }

    pub fn tool_timeout(run_id: impl Into<String>) -> Self {
        let mut outcome = Self::new(run_id, RunStatus::Error);
        outcome.failure_kind = Some(FailureKind::ToolTimeout);
        outcome.summary = Some("tool_timeout".to_string());
        outcome
    }

    pub fn paused(run_id: impl Into<String>, reason: impl Into<String>) -> Self {
        let mut outcome = Self::new(run_id, RunStatus::Paused);
        outcome.failure_kind = Some(FailureKind::Infra);
        outcome.summary = Some(reason.into());
        outcome
    }

    pub fn needs_decision(
        run_id: impl Into<String>,
        kind: FailureKind,
        reason: impl Into<String>,
    ) -> Self {
        let mut outcome = Self::new(run_id, RunStatus::Escalate);
        outcome.failure_kind = Some(kind);
        outcome.summary = Some(reason.into());
        outcome
    }

    pub fn with_branch(mut self, branch: impl Into<String>) -> Self {
        self.branch = Some(branch.into());
        self
    }

    pub fn with_run_state_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.run_state_dir = Some(dir.into());
        self
    }

    pub fn with_workspace(mut self, dir: impl Into<PathBuf>) -> Self {
        self.workspace_path = Some(dir.into());
        self
    }

    pub fn with_unsandboxed(mut self, unsandboxed: bool) -> Self {
        self.unsandboxed = unsandboxed;
        self
    }

    pub fn with_gate_flags(
        mut self,
        gate_green: bool,
        review_approved: bool,
        scope_ok: bool,
    ) -> Self {
        self.gate_green = gate_green;
        self.review_approved = review_approved;
        self.scope_ok = scope_ok;
        self
    }

    fn reason(&self) -> String {
        self.summary
            .clone()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| self.failure_kind.map(|k| k.as_str().to_string()))
            .unwrap_or_else(|| self.status.as_str().to_ascii_lowercase())
    }
}

/// Injected loop runner. Tests provide a deterministic implementation; production wiring is the
/// CLI ticket that follows this one.
pub trait LoopDispatcher: Send + Sync {
    fn dispatch(&self, request: &LoopDispatch) -> Result<LoopOutcome>;

    /// Providers a wave may use. Used to honor provider-scoped infra latches.
    fn providers(&self) -> Vec<Provider> {
        Vec::new()
    }
}

/// Notification hook for decisions and pauses. The default is intentionally silent.
pub trait CampaignNotifier: Send + Sync {
    fn notify(&self, notice: &CampaignNotice);
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CampaignNotice {
    pub campaign_id: String,
    pub ticket_id: Option<String>,
    pub kind: String,
    pub message: String,
}

pub struct NoopCampaignNotifier;

impl CampaignNotifier for NoopCampaignNotifier {
    fn notify(&self, _notice: &CampaignNotice) {}
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct CampaignRunReport {
    pub campaign_id: String,
    pub status: CampaignStatus,
    pub merged: Vec<String>,
    pub completed: Vec<String>,
    pub resumed: Vec<String>,
    pub decisions: Vec<CampaignDecision>,
    pub paused_reason: Option<String>,
    pub summary: String,
}

impl CampaignRunReport {
    fn new(campaign_id: &str) -> Self {
        Self {
            campaign_id: campaign_id.to_string(),
            ..Default::default()
        }
    }
}

pub struct CampaignEngine {
    store: OrchStore,
    repo_root: PathBuf,
    record: CampaignRecord,
    config: CampaignConfig,
    state_dir: Option<PathBuf>,
    notifier: Arc<dyn CampaignNotifier>,
    heavy_queue: Option<Arc<dyn HeavyQueue>>,
}

impl CampaignEngine {
    /// Creates (or replaces) a campaign row, validates the policy, and prepares the integration
    /// worktree from `from_ref` or `HEAD`.
    pub fn start(store: &OrchStore, repo_root: &Path, options: CampaignOptions) -> Result<Self> {
        let id = validate_campaign_id(&options.id)?;
        let prefix = normalize_integration_prefix(&options.integration_prefix)?;
        options.auto_merge.validate(&prefix)?;
        let repo_root_canon = canonical_or_owned(repo_root);
        let tickets = store.list_tickets(
            Some(repo_root_canon.as_str()),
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
        let integration_branch = options.auto_merge.effective_into(&id, &prefix)?;
        let worktree_path = options
            .worktree_path
            .clone()
            .unwrap_or_else(|| default_worktree_path(repo_root, &id));
        let mut config = options.persisted_config()?;
        config.integration_prefix = prefix;
        let now = now_ms();
        let config_json = serde_json::to_string(&config)?;
        let record = store.upsert_campaign(&CampaignRecord {
            id: id.clone(),
            repo_root: repo_root_canon,
            feature: options.feature.clone(),
            integration_branch,
            worktree_path: worktree_path.to_string_lossy().to_string(),
            status: CampaignStatus::Running.as_str().to_string(),
            max_parallel: config.max_parallel,
            config_json,
            created_at_ms: now,
            updated_at_ms: now,
        })?;
        let engine = Self {
            store: store.clone(),
            repo_root: repo_root.to_path_buf(),
            record,
            config,
            state_dir: options.state_dir,
            notifier: Arc::new(NoopCampaignNotifier),
            heavy_queue: None,
        };
        engine.ensure_integration_worktree()?;
        Ok(engine)
    }

    /// Loads a campaign from `orch.db` and marks it running again. The integration worktree is
    /// recreated/reused from the persisted row, which is how a paused DAG resumes.
    pub fn resume(
        store: &OrchStore,
        repo_root: &Path,
        campaign_id: &str,
        state_dir: Option<PathBuf>,
    ) -> Result<Self> {
        let record = store
            .get_campaign(campaign_id)?
            .ok_or_else(|| anyhow::anyhow!("campanha '{campaign_id}' não encontrada em orch.db"))?;
        let config: CampaignConfig = serde_json::from_str(&record.config_json)
            .with_context(|| format!("config_json inválido na campanha '{}'", record.id))?;
        validate_integration_branch(&record.integration_branch, &config.integration_prefix)?;
        config.auto_merge.validate(&config.integration_prefix)?;
        let now = now_ms();
        let config_json = serde_json::to_string(&config)?;
        let record = store
            .update_campaign(
                &record.id,
                CampaignStatus::Running.as_str(),
                Some(config.max_parallel.max(1)),
                Some(&config_json),
                now,
            )?
            .ok_or_else(|| anyhow::anyhow!("campanha '{}' desapareceu ao retomar", record.id))?;
        let engine = Self {
            store: store.clone(),
            repo_root: repo_root.to_path_buf(),
            record,
            config,
            state_dir,
            notifier: Arc::new(NoopCampaignNotifier),
            heavy_queue: None,
        };
        engine.ensure_integration_worktree()?;
        Ok(engine)
    }

    pub fn with_notifier(mut self, notifier: Arc<dyn CampaignNotifier>) -> Self {
        self.notifier = notifier;
        self
    }

    pub fn with_heavy_queue(mut self, queue: Arc<dyn HeavyQueue>) -> Self {
        self.heavy_queue = Some(queue);
        self
    }

    pub fn id(&self) -> &str {
        &self.record.id
    }

    pub fn record(&self) -> &CampaignRecord {
        &self.record
    }

    pub fn config(&self) -> &CampaignConfig {
        &self.config
    }

    pub fn campaign_status(&self) -> Result<CampaignStatus> {
        CampaignStatus::from_str(&self.record.status)
    }

    pub fn integration_worktree(&self) -> PathBuf {
        PathBuf::from(&self.record.worktree_path)
    }

    pub fn ensure_integration_worktree(&self) -> Result<()> {
        let branch = &self.record.integration_branch;
        validate_integration_branch(branch, &self.config.integration_prefix)?;
        let worktree = self.integration_worktree();
        if worktree.exists() {
            if !worktree.join(".git").exists() {
                bail!(
                    "worktree de integração {} existe mas não é um worktree git",
                    worktree.display()
                );
            }
            let current = git_stdout(&worktree, &["rev-parse", "--abbrev-ref", "HEAD"])?;
            if current.trim() != branch {
                bail!(
                    "worktree de integração {} está em '{}', esperado '{}'",
                    worktree.display(),
                    current.trim(),
                    branch
                );
            }
            return Ok(());
        }
        if let Some(parent) = worktree.parent() {
            fs::create_dir_all(parent).with_context(|| {
                format!("falha ao criar diretório do worktree {}", parent.display())
            })?;
        }
        let branch_exists = git_status(
            &self.repo_root,
            &[
                "rev-parse",
                "--verify",
                "--quiet",
                &format!("refs/heads/{branch}"),
            ],
        )?;
        if branch_exists {
            git_checked(
                &self.repo_root,
                &[
                    "worktree",
                    "add",
                    &worktree.to_string_lossy(),
                    branch.as_str(),
                ],
            )?;
        } else {
            let start = self
                .config
                .from_ref
                .clone()
                .unwrap_or_else(|| "HEAD".to_string());
            if start.starts_with('-') || start.contains('\0') {
                bail!("ref inicial inválida para a campanha: '{start}'");
            }
            git_checked(
                &self.repo_root,
                &["rev-parse", "--verify", &format!("{start}^{{commit}}")],
            )
            .with_context(|| format!("ref inicial '{start}' não existe"))?;
            git_checked(
                &self.repo_root,
                &[
                    "worktree",
                    "add",
                    "-b",
                    branch.as_str(),
                    &worktree.to_string_lossy(),
                    start.as_str(),
                ],
            )?;
        }
        Ok(())
    }

    /// Runs the DAG until it completes, needs a decision, or an infrastructure failure pauses it.
    pub fn run(&mut self, dispatcher: &dyn LoopDispatcher) -> Result<CampaignRunReport> {
        self.ensure_integration_worktree()?;
        self.reset_running_tickets()?;
        let mut report = CampaignRunReport::new(&self.record.id);
        let mut auto_resumes: BTreeMap<String, u32> = BTreeMap::new();

        loop {
            if let Some(requested) = self.requested_campaign_status()? {
                match requested {
                    CampaignStatus::Paused => {
                        report.paused_reason = Some("campanha pausada pela CLI".to_string());
                        return self.finish(report, CampaignStatus::Paused);
                    }
                    CampaignStatus::Cancelled => {
                        return self.finish(report, CampaignStatus::Cancelled);
                    }
                    _ => {}
                }
            }
            if let Some(latch) = self.blocking_latch(dispatcher)? {
                report.paused_reason = Some(format!(
                    "despacho suspenso por pausa de infraestrutura (escopo {}): {}",
                    latch.scope, latch.reason
                ));
                return self.finish(report, CampaignStatus::Paused);
            }

            let repo_root = self.record.repo_root.clone();
            let feature = self.record.feature.clone();
            let tickets =
                self.store
                    .list_tickets(Some(repo_root.as_str()), Some(feature.as_str()), None)?;
            if tickets.is_empty() {
                return self.finish(report, CampaignStatus::Completed);
            }

            if tickets
                .iter()
                .all(|t| t.status.is_terminal() || t.status == TicketStatus::NeedsDecision)
            {
                let status = if report.decisions.is_empty()
                    && tickets
                        .iter()
                        .all(|t| t.status.is_complete() || t.status == TicketStatus::Cancelled)
                {
                    CampaignStatus::Completed
                } else {
                    CampaignStatus::NeedsDecision
                };
                return self.finish(report, status);
            }

            let wave = self.select_wave(&tickets);
            if wave.is_empty() {
                // No runnable ticket and not all done: dependencies cannot progress without a
                // decision (or the only remaining items already need one).
                return self.finish(report, CampaignStatus::NeedsDecision);
            }

            let outcomes = self.dispatch_wave(dispatcher, &wave)?;
            let mut paused_reason = None;
            for (ticket, outcome) in wave.iter().zip(outcomes) {
                let outcome = match outcome {
                    Ok(outcome) => outcome,
                    Err(err) => {
                        let message = format!("{err:#}");
                        if let Some(pause) = infra::classify_error(&message, None) {
                            self.reset_ticket_after_pause(ticket)?;
                            paused_reason = Some(pause.reason.clone());
                            continue;
                        }
                        let decision =
                            self.mark_needs_decision(ticket, FailureKind::Infra, message.clone())?;
                        report.decisions.push(decision);
                        continue;
                    }
                };

                match outcome.status {
                    RunStatus::Pass => {
                        if self.config.auto_merge.enabled {
                            match self.try_auto_merge(ticket, &outcome) {
                                Ok(MergeOutcome::Merged) => report.merged.push(ticket.id.clone()),
                                Ok(MergeOutcome::NeedsDecision(reason)) => {
                                    let decision = self.mark_needs_decision(
                                        ticket,
                                        outcome.failure_kind.unwrap_or(FailureKind::GateFailed),
                                        reason,
                                    )?;
                                    report.decisions.push(decision);
                                }
                                Err(err) => {
                                    let message = format!("{err:#}");
                                    if let Some(pause) = infra::classify_error(&message, None) {
                                        paused_reason = Some(pause.reason.clone());
                                        continue;
                                    }
                                    let decision = self.mark_needs_decision(
                                        ticket,
                                        FailureKind::Infra,
                                        message,
                                    )?;
                                    report.decisions.push(decision);
                                }
                            }
                        } else {
                            self.mark_ticket_terminal(
                                ticket,
                                TicketStatus::Done,
                                "PASS sem auto_merge",
                            )?;
                            report.completed.push(ticket.id.clone());
                            self.release_dependents()?;
                        }
                    }
                    RunStatus::Paused => {
                        self.reset_ticket_after_pause(ticket)?;
                        paused_reason = Some(outcome.reason());
                        continue;
                    }
                    RunStatus::Running => {
                        let decision = self.mark_needs_decision(
                            ticket,
                            FailureKind::Infra,
                            "dispatcher retornou RUNNING para um despacho síncrono".to_string(),
                        )?;
                        report.decisions.push(decision);
                    }
                    RunStatus::Error | RunStatus::Escalate | RunStatus::Cancelled => {
                        if outcome.status == RunStatus::Cancelled {
                            match self.requested_campaign_status()? {
                                Some(CampaignStatus::Paused) => {
                                    // A wave runs concurrently: the other tickets already finished
                                    // and `loop run` persisted them (a PASS becomes
                                    // `needs_decision`). Keep draining this wave before finishing
                                    // paused, otherwise a completed PASS stays unmerged and blocks
                                    // the DAG on `campaign resume`. No new wave is dispatched
                                    // because `paused_reason` returns after this loop.
                                    paused_reason = Some("campanha pausada pela CLI".to_string());
                                    continue;
                                }
                                Some(CampaignStatus::Cancelled) => {
                                    return self.finish(report, CampaignStatus::Cancelled);
                                }
                                _ => {}
                            }
                        }
                        if outcome.failure_kind == Some(FailureKind::ToolTimeout) {
                            let count = auto_resumes.entry(ticket.id.clone()).or_insert(0);
                            if *count < self.config.auto_resume_tool_timeouts {
                                *count += 1;
                                self.reset_ticket_after_pause(ticket)?;
                                report.resumed.push(ticket.id.clone());
                                continue;
                            }
                        }
                        let kind = outcome
                            .failure_kind
                            .or_else(|| FailureKind::for_status(outcome.status))
                            .unwrap_or(FailureKind::Infra);
                        let decision = self.mark_needs_decision(ticket, kind, outcome.reason())?;
                        report.decisions.push(decision);
                    }
                }
            }

            if let Some(reason) = paused_reason {
                report.paused_reason = Some(reason);
                return self.finish(report, CampaignStatus::Paused);
            }
        }
    }

    /// Status set outside this run loop (by `tchelvis campaign pause|stop`). `None` while the
    /// durable row still says `running`, which is the normal case.
    fn requested_campaign_status(&self) -> Result<Option<CampaignStatus>> {
        let Some(record) = self.store.get_campaign(&self.record.id)? else {
            return Ok(None);
        };
        let status = CampaignStatus::from_str(&record.status)?;
        Ok((status != CampaignStatus::Running).then_some(status))
    }

    fn blocking_latch(&self, dispatcher: &dyn LoopDispatcher) -> Result<Option<PauseLatch>> {
        let pauses = self.store.list_infra_pauses()?;
        let providers = dispatcher.providers();
        Ok(infra::blocking_pause(&pauses, &providers).cloned())
    }

    fn finish(
        &mut self,
        mut report: CampaignRunReport,
        status: CampaignStatus,
    ) -> Result<CampaignRunReport> {
        report.status = status;
        report.summary = aggregate_summary(&report);
        self.config.last_summary = Some(report.summary.clone());
        if !report.decisions.is_empty() {
            self.config.decisions = report.decisions.clone();
        }
        let json = serde_json::to_string(&self.config)?;
        let now = now_ms();
        if let Some(record) = self.store.update_campaign(
            &self.record.id,
            status.as_str(),
            Some(self.config.max_parallel.max(1)),
            Some(&json),
            now,
        )? {
            self.record = record;
        } else {
            self.record.status = status.as_str().to_string();
        }
        Ok(report)
    }

    fn reset_running_tickets(&self) -> Result<()> {
        let repo_root = self.record.repo_root.clone();
        let feature = self.record.feature.clone();
        let running = self.store.list_tickets(
            Some(repo_root.as_str()),
            Some(feature.as_str()),
            Some(TicketStatus::Running),
        )?;
        for ticket in running {
            self.reset_ticket_after_pause(&ticket)?;
        }
        Ok(())
    }

    /// A paused/crashed dispatch leaves a ticket `running`; it must become ready again so the
    /// campaign can resume from the persisted row without dropping the ticket.
    fn reset_ticket_after_pause(&self, ticket: &TicketRecord) -> Result<()> {
        let Some(current) = self.store.get_ticket(&ticket.id)? else {
            return Ok(());
        };
        if current.status != TicketStatus::Running {
            return Ok(());
        }
        self.store.update_ticket(
            &ticket.id,
            &TicketPatch {
                status: Some(TicketStatus::Ready),
                active_loop_run_id: Some(None),
                ..Default::default()
            },
            now_ms(),
        )?;
        Ok(())
    }

    fn select_wave(&self, tickets: &[TicketRecord]) -> Vec<TicketRecord> {
        let by_id: BTreeMap<String, &TicketRecord> =
            tickets.iter().map(|t| (t.id.clone(), t)).collect();
        let integration_ids = integration_ticket_ids(tickets);
        let max_parallel = self.config.max_parallel.max(1) as usize;

        let mut running_files: Vec<String> = tickets
            .iter()
            .filter(|t| t.status == TicketStatus::Running)
            .flat_map(|t| t.files.clone())
            .collect();
        let mut selected: Vec<TicketRecord> = Vec::new();

        let mut candidates: Vec<&TicketRecord> = tickets
            .iter()
            .filter(|t| t.status == TicketStatus::Ready)
            .collect();
        candidates.sort_by(|a, b| {
            priority_rank(&a.priority)
                .cmp(&priority_rank(&b.priority))
                .then_with(|| a.id.cmp(&b.id))
        });

        for ticket in candidates {
            if selected.len() >= max_parallel {
                break;
            }
            if !dependencies_complete(ticket, &by_id) {
                continue;
            }
            if integration_ids.contains(&ticket.id)
                && tickets
                    .iter()
                    .any(|other| other.id != ticket.id && !other.status.is_complete())
            {
                continue;
            }
            if files_overlap_any(&ticket.files, &running_files)
                || selected
                    .iter()
                    .any(|chosen| files_overlap(&ticket.files, &chosen.files))
            {
                continue;
            }
            running_files.extend(ticket.files.clone());
            selected.push(ticket.clone());
        }
        selected
    }

    fn dispatch_wave(
        &self,
        dispatcher: &dyn LoopDispatcher,
        wave: &[TicketRecord],
    ) -> Result<Vec<Result<LoopOutcome>>> {
        let worktree = self.integration_worktree();
        let requests: Vec<LoopDispatch> = wave
            .iter()
            .map(|ticket| {
                let seq = DISPATCH_SEQ.fetch_add(1, Ordering::Relaxed);
                LoopDispatch {
                    campaign_id: self.record.id.clone(),
                    run_id: format!(
                        "{}-{}-{seq}",
                        sanitize_component(&self.record.id),
                        sanitize_component(ticket.id.rsplit('/').next().unwrap_or(&ticket.id))
                    ),
                    repo_root: self.repo_root.clone(),
                    feature: self.record.feature.clone(),
                    integration_branch: self.record.integration_branch.clone(),
                    integration_worktree: worktree.clone(),
                    base_ref: self.record.integration_branch.clone(),
                    ticket: ticket.clone(),
                }
            })
            .collect();

        let heavy = self.heavy_queue.clone();
        let results: Vec<Result<LoopOutcome>> = std::thread::scope(|scope| {
            let mut handles = Vec::with_capacity(requests.len());
            for request in requests {
                let heavy = heavy.clone();
                handles.push(scope.spawn(move || -> Result<LoopOutcome> {
                    let _guard = if let Some(queue) = heavy {
                        let cancel = AtomicBool::new(false);
                        match queue.acquire(&cancel, &|| {})? {
                            AcquireOutcome::Acquired(guard) => Some(guard),
                            AcquireOutcome::Cancelled => {
                                let mut outcome =
                                    LoopOutcome::new(request.run_id.clone(), RunStatus::Cancelled);
                                outcome.summary = Some("cancelado na fila pesada".to_string());
                                return Ok(outcome);
                            }
                        }
                    } else {
                        None
                    };
                    dispatcher.dispatch(&request)
                }));
            }
            handles
                .into_iter()
                .map(|handle| {
                    handle
                        .join()
                        .unwrap_or_else(|_| Err(anyhow::anyhow!("dispatcher entrou em pânico")))
                })
                .collect()
        });
        Ok(results)
    }

    fn try_auto_merge(&self, ticket: &TicketRecord, outcome: &LoopOutcome) -> Result<MergeOutcome> {
        let policy = &self.config.auto_merge;
        if outcome.unsandboxed && !policy.allow_unsandboxed_auto_merge {
            return Ok(MergeOutcome::NeedsDecision(
                "run SEM SANDBOX não pode fazer auto_merge (allow_unsandboxed_auto_merge = false)"
                    .to_string(),
            ));
        }
        let target = policy.effective_into(&self.record.id, &self.config.integration_prefix)?;
        if target != self.record.integration_branch {
            return Ok(MergeOutcome::NeedsDecision(format!(
                "into='{target}' difere da branch de integração da campanha '{}'",
                self.record.integration_branch
            )));
        }
        let Some(loop_branch) = outcome
            .branch
            .as_deref()
            .filter(|branch| !branch.trim().is_empty())
        else {
            return Ok(MergeOutcome::NeedsDecision(
                "PASS sem branch de loop para mergear".to_string(),
            ));
        };

        let mut missing = Vec::new();
        if policy.requires(AUTO_MERGE_GATE_GREEN) && !outcome.gate_green {
            missing.push(AUTO_MERGE_GATE_GREEN);
        }
        if policy.requires(AUTO_MERGE_REVIEW_APPROVED) && !outcome.review_approved {
            missing.push(AUTO_MERGE_REVIEW_APPROVED);
        }
        if policy.requires(AUTO_MERGE_SCOPE_OK) && !outcome.scope_ok {
            missing.push(AUTO_MERGE_SCOPE_OK);
        }
        if !missing.is_empty() {
            return Ok(MergeOutcome::NeedsDecision(format!(
                "pré-condições de auto_merge não atendidas: {}",
                missing.join(", ")
            )));
        }

        let worktree = self.integration_worktree();
        if !worktree.is_dir() {
            return Ok(MergeOutcome::NeedsDecision(format!(
                "worktree de integração ausente em {}",
                worktree.display()
            )));
        }
        let branch_exists = git_status(
            &worktree,
            &[
                "rev-parse",
                "--verify",
                "--quiet",
                &format!("{loop_branch}^{{commit}}"),
            ],
        )
        .unwrap_or(false);
        if !branch_exists {
            return Ok(MergeOutcome::NeedsDecision(format!(
                "branch do loop '{loop_branch}' não existe no repositório"
            )));
        }

        let conflicts = match self.branch_has_conflicts(&worktree, loop_branch) {
            Ok(conflicts) => conflicts,
            Err(err) => {
                return Ok(MergeOutcome::NeedsDecision(format!(
                    "não foi possível verificar conflitos: {err:#}"
                )));
            }
        };
        if conflicts {
            return Ok(MergeOutcome::NeedsDecision(format!(
                "conflito ao mergear '{loop_branch}' em '{}'",
                self.record.integration_branch
            )));
        }
        let _ = policy.requires(AUTO_MERGE_NO_CONFLICTS);

        let pre_head = git_stdout(&worktree, &["rev-parse", "HEAD"])?
            .trim()
            .to_string();
        let merge = Command::new("git")
            .arg("-C")
            .arg(&worktree)
            .args([
                "-c",
                "core.hooksPath=/dev/null",
                "-c",
                "user.name=tchelvis-campaign",
                "-c",
                "user.email=campaign@tchelvis.local",
                "merge",
                "--no-ff",
                loop_branch,
            ])
            .env("GIT_TERMINAL_PROMPT", "0")
            .output()
            .with_context(|| "falha ao executar git merge")?;
        if !merge.status.success() {
            let diagnostic = git_diagnostic(&merge);
            let _ = git_status(&worktree, &["merge", "--abort"]);
            let _ = git_status(&worktree, &["reset", "--hard", &pre_head]);
            return Ok(MergeOutcome::NeedsDecision(format!(
                "git merge --no-ff {loop_branch} falhou: {diagnostic}"
            )));
        }

        let ticket_summary = format!("mergeado por campanha {}", self.record.id);
        if let Err(err) = self.update_ticket_source_status(
            ticket,
            &worktree,
            policy.mark_ticket,
            Some(ticket_summary.clone()),
        ) {
            let _ = git_status(&worktree, &["reset", "--hard", &pre_head]);
            return Ok(MergeOutcome::NeedsDecision(format!(
                "falha ao versionar atualização do ticket: {err:#}"
            )));
        }

        if let Some(failure) = run_post_merge_gate(&worktree, &policy.post_merge_gate)? {
            let _ = git_status(&worktree, &["reset", "--hard", &pre_head]);
            return Ok(MergeOutcome::NeedsDecision(failure));
        }

        self.mark_ticket_terminal(
            ticket,
            policy.mark_ticket,
            &format!("auto_merge em {}", self.record.integration_branch),
        )?;
        if policy.clean_workspace_on_merge {
            self.clean_workspace(outcome)?;
        }
        self.release_dependents()?;
        Ok(MergeOutcome::Merged)
    }

    fn branch_has_conflicts(&self, worktree: &Path, branch: &str) -> Result<bool> {
        let out = Command::new("git")
            .arg("-C")
            .arg(worktree)
            .args(["merge-tree", "--write-tree", "HEAD", branch])
            .env("GIT_TERMINAL_PROMPT", "0")
            .output()
            .with_context(|| "falha ao executar git merge-tree")?;
        if out.status.success() {
            return Ok(false);
        }
        if out.status.code() == Some(1) {
            return Ok(true);
        }
        let stderr = String::from_utf8_lossy(&out.stderr);
        if stderr.contains("unknown option") || stderr.contains("unknown switch") {
            // Older git: probe with a no-commit merge and always abort it.
            let pre_head = git_stdout(worktree, &["rev-parse", "HEAD"])?;
            let merge = Command::new("git")
                .arg("-C")
                .arg(worktree)
                .args([
                    "-c",
                    "core.hooksPath=/dev/null",
                    "merge",
                    "--no-commit",
                    "--no-ff",
                    branch,
                ])
                .output()?;
            let conflicted = !merge.status.success();
            let _ = git_status(worktree, &["merge", "--abort"]);
            let _ = git_status(worktree, &["reset", "--hard", pre_head.trim()]);
            return Ok(conflicted);
        }
        bail!(
            "git merge-tree falhou ao verificar '{branch}': {}",
            stderr.trim()
        );
    }

    fn update_ticket_source_status(
        &self,
        ticket: &TicketRecord,
        worktree: &Path,
        status: TicketStatus,
        message: Option<String>,
    ) -> Result<()> {
        let Some(path) = ticket_file_path(ticket, &self.record.repo_root, worktree) else {
            return Ok(());
        };
        mark_ticket_status_file(&path, status)?;
        if path.starts_with(worktree) {
            let rel = path.strip_prefix(worktree).expect("checked");
            git_checked(worktree, &["add", "--", &rel.to_string_lossy()])?;
            let commit = Command::new("git")
                .arg("-C")
                .arg(worktree)
                .args([
                    "-c",
                    "core.hooksPath=/dev/null",
                    "-c",
                    "user.name=tchelvis-campaign",
                    "-c",
                    "user.email=campaign@tchelvis.local",
                    "commit",
                    "-m",
                    &message.unwrap_or_else(|| {
                        format!("chore(campaign): mark ticket {} as {}", ticket.id, status)
                    }),
                    "--",
                    &rel.to_string_lossy(),
                ])
                .output()
                .with_context(|| "falha ao commitar atualização do ticket")?;
            if !commit.status.success() {
                let diagnostic = git_diagnostic(&commit);
                if !diagnostic.contains("nothing to commit")
                    && !diagnostic.contains("nada para fazer commit")
                {
                    bail!("git commit do ticket falhou: {diagnostic}");
                }
            }
        }
        Ok(())
    }

    fn mark_ticket_terminal(
        &self,
        ticket: &TicketRecord,
        status: TicketStatus,
        summary: &str,
    ) -> Result<()> {
        self.store.update_ticket(
            &ticket.id,
            &TicketPatch {
                status: Some(status),
                active_loop_run_id: Some(None),
                summary_md: Some(Some(summary.to_string())),
                ..Default::default()
            },
            now_ms(),
        )?;
        Ok(())
    }

    fn mark_needs_decision(
        &self,
        ticket: &TicketRecord,
        kind: FailureKind,
        message: String,
    ) -> Result<CampaignDecision> {
        let summary = format!("needs_decision ({kind}): {message}");
        self.store.update_ticket(
            &ticket.id,
            &TicketPatch {
                status: Some(TicketStatus::NeedsDecision),
                active_loop_run_id: Some(None),
                summary_md: Some(Some(summary.clone())),
                ..Default::default()
            },
            now_ms(),
        )?;
        // Keep the markdown source in sync when it lives in the main repository. The integration
        // worktree is intentionally left untouched so a failed merge never dirties it.
        if let Some(source) = ticket.source_path.as_deref().map(Path::new) {
            if source.is_file() {
                let worktree = self.integration_worktree();
                if !source.starts_with(&worktree) {
                    let _ = mark_ticket_status_file(source, TicketStatus::NeedsDecision);
                }
            }
        }
        let decision = CampaignDecision {
            ticket_id: ticket.id.clone(),
            kind: kind.as_str().to_string(),
            message: message.clone(),
        };
        let notice = CampaignNotice {
            campaign_id: self.record.id.clone(),
            ticket_id: Some(ticket.id.clone()),
            kind: kind.as_str().to_string(),
            message,
        };
        self.notifier.notify(&notice);
        Ok(decision)
    }

    fn clean_workspace(&self, outcome: &LoopOutcome) -> Result<()> {
        if let Some(dir) = outcome.run_state_dir.as_deref() {
            remove_run_state_all(dir)?;
            let _ = self.store.mark_loop_cleaned(&outcome.run_id, now_ms());
            return Ok(());
        }
        let Some(state_dir) = self.state_dir.as_deref() else {
            return Ok(());
        };
        clean_run_state_after_merge(state_dir, &outcome.run_id)?;
        let _ = self.store.mark_loop_cleaned(&outcome.run_id, now_ms());
        Ok(())
    }

    fn release_dependents(&self) -> Result<()> {
        let repo_root = self.record.repo_root.clone();
        let feature = self.record.feature.clone();
        let tickets = self.store.list_tickets(
            Some(repo_root.as_str()),
            Some(feature.as_str()),
            Some(TicketStatus::Backlog),
        )?;
        let all =
            self.store
                .list_tickets(Some(repo_root.as_str()), Some(feature.as_str()), None)?;
        let by_id: BTreeMap<String, &TicketRecord> =
            all.iter().map(|t| (t.id.clone(), t)).collect();
        for ticket in tickets {
            if dependencies_complete(&ticket, &by_id) {
                self.store.update_ticket(
                    &ticket.id,
                    &TicketPatch {
                        status: Some(TicketStatus::Ready),
                        ..Default::default()
                    },
                    now_ms(),
                )?;
            }
        }
        Ok(())
    }
}

enum MergeOutcome {
    Merged,
    NeedsDecision(String),
}

fn dependencies_complete(ticket: &TicketRecord, by_id: &BTreeMap<String, &TicketRecord>) -> bool {
    ticket.blocked_by.iter().all(|dep| {
        by_id
            .get(dep)
            .is_some_and(|dependency| dependency.status.is_complete())
    })
}

fn integration_ticket_ids(tickets: &[TicketRecord]) -> BTreeSet<String> {
    let all_ids: BTreeSet<&str> = tickets.iter().map(|t| t.id.as_str()).collect();
    let mut ids = BTreeSet::new();
    for ticket in tickets {
        if ticket_declares_integration(ticket) {
            ids.insert(ticket.id.clone());
            continue;
        }
        let others: BTreeSet<&str> = all_ids
            .iter()
            .copied()
            .filter(|id| *id != ticket.id)
            .collect();
        if !others.is_empty()
            && others
                .iter()
                .all(|other| ticket.blocked_by.iter().any(|dep| dep == other))
        {
            ids.insert(ticket.id.clone());
        }
    }
    ids
}

fn ticket_declares_integration(ticket: &TicketRecord) -> bool {
    let Some(path) = ticket.source_path.as_deref() else {
        return false;
    };
    let Ok(raw) = fs::read_to_string(path) else {
        return false;
    };
    parse_ticket_markdown(&raw)
        .ok()
        .and_then(|parsed| parsed.frontmatter.kind)
        .is_some_and(|kind| kind.eq_ignore_ascii_case("integration"))
}

fn priority_rank(priority: &str) -> u8 {
    match priority.trim().to_ascii_lowercase().as_str() {
        "urgent" | "critical" | "high" => 0,
        "normal" | "" => 1,
        "low" => 2,
        _ => 1,
    }
}

fn normalize_rel(path: &str) -> String {
    path.trim()
        .trim_start_matches("./")
        .trim_start_matches('/')
        .replace('\\', "/")
        .trim_end_matches('/')
        .to_string()
}

pub fn files_overlap(left: &[String], right: &[String]) -> bool {
    left.iter().any(|a| {
        let a = normalize_rel(a);
        right.iter().any(|b| {
            let b = normalize_rel(b);
            !a.is_empty()
                && !b.is_empty()
                && (a == b || a.starts_with(&format!("{b}/")) || b.starts_with(&format!("{a}/")))
        })
    })
}

fn files_overlap_any(files: &[String], others: &[String]) -> bool {
    files_overlap(files, others)
}

fn aggregate_summary(report: &CampaignRunReport) -> String {
    let mut parts = vec![format!("{} PASS mergeados", report.merged.len())];
    if !report.completed.is_empty() {
        parts.push(format!(
            "{} PASS concluídos sem merge",
            report.completed.len()
        ));
    }
    for decision in &report.decisions {
        parts.push(format!(
            "ESCALATE: ticket {} ({})",
            short_ticket_id(&decision.ticket_id),
            decision.kind
        ));
    }
    if let Some(reason) = &report.paused_reason {
        parts.push(format!("PAUSADA: {reason}"));
    }
    parts.join(", ")
}

fn short_ticket_id(id: &str) -> &str {
    id.rsplit('/').next().unwrap_or(id)
}

fn run_post_merge_gate(worktree: &Path, commands: &[String]) -> Result<Option<String>> {
    for command in commands {
        let output = Command::new("sh")
            .arg("-c")
            .arg(command)
            .current_dir(worktree)
            .env("GIT_TERMINAL_PROMPT", "0")
            .output()
            .with_context(|| format!("falha ao executar post_merge_gate '{command}'"))?;
        if !output.status.success() {
            let mut diagnostic = String::new();
            let stderr = String::from_utf8_lossy(&output.stderr);
            let stdout = String::from_utf8_lossy(&output.stdout);
            if !stderr.trim().is_empty() {
                diagnostic.push_str(stderr.trim());
            }
            if !stdout.trim().is_empty() {
                if !diagnostic.is_empty() {
                    diagnostic.push_str(": ");
                }
                diagnostic.push_str(stdout.trim());
            }
            return Ok(Some(format!(
                "post_merge_gate falhou ('{command}'), merge revertido{}",
                if diagnostic.is_empty() {
                    String::new()
                } else {
                    format!(": {diagnostic}")
                }
            )));
        }
    }
    Ok(None)
}

fn ticket_file_path(ticket: &TicketRecord, repo_root: &str, worktree: &Path) -> Option<PathBuf> {
    let source = PathBuf::from(ticket.source_path.as_deref()?);
    let repo = PathBuf::from(repo_root);
    let canonical_repo = fs::canonicalize(&repo).ok();
    let rel = source
        .strip_prefix(&repo)
        .ok()
        .map(Path::to_path_buf)
        .or_else(|| {
            canonical_repo
                .as_deref()
                .and_then(|canon| source.strip_prefix(canon).ok().map(Path::to_path_buf))
        });
    if let Some(rel) = rel {
        let in_worktree = worktree.join(&rel);
        if in_worktree.is_file() {
            return Some(in_worktree);
        }
    }
    source.is_file().then_some(source)
}

fn default_worktree_path(repo_root: &Path, campaign_id: &str) -> PathBuf {
    repo_root
        .join(".loops")
        .join("campaigns")
        .join(sanitize_component(campaign_id))
}

fn sanitize_component(raw: &str) -> String {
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
    let cleaned = cleaned.trim_matches('-');
    if cleaned.is_empty() {
        "campaign".to_string()
    } else {
        cleaned.chars().take(64).collect()
    }
}

pub fn validate_campaign_id(raw: &str) -> Result<String> {
    let id = raw.trim();
    if id.is_empty()
        || id.len() > 64
        || !id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        bail!("campaign id inválido '{raw}' (use apenas [a-zA-Z0-9_-], até 64 caracteres)");
    }
    Ok(id.to_string())
}

fn canonical_or_owned(path: &Path) -> String {
    fs::canonicalize(path)
        .unwrap_or_else(|_| path.to_path_buf())
        .to_string_lossy()
        .to_string()
}

fn git_status(dir: &Path, args: &[&str]) -> Result<bool> {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .with_context(|| format!("falha ao executar git {}", args.join(" ")))?;
    Ok(out.status.success())
}

fn git_stdout(dir: &Path, args: &[&str]) -> Result<String> {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .with_context(|| format!("falha ao executar git {}", args.join(" ")))?;
    if !out.status.success() {
        bail!("git {} falhou: {}", args.join(" "), git_diagnostic(&out));
    }
    Ok(String::from_utf8_lossy(&out.stdout).to_string())
}

fn git_checked(dir: &Path, args: &[&str]) -> Result<String> {
    git_stdout(dir, args)
}

fn git_diagnostic(out: &std::process::Output) -> String {
    let stderr = String::from_utf8_lossy(&out.stderr);
    let stdout = String::from_utf8_lossy(&out.stdout);
    let text = if stderr.trim().is_empty() {
        stdout.trim()
    } else {
        stderr.trim()
    };
    if text.is_empty() {
        format!("código {:?}", out.status.code())
    } else {
        text.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::orch::store::LoopRunRecord;
    use std::sync::atomic::AtomicUsize;
    use std::sync::Mutex;
    use std::time::Duration;

    struct RecordingDispatcher {
        branches: Mutex<BTreeMap<String, String>>,
        calls: Mutex<Vec<String>>,
        active: AtomicUsize,
        max_active: AtomicUsize,
        pause_first: AtomicBool,
        timeout_first: AtomicBool,
        seen_integration_files: Mutex<BTreeMap<String, bool>>,
        run_state_dir: Option<PathBuf>,
        sleep: Duration,
    }

    impl RecordingDispatcher {
        fn new(branches: BTreeMap<String, String>) -> Self {
            Self {
                branches: Mutex::new(branches),
                calls: Mutex::new(Vec::new()),
                active: AtomicUsize::new(0),
                max_active: AtomicUsize::new(0),
                pause_first: AtomicBool::new(false),
                timeout_first: AtomicBool::new(false),
                seen_integration_files: Mutex::new(BTreeMap::new()),
                run_state_dir: None,
                sleep: Duration::from_millis(60),
            }
        }

        fn with_run_state_dir(mut self, dir: impl Into<PathBuf>) -> Self {
            self.run_state_dir = Some(dir.into());
            self
        }

        fn calls(&self) -> Vec<String> {
            self.calls.lock().unwrap().clone()
        }

        fn max_active(&self) -> usize {
            self.max_active.load(Ordering::SeqCst)
        }
    }

    impl LoopDispatcher for RecordingDispatcher {
        fn dispatch(&self, request: &LoopDispatch) -> Result<LoopOutcome> {
            let id = request.ticket.id.clone();
            self.calls.lock().unwrap().push(id.clone());
            let now = self.active.fetch_add(1, Ordering::SeqCst) + 1;
            self.max_active.fetch_max(now, Ordering::SeqCst);
            std::thread::sleep(self.sleep);
            self.active.fetch_sub(1, Ordering::SeqCst);

            self.seen_integration_files.lock().unwrap().insert(
                id.clone(),
                request.integration_worktree.join("c.txt").exists(),
            );

            if self.pause_first.swap(false, Ordering::SeqCst) {
                return Ok(LoopOutcome::paused(
                    request.run_id.clone(),
                    "quota esgotada",
                ));
            }
            if self.timeout_first.swap(false, Ordering::SeqCst) {
                return Ok(LoopOutcome::tool_timeout(request.run_id.clone()));
            }
            let branch = self
                .branches
                .lock()
                .unwrap()
                .get(&id)
                .cloned()
                .unwrap_or_else(|| format!("loop/{id}"));
            let outcome = LoopOutcome::pass(request.run_id.clone(), branch);
            Ok(match &self.run_state_dir {
                Some(dir) => outcome.with_run_state_dir(dir.clone()),
                None => outcome,
            })
        }
    }

    struct StaticDispatcher {
        branches: BTreeMap<String, String>,
        pause: bool,
        timeout: bool,
        calls: AtomicUsize,
    }

    impl LoopDispatcher for StaticDispatcher {
        fn dispatch(&self, request: &LoopDispatch) -> Result<LoopOutcome> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            if self.pause {
                return Ok(LoopOutcome::paused(request.run_id.clone(), "ENOSPC"));
            }
            if self.timeout {
                return Ok(LoopOutcome::tool_timeout(request.run_id.clone()));
            }
            let branch = self
                .branches
                .get(&request.ticket.id)
                .cloned()
                .unwrap_or_else(|| format!("loop/{}", request.ticket.id));
            Ok(LoopOutcome::pass(request.run_id.clone(), branch))
        }
    }

    struct PauseWaveDispatcher {
        branches: BTreeMap<String, String>,
        store: OrchStore,
        pause_on: String,
    }

    impl LoopDispatcher for PauseWaveDispatcher {
        fn dispatch(&self, request: &LoopDispatch) -> Result<LoopOutcome> {
            if request.ticket.id == self.pause_on {
                // Simulates `tchelvis campaign pause` while a parallel ticket already finished.
                self.store.update_campaign(
                    &request.campaign_id,
                    CampaignStatus::Paused.as_str(),
                    None,
                    None,
                    now_ms(),
                )?;
                return Ok(LoopOutcome::new(
                    request.run_id.clone(),
                    RunStatus::Cancelled,
                ));
            }
            let branch = self
                .branches
                .get(&request.ticket.id)
                .cloned()
                .unwrap_or_else(|| format!("loop/{}", request.ticket.id));
            Ok(LoopOutcome::pass(request.run_id.clone(), branch))
        }
    }

    fn git(dir: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .env("GIT_AUTHOR_NAME", "test")
            .env("GIT_AUTHOR_EMAIL", "test@example.com")
            .env("GIT_COMMITTER_NAME", "test")
            .env("GIT_COMMITTER_EMAIL", "test@example.com")
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {:?} failed: {}{}",
            args,
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).to_string()
    }

    fn init_repo(tmp: &Path) -> PathBuf {
        let repo = tmp.join("repo");
        fs::create_dir_all(&repo).unwrap();
        git(&repo, &["init", "-q"]);
        git(&repo, &["config", "user.name", "test"]);
        git(&repo, &["config", "user.email", "test@example.com"]);
        fs::write(repo.join("base.txt"), "base\n").unwrap();
        git(&repo, &["add", "."]);
        git(&repo, &["commit", "-q", "-m", "base"]);
        repo
    }

    fn base_branch(repo: &Path) -> String {
        git(repo, &["rev-parse", "--abbrev-ref", "HEAD"])
            .trim()
            .to_string()
    }

    fn branch_commit(repo: &Path, branch: &str, file: &str, contents: &str) -> String {
        let base = base_branch(repo);
        git(repo, &["checkout", "-q", "-b", branch, &base]);
        fs::write(repo.join(file), contents).unwrap();
        git(repo, &["add", file]);
        git(repo, &["commit", "-q", "-m", "change"]);
        git(repo, &["checkout", "-q", &base]);
        branch.to_string()
    }

    fn ticket(id: &str, status: TicketStatus, blocked_by: &[&str], files: &[&str]) -> TicketRecord {
        TicketRecord {
            id: id.to_string(),
            repo_root: String::new(),
            feature: "feat".to_string(),
            title: id.to_string(),
            status,
            blocked_by: blocked_by.iter().map(|s| s.to_string()).collect(),
            files: files.iter().map(|s| s.to_string()).collect(),
            workflow: None,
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

    fn create_ticket(store: &OrchStore, repo: &Path, mut rec: TicketRecord) -> TicketRecord {
        rec.repo_root = canonical_or_owned(repo);
        store.create_ticket(&rec).unwrap()
    }

    fn engine_with(
        store: &OrchStore,
        repo: &Path,
        state_dir: &Path,
        max_parallel: u32,
        enabled: bool,
    ) -> CampaignEngine {
        let mut options = CampaignOptions::new("camp-1", "feat").with_state_dir(state_dir);
        options.max_parallel = max_parallel;
        options.auto_merge.enabled = enabled;
        CampaignEngine::start(store, repo, options).unwrap()
    }

    #[test]
    fn auto_merge_policy_refuses_main_master_and_foreign_branches() {
        let mut policy = CampaignAutoMergeConfig {
            enabled: true,
            into: Some("main".to_string()),
            ..Default::default()
        };
        assert!(policy.validate("integration/").is_err());
        policy.into = Some("master".to_string());
        assert!(policy.validate("integration/").is_err());
        policy.into = Some("release/x".to_string());
        assert!(policy.validate("integration/").is_err());
        policy.into = Some("integration/camp-1".to_string());
        assert_eq!(
            policy.effective_into("camp-1", "integration/").unwrap(),
            "integration/camp-1"
        );
    }

    #[test]
    fn clean_pass_is_merged_no_ff_marks_ticket_and_cleans_workspace() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = init_repo(tmp.path());
        let state = tmp.path().join("state");
        let run_state = state.join("loops").join("run-pass-1");
        fs::create_dir_all(run_state.join("workspace")).unwrap();
        fs::write(run_state.join("workspace/scratch"), "x").unwrap();

        let store = OrchStore::open_in_memory().unwrap();
        let branch = branch_commit(&repo, "loop/pass", "pass.txt", "pass\n");
        create_ticket(
            &store,
            &repo,
            ticket("feat/01", TicketStatus::Ready, &[], &[]),
        );

        // Durable history must survive cleanup.
        store
            .register_loop(&LoopRunRecord {
                run_id: "run-pass-1".to_string(),
                dir: repo
                    .join(".loops/runs/run-pass-1")
                    .to_string_lossy()
                    .to_string(),
                workflow: "worker".to_string(),
                status: "RUNNING".to_string(),
                caller_terminal: None,
                caller_created_ms: None,
                engine_pid: None,
                engine_start_ticks: None,
                orch_run_id: None,
                notify_state: "none".to_string(),
                created_at_ms: 1,
                updated_at_ms: 1,
            })
            .unwrap();

        let mut engine = engine_with(&store, &repo, &state, 1, true);
        let integration = engine.integration_worktree();
        let pre = git(&integration, &["rev-parse", "HEAD"]).trim().to_string();

        let dispatcher =
            RecordingDispatcher::new(BTreeMap::from([("feat/01".to_string(), branch)]))
                .with_run_state_dir(run_state.clone());
        let report = engine.run(&dispatcher).unwrap();
        assert_eq!(report.status, CampaignStatus::Completed, "{report:?}");
        assert_eq!(report.merged, vec!["feat/01"]);
        assert!(report.summary.contains("1 PASS mergeados"));

        let ticket = store.get_ticket("feat/01").unwrap().unwrap();
        assert_eq!(ticket.status, TicketStatus::Merged);
        assert!(integration.join("pass.txt").is_file());
        let parents = git(&integration, &["rev-list", "--parents", "-n1", "HEAD"]);
        assert_eq!(
            parents.split_whitespace().count(),
            3,
            "expected a merge commit"
        );
        assert_ne!(pre, git(&integration, &["rev-parse", "HEAD"]).trim());

        // Cleanup removes the run workspace, keeping the DB row/history.
        assert!(!run_state.exists(), "merged run workspace must be cleaned");
        assert!(store.get_loop_run_history("run-pass-1").unwrap().is_some());
        assert!(!state.join("loops/run-pass-1").exists());
    }

    #[test]
    fn conflict_keeps_integration_intact_and_marks_needs_decision() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = init_repo(tmp.path());
        let base = base_branch(&repo);
        git(&repo, &["checkout", "-q", "-b", "loop/conflict", &base]);
        fs::write(repo.join("base.txt"), "loop\n").unwrap();
        git(&repo, &["add", "base.txt"]);
        git(&repo, &["commit", "-q", "-m", "loop change"]);
        git(&repo, &["checkout", "-q", &base]);
        fs::write(repo.join("base.txt"), "integration\n").unwrap();
        git(&repo, &["add", "base.txt"]);
        git(&repo, &["commit", "-q", "-m", "integration change"]);

        let state = tmp.path().join("state");
        let store = OrchStore::open_in_memory().unwrap();
        create_ticket(
            &store,
            &repo,
            ticket("feat/01", TicketStatus::Ready, &[], &[]),
        );
        let mut engine = engine_with(&store, &repo, &state, 1, true);
        let integration = engine.integration_worktree();
        let pre = git(&integration, &["rev-parse", "HEAD"]).trim().to_string();

        let dispatcher = StaticDispatcher {
            branches: BTreeMap::from([("feat/01".to_string(), "loop/conflict".to_string())]),
            pause: false,
            timeout: false,
            calls: AtomicUsize::new(0),
        };
        let report = engine.run(&dispatcher).unwrap();
        assert_eq!(report.status, CampaignStatus::NeedsDecision, "{report:?}");
        assert!(report.summary.contains("ESCALATE: ticket 01"));
        assert_eq!(
            store.get_ticket("feat/01").unwrap().unwrap().status,
            TicketStatus::NeedsDecision
        );
        assert_eq!(pre, git(&integration, &["rev-parse", "HEAD"]).trim());
        assert!(!integration.join(".git/MERGE_HEAD").exists());
        assert_eq!(
            fs::read_to_string(integration.join("base.txt")).unwrap(),
            "integration\n"
        );
    }

    #[test]
    fn post_merge_gate_failure_rolls_back_the_merge() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = init_repo(tmp.path());
        let state = tmp.path().join("state");
        let store = OrchStore::open_in_memory().unwrap();
        let branch = branch_commit(&repo, "loop/gate", "gate.txt", "gate\n");
        create_ticket(
            &store,
            &repo,
            ticket("feat/01", TicketStatus::Ready, &[], &[]),
        );

        let mut options = CampaignOptions::new("camp-1", "feat").with_state_dir(&state);
        options.max_parallel = 1;
        options.auto_merge.enabled = true;
        options.auto_merge.post_merge_gate = vec!["exit 7".to_string()];
        let mut engine = CampaignEngine::start(&store, &repo, options).unwrap();
        let integration = engine.integration_worktree();
        let pre = git(&integration, &["rev-parse", "HEAD"]).trim().to_string();

        let dispatcher = StaticDispatcher {
            branches: BTreeMap::from([("feat/01".to_string(), branch)]),
            pause: false,
            timeout: false,
            calls: AtomicUsize::new(0),
        };
        let report = engine.run(&dispatcher).unwrap();
        assert_eq!(report.status, CampaignStatus::NeedsDecision, "{report:?}");
        assert!(report
            .decisions
            .iter()
            .any(|d| d.message.contains("post_merge_gate falhou")));
        assert!(store
            .get_ticket("feat/01")
            .unwrap()
            .unwrap()
            .summary_md
            .unwrap_or_default()
            .contains("post_merge_gate falhou"));
        assert_eq!(
            store.get_ticket("feat/01").unwrap().unwrap().status,
            TicketStatus::NeedsDecision
        );
        assert_eq!(pre, git(&integration, &["rev-parse", "HEAD"]).trim());
        assert!(!integration.join("gate.txt").exists());
    }

    #[test]
    fn dag_runs_parallel_wave_respects_files_and_waits_for_integration_ticket() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = init_repo(tmp.path());
        let state = tmp.path().join("state");
        let store = OrchStore::open_in_memory().unwrap();
        let b1 = branch_commit(&repo, "loop/01", "a.txt", "a\n");
        let b2 = branch_commit(&repo, "loop/02", "b.txt", "b\n");
        let b3 = branch_commit(&repo, "loop/03", "c.txt", "c\n");
        let b4 = branch_commit(&repo, "loop/04", "integration.txt", "done\n");

        create_ticket(
            &store,
            &repo,
            ticket("feat/01", TicketStatus::Ready, &[], &["a.txt"]),
        );
        create_ticket(
            &store,
            &repo,
            ticket("feat/02", TicketStatus::Ready, &[], &["b.txt"]),
        );
        create_ticket(
            &store,
            &repo,
            ticket(
                "feat/03",
                TicketStatus::Ready,
                &["feat/01", "feat/02"],
                &["c.txt"],
            ),
        );
        create_ticket(
            &store,
            &repo,
            ticket(
                "feat/04",
                TicketStatus::Ready,
                &["feat/03"],
                &["integration.txt"],
            ),
        );

        let mut engine = engine_with(&store, &repo, &state, 2, true);
        let dispatcher = RecordingDispatcher::new(BTreeMap::from([
            ("feat/01".to_string(), b1),
            ("feat/02".to_string(), b2),
            ("feat/03".to_string(), b3),
            ("feat/04".to_string(), b4),
        ]));
        let report = engine.run(&dispatcher).unwrap();
        assert_eq!(report.status, CampaignStatus::Completed, "{report:?}");
        assert_eq!(report.merged.len(), 4);
        assert_eq!(
            dispatcher.max_active(),
            2,
            "wave should run two tickets at once"
        );

        let calls = dispatcher.calls();
        let pos = |id: &str| calls.iter().position(|c| c == id).unwrap();
        assert!(pos("feat/03") > pos("feat/01"));
        assert!(pos("feat/03") > pos("feat/02"));
        assert!(pos("feat/04") > pos("feat/03"));
        assert_eq!(
            dispatcher
                .seen_integration_files
                .lock()
                .unwrap()
                .get("feat/04"),
            Some(&true),
            "ticket 03 must be merged before the integration ticket runs"
        );
        assert!(
            dispatcher
                .seen_integration_files
                .lock()
                .unwrap()
                .get("feat/03")
                == Some(&false)
        );
    }

    #[test]
    fn overlapping_files_are_never_dispatched_together() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = init_repo(tmp.path());
        let state = tmp.path().join("state");
        let store = OrchStore::open_in_memory().unwrap();
        create_ticket(
            &store,
            &repo,
            ticket("feat/01", TicketStatus::Ready, &[], &["src"]),
        );
        create_ticket(
            &store,
            &repo,
            ticket("feat/02", TicketStatus::Ready, &[], &["src/lib.rs"]),
        );

        let mut engine = engine_with(&store, &repo, &state, 2, false);
        let dispatcher = RecordingDispatcher::new(BTreeMap::new());
        let report = engine.run(&dispatcher).unwrap();
        assert_eq!(report.status, CampaignStatus::Completed, "{report:?}");
        assert_eq!(dispatcher.max_active(), 1);
    }

    #[test]
    fn infra_pause_keeps_tickets_and_resumes_from_the_campaign_table() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = init_repo(tmp.path());
        let state = tmp.path().join("state");
        let store = OrchStore::open_in_memory().unwrap();
        create_ticket(
            &store,
            &repo,
            ticket("feat/01", TicketStatus::Ready, &[], &[]),
        );

        let mut engine = engine_with(&store, &repo, &state, 1, false);
        let paused = StaticDispatcher {
            branches: BTreeMap::new(),
            pause: true,
            timeout: false,
            calls: AtomicUsize::new(0),
        };
        let report = engine.run(&paused).unwrap();
        assert_eq!(report.status, CampaignStatus::Paused, "{report:?}");
        assert!(report.summary.contains("PAUSADA"));
        assert_eq!(
            store.get_ticket("feat/01").unwrap().unwrap().status,
            TicketStatus::Ready,
            "infra pause must not fail the ticket"
        );
        let stored = store.get_campaign("camp-1").unwrap().unwrap();
        assert_eq!(stored.status, "paused");

        let resumed_dispatcher = StaticDispatcher {
            branches: BTreeMap::new(),
            pause: false,
            timeout: false,
            calls: AtomicUsize::new(0),
        };
        let mut resumed =
            CampaignEngine::resume(&store, &repo, "camp-1", Some(state.clone())).unwrap();
        let report = resumed.run(&resumed_dispatcher).unwrap();
        assert_eq!(report.status, CampaignStatus::Completed, "{report:?}");
        assert_eq!(
            store.get_ticket("feat/01").unwrap().unwrap().status,
            TicketStatus::Done
        );
        assert_eq!(
            store.get_campaign("camp-1").unwrap().unwrap().status,
            "completed"
        );
    }

    #[test]
    fn pause_keeps_processing_the_finished_wave_before_returning_paused() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = init_repo(tmp.path());
        let state = tmp.path().join("state");
        let store = OrchStore::open_in_memory().unwrap();
        let pass_branch = branch_commit(&repo, "loop/02", "b.txt", "b\n");
        create_ticket(
            &store,
            &repo,
            ticket("feat/01", TicketStatus::Ready, &[], &["a.txt"]),
        );
        create_ticket(
            &store,
            &repo,
            ticket("feat/02", TicketStatus::Ready, &[], &["b.txt"]),
        );

        let mut engine = engine_with(&store, &repo, &state, 2, true);
        let dispatcher = PauseWaveDispatcher {
            branches: BTreeMap::from([("feat/02".to_string(), pass_branch)]),
            store: store.clone(),
            pause_on: "feat/01".to_string(),
        };
        let report = engine.run(&dispatcher).unwrap();
        assert_eq!(report.status, CampaignStatus::Paused, "{report:?}");
        assert_eq!(
            report.merged,
            vec!["feat/02"],
            "a PASS that finished in the paused wave must still be merged: {report:?}"
        );
        assert_eq!(
            store.get_ticket("feat/02").unwrap().unwrap().status,
            TicketStatus::Merged,
            "the parallel PASS must not stay needs_decision for `campaign resume`"
        );
        assert_eq!(
            store.get_ticket("feat/01").unwrap().unwrap().status,
            TicketStatus::Ready,
            "the cancelled ticket stays retomável"
        );
    }

    #[test]
    fn tool_timeout_auto_resumes_until_the_configured_limit() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = init_repo(tmp.path());
        let state = tmp.path().join("state");
        let store = OrchStore::open_in_memory().unwrap();
        create_ticket(
            &store,
            &repo,
            ticket("feat/01", TicketStatus::Ready, &[], &[]),
        );

        let mut options = CampaignOptions::new("camp-1", "feat").with_state_dir(&state);
        options.auto_resume_tool_timeouts = 1;
        let mut engine = CampaignEngine::start(&store, &repo, options).unwrap();
        let dispatcher = RecordingDispatcher::new(BTreeMap::new());
        dispatcher.timeout_first.store(true, Ordering::SeqCst);
        let report = engine.run(&dispatcher).unwrap();
        assert_eq!(report.status, CampaignStatus::Completed, "{report:?}");
        assert_eq!(report.resumed, vec!["feat/01"]);
        assert_eq!(dispatcher.calls().len(), 2);

        // Exhausted budget becomes a durable decision rather than an infinite retry.
        let store2 = OrchStore::open_in_memory().unwrap();
        create_ticket(
            &store2,
            &repo,
            ticket("feat/01", TicketStatus::Ready, &[], &[]),
        );
        let mut options = CampaignOptions::new("camp-2", "feat").with_state_dir(&state);
        options.auto_resume_tool_timeouts = 0;
        let mut engine = CampaignEngine::start(&store2, &repo, options).unwrap();
        let dispatcher = StaticDispatcher {
            branches: BTreeMap::new(),
            pause: false,
            timeout: true,
            calls: AtomicUsize::new(0),
        };
        let report = engine.run(&dispatcher).unwrap();
        assert_eq!(report.status, CampaignStatus::NeedsDecision);
        assert!(report.summary.contains("tool_timeout"));
    }
}
